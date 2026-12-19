//! Kick en la interfaz: lee el chat (Pusher) y escribe y modera con la API.

use super::chat::{self as combined, Badge, Chat, Line};
use super::main_view::MainView;
use super::twitch::{blocking, lucide, status_box};
use super::{AppIcon, palette};
use crate::config::{KickAccount, Platform};
use crate::i18n::tr;
use crate::kick::api::{self, Channel, Client};
use crate::kick::chat::{self as kick_chat, ChatHandle, Event, Message as KickMessage, Status};
use crate::kick::commands::{Action, to_action};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogAction, DialogClose, DialogFooter};
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Debug, PartialEq)]
pub enum Login {
    Idle,
    /// Esperando a que el usuario autorice en el navegador.
    Waiting { url: String },
    /// Autorizado: leyendo el canal.
    Finishing,
    Failed(String),
}

/// Qué muestra el bloque de Kick en Ajustes → Emisión.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Block {
    /// Sin ID o sin secreto: cómo crear la app.
    Guide,
    Connected,
    Expired,
    /// Listo para conectar (o falló el último intento).
    Idle,
    Waiting,
    Finishing,
}

pub struct Kick {
    main: WeakEntity<MainView>,
    chat: Entity<Chat>,
    window: Option<AnyWindowHandle>,
    client: Option<Arc<Client>>,
    /// Cambia al conectar o desconectar: descarta lo que llegue de sesiones anteriores.
    session: u64,
    reader: Option<ChatHandle>,
    pub channel: Option<Channel>,
    /// La sesión caducó: no se puede escribir ni moderar, pero se sigue leyendo.
    pub expired: bool,
    /// Estado de la lectura del chat (sólo cuenta con el lector en marcha).
    pub status: Status,
    /// Por qué no se lee el chat (p. ej. Kick bloqueó la consulta de la sala).
    pub room_error: Option<String>,
    /// Sala que lee el lector en marcha.
    room: Option<u64>,
    pub login: Login,
    login_attempt: u64,
    cancel: Option<Arc<AtomicBool>>,
}

impl Kick {
    pub fn new(main: WeakEntity<MainView>, chat: Entity<Chat>) -> Self {
        Self {
            main,
            chat,
            window: None,
            client: None,
            session: 0,
            reader: None,
            channel: None,
            expired: false,
            status: Status::Connecting,
            room_error: None,
            room: None,
            login: Login::Idle,
            login_attempt: 0,
            cancel: None,
        }
    }

    /// Hay cuenta y la sesión vale: se puede escribir y moderar.
    pub fn is_connected(&self) -> bool {
        self.channel.is_some() && !self.expired
    }

    /// Si el lector del chat está en marcha (su `status` cuenta).
    pub fn reading(&self) -> bool {
        self.reader.is_some()
    }

    fn credentials(&self, cx: &App) -> Option<crate::kick::Credentials> {
        crate::kick::credentials(&self.main.upgrade()?.read(cx).config.kick_client)
    }

    /// Si Ajustes debe pedir el ID y el secreto: sin sesión válida y sin
    /// iniciar sesión en curso.
    pub fn asks_client(&self) -> bool {
        (self.channel.is_none() || self.expired) && matches!(self.login, Login::Idle | Login::Failed(_))
    }

    pub fn block(&self, cx: &App) -> Block {
        match (&self.login, &self.channel) {
            (Login::Waiting { .. }, _) => Block::Waiting,
            (Login::Finishing, _) => Block::Finishing,
            (_, Some(_)) if self.expired => Block::Expired,
            (_, Some(_)) => Block::Connected,
            _ if self.credentials(cx).is_none() => Block::Guide,
            _ => Block::Idle,
        }
    }

    // ----- sesión -----

    /// Al abrir la ventana: retoma la sesión guardada, si la hay.
    pub fn start(&mut self, account: Option<KickAccount>, window: AnyWindowHandle, cx: &mut Context<Self>) {
        self.window = Some(window);
        let Some(account) = account else { return };
        let channel = Channel { broadcaster_user_id: account.user_id, slug: account.slug.clone() };
        let Some(credentials) = self.credentials(cx) else {
            // Sin app no se puede escribir, pero con la sala guardada se lee.
            self.channel = Some(channel);
            self.expired = true;
            self.login = Login::Failed(missing_client().into());
            self.resolve_room(cx);
            cx.notify();
            return;
        };
        let client = Client::new(credentials, account.access_token, account.refresh_token, api::Endpoints::kick());
        self.begin_session(Arc::new(client), channel, cx);
    }

    fn begin_session(&mut self, client: Arc<Client>, channel: Channel, cx: &mut Context<Self>) {
        self.session += 1;
        let session = self.session;
        let (refresh_tx, refresh_rx) = async_channel::bounded::<()>(8);
        client.set_on_refresh(move |_, _| {
            let _ = refresh_tx.try_send(());
        });
        cx.spawn(async move |this, cx| {
            while refresh_rx.recv().await.is_ok() {
                let alive = this
                    .update(cx, |this, cx| {
                        if this.session == session {
                            this.sync_tokens(cx);
                        }
                        this.session == session
                    })
                    .unwrap_or(false);
                if !alive {
                    break;
                }
            }
        })
        .detach();
        self.client = Some(client);
        self.channel = Some(channel);
        self.expired = false;
        self.chat.update(cx, |c, cx| c.remove_platform(Platform::Kick, cx));
        self.resolve_room(cx);
        cx.notify();
    }

    pub fn begin_login(&mut self, cx: &mut Context<Self>) {
        let Some(credentials) = self.credentials(cx) else {
            self.login = Login::Failed(missing_client().into());
            cx.notify();
            return;
        };
        let auth = match api::Authorization::start(&credentials.id) {
            Ok(auth) => auth,
            Err(e) => {
                self.login = Login::Failed(format!("{e:#}"));
                cx.notify();
                return;
            }
        };
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(cancel.clone());
        self.login_attempt += 1;
        let attempt = self.login_attempt;
        self.login = Login::Waiting { url: auth.url.clone() };
        cx.open_url(&auth.url);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let creds = credentials.clone();
            let tokens = blocking(move || auth.finish(&creds, &cancel)).await;
            let active = |this: &mut Self| this.login_attempt == attempt;
            let tokens = match tokens {
                Ok(tokens) => tokens,
                Err(e) => {
                    let _ = this.update(cx, |this, cx| {
                        if active(this) {
                            this.login = Login::Failed(format!("{e:#}"));
                            cx.notify();
                        }
                    });
                    return;
                }
            };
            let still = this
                .update(cx, |this, cx| {
                    let still = active(this);
                    if still {
                        this.login = Login::Finishing;
                        cx.notify();
                    }
                    still
                })
                .unwrap_or(false);
            if !still {
                return;
            }
            let client = Arc::new(Client::new(credentials, tokens.access_token, tokens.refresh_token, api::Endpoints::kick()));
            let c = client.clone();
            let me = blocking(move || c.me()).await;
            let _ = this.update(cx, |this, cx| {
                if !active(this) {
                    return;
                }
                match me {
                    Ok(channel) => this.finish_login(client, channel, cx),
                    Err(e) => {
                        this.login = Login::Failed(format!("{e:#}"));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub fn cancel_login(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.login_attempt += 1;
        self.login = Login::Idle;
        cx.notify();
    }

    fn finish_login(&mut self, client: Arc<Client>, channel: Channel, cx: &mut Context<Self>) {
        let (access_token, refresh_token) = client.tokens();
        self.login = Login::Idle;
        self.cancel = None;
        let slug = channel.slug.clone();
        let user_id = channel.broadcaster_user_id;
        self.update_main(cx, move |m| {
            // La misma cuenta conserva la sala ya averiguada.
            let chatroom_id = m.config.kick.as_ref().filter(|a| a.user_id == user_id).and_then(|a| a.chatroom_id);
            m.config.kick = Some(KickAccount { user_id, slug, chatroom_id, access_token, refresh_token });
            m.config.ui.twitch_panel = true;
            true
        });
        let name = channel.slug.clone();
        self.begin_session(client, channel, cx);
        self.toast(Notification::success(trf!("Conectado como {name}", "Connected as {name}")).title("Kick"), cx);
    }

    pub fn logout(&mut self, cx: &mut Context<Self>) {
        self.session += 1;
        self.login_attempt += 1;
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.login = Login::Idle;
        self.reader = None;
        self.room = None;
        if let Some(client) = self.client.take() {
            let (access, refresh) = client.tokens();
            let endpoints = client.endpoints().clone();
            // Revocar el refresh token anula también los de acceso.
            ::platform::process::spawn_detached("kick-revoke", move || {
                api::revoke(&endpoints, if refresh.is_empty() { &access } else { &refresh });
            });
        }
        self.channel = None;
        self.expired = false;
        self.status = Status::Connecting;
        self.room_error = None;
        self.chat.update(cx, |c, cx| c.remove_platform(Platform::Kick, cx));
        self.update_main(cx, |m| m.config.kick.take().is_some());
        cx.notify();
    }

    // ----- sala -----

    /// Elige la sala y arranca la lectura: la pegada en Ajustes, la guardada o,
    /// si no hay ninguna, la que diga kick.com (y se guarda).
    pub(super) fn resolve_room(&mut self, cx: &mut Context<Self>) {
        self.reader = None;
        self.room = None;
        self.room_error = None;
        let Some(main) = self.main.upgrade() else { return };
        let config = &main.read(cx).config;
        let known = config.kick_chatroom_override.or_else(|| config.kick.as_ref().and_then(|a| a.chatroom_id));
        if let Some(room) = known {
            self.start_reader(room, cx);
            return;
        }
        let (Some(client), Some(slug)) = (self.client.clone(), self.channel.as_ref().map(|c| c.slug.clone())) else {
            self.room_error = Some(tr("Pega el id de la sala en Ajustes para leer el chat de Kick", "Paste the chat room id in Settings to read the Kick chat").into());
            return;
        };
        let session = self.session;
        cx.spawn(async move |this, cx| {
            let lookup = slug.clone();
            let result = blocking(move || client.chatroom_id(&lookup)).await;
            let _ = this.update(cx, |this, cx| {
                if this.session != session || this.reading() {
                    return;
                }
                match result {
                    Ok(room) => {
                        this.update_main(cx, move |m| match m.config.kick.as_mut() {
                            Some(acc) if acc.slug == slug => {
                                acc.chatroom_id = Some(room);
                                true
                            }
                            _ => false,
                        });
                        this.start_reader(room, cx);
                    }
                    Err(e) => this.room_error = Some(format!("{e:#}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Id de la sala pegado a mano (o `None` para volver al automático).
    pub fn set_chatroom_override(&mut self, id: Option<u64>, cx: &mut Context<Self>) {
        self.update_main(cx, move |m| {
            let changed = m.config.kick_chatroom_override != id;
            m.config.kick_chatroom_override = id;
            changed
        });
        if self.channel.is_some() {
            self.resolve_room(cx);
        }
        cx.notify();
    }

    #[cfg(test)]
    pub fn reader_room(&self) -> Option<u64> {
        self.reader.as_ref().and(self.room)
    }

    /// Sesión ficticia para los tests de interfaz: con `base`, la API es ese
    /// servidor local.
    #[cfg(test)]
    pub fn fake_session(&mut self, base: Option<String>, cx: &mut Context<Self>) {
        self.session += 1;
        self.channel = Some(Channel { broadcaster_user_id: 7, slug: "canal".into() });
        self.expired = false;
        self.status = Status::Connected;
        self.client = base.map(|base| {
            let credentials = crate::kick::Credentials { id: "abc".into(), secret: "s".into() };
            Arc::new(Client::new(credentials, "a".into(), "r".into(), api::Endpoints::local(&base)))
        });
        cx.notify();
    }

    /// Lector ficticio con `status`, para los tests del panel.
    #[cfg(test)]
    pub fn fake_reader(&mut self, status: Status, cx: &mut Context<Self>) {
        self.reader = Some(ChatHandle::idle());
        self.status = status;
        cx.notify();
    }

    // ----- escribir y moderar -----

    /// Envía `text` al chat, o lo ejecuta si es un comando de moderación.
    /// `true` si encoló la petición; los errores llegan al panel.
    pub fn send_chat(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        let text = text.trim().to_string();
        if text.is_empty() {
            return false;
        }
        let Some(broadcaster) = self.channel.as_ref().map(|c| c.broadcaster_user_id).filter(|_| self.is_connected()) else {
            self.error(tr("conecta Kick para escribir en su chat", "connect Kick to write in its chat"), cx);
            return false;
        };
        if text.starts_with('/') {
            let action = crate::twitch::commands::parse(&text).and_then(|command| {
                let command = command.ok_or_else(String::new)?;
                let chat = self.chat.read(cx);
                to_action(command, |name| chat.kick_user_id(name))
            });
            return match action {
                Ok(action) => self.moderate(action, cx),
                Err(e) => {
                    self.error(&e, cx);
                    false
                }
            };
        }
        if let Err(e) = api::check_length(&text) {
            self.error(&e, cx);
            return false;
        }
        self.request(
            move |client| client.send(broadcaster, &text).map(|()| text),
            |this, text, cx| {
                // Sin la lectura en marcha el mensaje no vuelve por el chat: se avisa.
                if !(this.reading() && this.status == Status::Connected) {
                    this.push(Line::Notice(format!("Kick · {}: {text}", tr("enviado", "sent"))), cx);
                }
            },
            cx,
        )
    }

    /// Borra un mensaje del chat; al confirmarlo Kick, se tacha en el panel.
    pub fn delete_message(&mut self, message_id: String, cx: &mut Context<Self>) {
        let id = message_id.clone();
        self.request(
            move |client| client.delete_message(&message_id),
            move |this, (), cx| {
                this.chat.update(cx, |c, cx| c.mark_deleted(|m| m.platform == Platform::Kick && m.id == id, cx));
            },
            cx,
        );
    }

    pub fn timeout(&mut self, user_id: String, minutes: u32, cx: &mut Context<Self>) {
        if let Ok(user_id) = user_id.parse() {
            self.moderate(Action::Timeout { user_id, minutes, reason: String::new() }, cx);
        }
    }

    pub fn ban(&mut self, user_id: String, cx: &mut Context<Self>) {
        if let Ok(user_id) = user_id.parse() {
            self.moderate(Action::Ban { user_id, reason: String::new() }, cx);
        }
    }

    fn moderate(&mut self, action: Action, cx: &mut Context<Self>) -> bool {
        let Some(broadcaster) = self.channel.as_ref().map(|c| c.broadcaster_user_id).filter(|_| self.is_connected()) else {
            return false;
        };
        let done = match &action {
            Action::Ban { .. } => tr("usuario baneado", "user banned"),
            Action::Unban { .. } => tr("baneo retirado", "ban removed"),
            Action::Timeout { .. } => tr("timeout aplicado", "timeout applied"),
        };
        self.request(
            move |client| match action {
                Action::Ban { user_id, reason } => client.ban(broadcaster, user_id, None, &reason),
                Action::Unban { user_id } => client.unban(broadcaster, user_id),
                Action::Timeout { user_id, minutes, reason } => client.ban(broadcaster, user_id, Some(minutes), &reason),
            },
            move |this, (), cx| this.push(Line::Notice(format!("Kick · {done}")), cx),
            cx,
        )
    }

    /// Llamada a la API en un hilo aparte; `done` corre en la UI si sale bien y
    /// la sesión sigue siendo la misma.
    fn request<T: Send + 'static>(
        &mut self,
        call: impl FnOnce(&Client) -> anyhow::Result<T> + Send + 'static,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(client) = self.client.clone() else {
            self.error(tr("conecta Kick para escribir en su chat", "connect Kick to write in its chat"), cx);
            return false;
        };
        let session = self.session;
        cx.spawn(async move |this, cx| {
            let result = blocking(move || call(&client)).await;
            let _ = this.update(cx, |this, cx| {
                if this.session != session {
                    return;
                }
                match result {
                    Ok(value) => done(this, value, cx),
                    Err(e) => this.api_error(e, cx),
                }
                cx.notify();
            });
        })
        .detach();
        true
    }

    fn api_error(&mut self, error: anyhow::Error, cx: &mut Context<Self>) {
        self.sync_tokens(cx);
        if api::needs_login(&error) {
            self.expire(cx);
            return;
        }
        log::warn!("Kick: {error:#}");
        let text = match error.downcast_ref::<api::ApiError>() {
            Some(e) => format!("{} ({})", e.message, e.status),
            None => format!("{error:#}"),
        };
        self.error(&text, cx);
    }

    /// La sesión caducó: se avisa una vez. La lectura del chat sigue.
    fn expire(&mut self, cx: &mut Context<Self>) {
        if self.expired {
            return;
        }
        self.expired = true;
        let text = api::NeedsLogin.to_string();
        self.push(Line::Error(format!("Kick · {text}")), cx);
        self.toast(Notification::warning(text).title("Kick"), cx);
        cx.notify();
    }

    /// Guarda en la configuración los tokens que la API haya renovado.
    pub(super) fn sync_tokens(&self, cx: &mut App) {
        let Some(client) = &self.client else { return };
        let (access, refresh) = client.tokens();
        self.update_main(cx, move |m| match m.config.kick.as_mut() {
            Some(acc) if acc.access_token != access || acc.refresh_token != refresh => {
                acc.access_token = access;
                acc.refresh_token = refresh;
                true
            }
            _ => false,
        });
    }

    // ----- leer -----

    /// Arranca (o reinicia) la lectura del chat de la sala.
    fn start_reader(&mut self, chatroom_id: u64, cx: &mut Context<Self>) {
        let (tx, rx) = combined::events();
        // En los tests no hay hilo lector (ver `ChatHandle::idle`); los eventos
        // se inyectan con `on_event_batch`.
        #[cfg(not(test))]
        let reader = kick_chat::connect(chatroom_id, tx);
        #[cfg(test)]
        let reader = {
            drop(tx);
            kick_chat::ChatHandle::idle()
        };
        self.reader = Some(reader);
        self.room = Some(chatroom_id);
        self.status = Status::Connecting;
        let session = self.session;
        cx.spawn(async move |this, cx| {
            let mut batch = Vec::with_capacity(combined::EVENT_BATCH);
            while let Ok(first) = rx.recv().await {
                batch.push(first);
                batch.extend((1..combined::EVENT_BATCH).map_while(|_| rx.try_recv().ok()));
                let full = batch.len() == combined::EVENT_BATCH;
                let alive = this
                    .update(cx, |this, cx| {
                        if this.session != session {
                            return false;
                        }
                        this.on_event_batch(batch.drain(..), cx);
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !alive {
                    break;
                }
                if full {
                    cx.background_executor().timer(std::time::Duration::from_millis(16)).await;
                }
            }
        })
        .detach();
    }

    fn on_event_batch(&mut self, events: impl IntoIterator<Item = Event>, cx: &mut Context<Self>) {
        let mut lines = Vec::new();
        let flush = |chat: &Entity<Chat>, lines: &mut Vec<Line>, cx: &mut Context<Self>| {
            if !lines.is_empty() {
                let batch = std::mem::take(lines);
                chat.update(cx, |c, cx| c.push_batch(batch, cx));
            }
        };
        for event in events {
            match event {
                Event::Message(message) => lines.push(Line::Message(to_message(message))),
                Event::Deleted { id } => {
                    flush(&self.chat, &mut lines, cx);
                    self.chat.update(cx, |c, cx| c.mark_deleted(|m| m.platform == Platform::Kick && m.id == id, cx));
                }
                Event::Banned { user_id } => {
                    flush(&self.chat, &mut lines, cx);
                    self.chat.update(cx, |c, cx| c.mark_deleted(|m| m.platform == Platform::Kick && m.author == user_id, cx));
                }
                Event::Status(status) => self.status = status,
            }
        }
        flush(&self.chat, &mut lines, cx);
    }

    // ----- utilidades -----

    fn push(&self, line: Line, cx: &mut App) {
        self.chat.update(cx, |c, cx| c.push(line, cx));
    }

    fn error(&self, text: &str, cx: &mut App) {
        if !text.is_empty() {
            self.push(Line::Error(format!("Kick · {text}")), cx);
        }
    }

    fn update_main(&self, cx: &mut App, f: impl FnOnce(&mut MainView) -> bool) {
        if let Some(main) = self.main.upgrade() {
            main.update(cx, |m, cx| {
                if f(m) {
                    m.settings_changed(cx);
                }
            });
        }
    }

    fn toast(&self, notification: Notification, cx: &mut App) {
        let Some(window) = self.window else { return };
        if window.update(cx, |_, window, cx| window.push_notification(notification, cx)).is_err() {
            log::warn!("No se pudo mostrar el aviso de Kick");
        }
    }
}

fn missing_client() -> &'static str {
    tr("Falta el Client ID o el secreto de Kick", "The Kick Client ID or secret is missing")
}

/// Bloque de Kick en Ajustes → Emisión.
/// Menú del clic derecho sobre un mensaje de Kick.
pub fn moderation_menu(menu: PopupMenu, kick: WeakEntity<Kick>, id: &str, author: &str, name: &str) -> PopupMenu {
    let item = |selector: &'static str, label: &'static str| {
        PopupMenuItem::element(move |_, _| div().debug_selector(move || selector.into()).child(label))
    };
    let (k1, k2, k3) = (kick.clone(), kick.clone(), kick);
    let (id, a1, a2, name) = (id.to_string(), author.to_string(), author.to_string(), name.to_string());
    menu.item(item("kick-menu-delete", tr("Borrar mensaje", "Delete message")).on_click(move |_, _, cx| {
        k1.update(cx, |k, cx| k.delete_message(id.clone(), cx)).ok();
    }))
    .item(item("kick-menu-timeout", tr("Timeout 10 min", "Timeout 10 min")).on_click(move |_, _, cx| {
        k2.update(cx, |k, cx| k.timeout(a1.clone(), 10, cx)).ok();
    }))
    .item(item("kick-menu-ban", tr("Banear", "Ban")).on_click(move |_, window, cx| {
        confirm_ban(k3.clone(), a2.clone(), name.clone(), window, cx);
    }))
}

/// Pide confirmación antes de banear: sólo «Banear» llama a la API.
fn confirm_ban(kick: WeakEntity<Kick>, user_id: String, name: String, window: &mut Window, cx: &mut App) {
    window.open_dialog(cx, move |dialog, _, _| {
        let (kick, user_id) = (kick.clone(), user_id.clone());
        dialog
            .title(tr("Banear", "Ban"))
            .w(px(420.))
            .child(trf!("¿Banear a {name} del chat de Kick?", "Ban {name} from the Kick chat?"))
            .footer(
                DialogFooter::new()
                    .child(DialogClose::new().trigger(|b: Button| {
                        b.label(tr("Cancelar", "Cancel")).debug_selector(|| "kick-ban-cancel".into())
                    }))
                    .child(DialogAction::new().child(
                        Button::new("kick-ban-ok").danger().label(tr("Banear", "Ban")).debug_selector(|| "kick-ban-ok".into()),
                    )),
            )
            .on_ok(move |_, _, cx| {
                kick.update(cx, |k, cx| k.ban(user_id.clone(), cx)).ok();
                true
            })
    });
}

pub fn settings_block(kick: &Entity<Kick>, main: &Entity<MainView>, cx: &App) -> AnyElement {
    let k = kick.read(cx);
    let theme = cx.theme();
    let muted = theme.muted_foreground;
    let act = |f: fn(&mut Kick, &mut Context<Kick>)| {
        let kick = kick.clone();
        move |_: &ClickEvent, _: &mut Window, cx: &mut App| kick.update(cx, |k, cx| f(k, cx))
    };
    let failed = match &k.login {
        Login::Failed(error) => Some(error.clone()),
        _ => None,
    };
    match k.block(cx) {
        Block::Guide => v_flex()
            .gap_1p5()
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        Button::new("kick-developer")
                            .outline()
                            .small()
                            .icon(lucide("external-link"))
                            .label(tr("Abrir Kick Developer", "Open Kick Developer"))
                            .on_click(|_, _, cx| cx.open_url("https://kick.com/settings/developer")),
                    )
                    .child(div().flex_1().min_w_0().text_xs().text_color(muted).child(tr(
                        "Para el chat de Kick, crea una app en Kick Developer con las dos URIs de arriba y \
                         pega aquí su Client ID y su Client Secret.",
                        "For the Kick chat, create an app in Kick Developer with the two URIs above and \
                         paste its Client ID and Client Secret here.",
                    ))),
            )
            .when_some(failed, |el, error| el.child(div().text_xs().text_color(palette::live()).child(error)))
            .into_any_element(),
        Block::Connected | Block::Expired => {
            let slug = k.channel.as_ref().map(|c| c.slug.clone()).unwrap_or_default();
            let (color, title, detail, detail_color) = if k.expired {
                let detail = failed.unwrap_or_else(|| {
                    tr("Vuelve a conectar para escribir y moderar en Kick.", "Reconnect to write and moderate on Kick.").into()
                });
                (palette::warn(), trf!("La sesión de {slug} ha caducado", "{slug}'s session has expired"), detail, muted)
            } else {
                let (detail, detail_color) = match (&k.room_error, k.reading(), &k.status) {
                    (Some(error), _, _) => (error.clone(), palette::live()),
                    (None, true, Status::Connected) => (tr("Leyendo el chat.", "Reading the chat.").into(), muted),
                    (None, true, Status::Disconnected(e)) => (
                        trf!("Chat de Kick desconectado, reintentando… ({e})", "Kick chat disconnected, retrying… ({e})"),
                        palette::warn(),
                    ),
                    _ => (tr("Conectando al chat de Kick…", "Connecting to the Kick chat…").into(), muted),
                };
                (palette::ok(), trf!("Conectado como {slug}", "Connected as {slug}"), detail, detail_color)
            };
            status_box(color, cx)
                .child(div().flex_none().size(px(8.)).rounded_full().bg(color))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().text_sm().font_semibold().child(title))
                        .child(div().text_xs().text_color(detail_color).child(detail)),
                )
                .when(k.expired, |el| {
                    el.child(
                        Button::new("kick-relogin").primary().small().label(tr("Volver a conectar", "Reconnect")).on_click(act(Kick::begin_login)),
                    )
                })
                .when(!k.expired, |el| {
                    let main = main.clone();
                    el.child(
                        Button::new("kick-show-panel")
                            .ghost()
                            .small()
                            .icon(lucide("panel-right"))
                            .tooltip(tr("Mostrar el panel de chat", "Show the chat panel"))
                            .on_click(move |_, _, cx| {
                                main.update(cx, |m, cx| {
                                    m.config.ui.twitch_panel = true;
                                    m.settings_changed(cx);
                                })
                            }),
                    )
                })
                .child(Button::new("kick-logout").ghost().small().label(tr("Desconectar", "Disconnect")).on_click(act(Kick::logout)))
                .into_any_element()
        }
        Block::Idle => v_flex()
            .gap_1p5()
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        Button::new("kick-login")
                            .primary()
                            .small()
                            .icon(AppIcon::LogIn.icon())
                            .label(tr("Conectar Kick", "Connect Kick"))
                            .on_click(act(Kick::begin_login)),
                    )
                    .child(div().flex_1().text_xs().text_color(muted).child(tr(
                        "Añade el chat de Kick al panel para leer, escribir y moderar.",
                        "Adds the Kick chat to the panel to read, write and moderate.",
                    ))),
            )
            .when_some(failed, |el, error| el.child(div().text_xs().text_color(palette::live()).child(error)))
            .into_any_element(),
        Block::Waiting => {
            let reopen = {
                let kick = kick.clone();
                move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                    if let Login::Waiting { url } = &kick.read(cx).login {
                        let url = url.clone();
                        cx.open_url(&url);
                    }
                }
            };
            v_flex()
                .gap_2()
                .px_3()
                .py_2p5()
                .rounded(theme.radius)
                .bg(palette::accent().opacity(0.1))
                .child(div().text_sm().child(tr(
                    "Autoriza Onda con tu cuenta de Kick en el navegador.",
                    "Authorize Onda with your Kick account in the browser.",
                )))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("kick-open")
                                .outline()
                                .small()
                                .icon(lucide("external-link"))
                                .label(tr("Abrir de nuevo", "Open again"))
                                .on_click(reopen),
                        )
                        .child(div().flex_1())
                        .child(Button::new("kick-cancel").ghost().small().label(tr("Cancelar", "Cancel")).on_click(act(Kick::cancel_login))),
                )
                .into_any_element()
        }
        Block::Finishing => status_box(palette::accent(), cx)
            .child(div().text_sm().child(tr("Autorizado. Obteniendo tu canal…", "Authorized. Getting your channel…")))
            .child(div().flex_1())
            .child(Button::new("kick-finishing").ghost().small().loading(true).disabled(true))
            .into_any_element(),
    }
}

/// Mensaje de Kick en el formato del chat combinado.
fn to_message(m: KickMessage) -> combined::Message {
    let mut badges = Vec::new();
    for badge in &m.badges {
        let badge = match badge.as_str() {
            "broadcaster" => Badge::Owner,
            "moderator" => Badge::Moderator,
            "subscriber" | "founder" => Badge::Member,
            "verified" => Badge::Verified,
            _ => continue,
        };
        if !badges.contains(&badge) {
            badges.push(badge);
        }
    }
    combined::Message {
        platform: Platform::Kick,
        id: m.id,
        author: m.user_id,
        name: m.username,
        color: m.color,
        text: m.text,
        action: false,
        badges,
        label: None,
        super_chat: None,
        emotes: Vec::new(),
        avatar: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kick::testing::FakeHttp;
    use std::time::{Duration, Instant};
    // `gpui_kit::*` también exporta un `test`.
    use core::prelude::v1::test;

    /// `blocking` corre en hilos de verdad: hay que dejar que el ejecutor espere.
    fn wait_for(cx: &mut TestAppContext, cond: impl Fn(&mut TestAppContext) -> bool) {
        cx.executor().allow_parking();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            cx.run_until_parked();
            if cond(cx) {
                return;
            }
            assert!(Instant::now() < deadline, "no se cumplió a tiempo");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn kick_message(id: &str, user_id: &str, username: &str) -> Event {
        Event::Message(KickMessage {
            id: id.into(),
            user_id: user_id.into(),
            username: username.into(),
            color: None,
            badges: Vec::new(),
            text: format!("texto {id}"),
        })
    }

    fn setup(cx: &mut TestAppContext, server: Option<&FakeHttp>) -> (Entity<MainView>, Entity<Kick>, Entity<Chat>) {
        let (_, main) = crate::ui::ui_tests::open(cx);
        let (kick, chat) = main.read_with(cx, |m, _| (m.kick.clone(), m.chat.clone()));
        let base = server.map(FakeHttp::base);
        kick.update(cx, |k, cx| k.fake_session(base, cx));
        (main, kick, chat)
    }

    fn errors(chat: &Entity<Chat>, cx: &mut TestAppContext) -> Vec<String> {
        chat.read_with(cx, |c, _| {
            c.lines()
                .iter()
                .filter_map(|l| match &l.line {
                    Line::Error(e) => Some(e.clone()),
                    _ => None,
                })
                .collect()
        })
    }

    fn shutdown(main: &Entity<MainView>, cx: &mut TestAppContext) {
        main.update(cx, |m, _| m.engine.shutdown());
    }

    #[gpui_kit::test]
    fn kick_events_reach_the_combined_chat(cx: &mut TestAppContext) {
        let (main, kick, chat) = setup(cx, None);
        let event = Event::Message(KickMessage {
            id: "m-1".into(),
            user_id: "1001".into(),
            username: "Ana_Prueba".into(),
            color: Some(0xE9113C),
            badges: vec!["moderator".into(), "subscriber".into(), "vip".into()],
            text: "hola :KEKW:".into(),
        });
        kick.update(cx, |k, cx| k.on_event_batch([event], cx));
        chat.read_with(cx, |c, _| {
            let Some(Line::Message(m)) = c.lines().back().map(|l| &l.line) else { panic!("sin mensaje") };
            assert_eq!((m.platform, m.author.as_str(), m.name.as_str()), (Platform::Kick, "1001", "Ana_Prueba"));
            assert_eq!(m.badges, [Badge::Moderator, Badge::Member]);
            assert_eq!((m.color, m.text.as_str()), (Some(0xE9113C), "hola :KEKW:"));
        });
        main.read_with(cx, |m, _| {
            assert!(m.engine.chat_messages().iter().any(|f| f.platform == Platform::Kick && f.content.text == "hola :KEKW:"));
        });
        shutdown(&main, cx);
    }

    #[gpui_kit::test]
    fn deletions_and_bans_mark_only_their_lines(cx: &mut TestAppContext) {
        let (main, kick, chat) = setup(cx, None);
        kick.update(cx, |k, cx| {
            k.on_event_batch(
                [kick_message("m-1", "1001", "Ana_Prueba"), kick_message("m-2", "1001", "Ana_Prueba"), kick_message("m-3", "1002", "Beto_Prueba")],
                cx,
            )
        });
        let deleted = |chat: &Entity<Chat>, cx: &mut TestAppContext| -> Vec<(String, bool)> {
            chat.read_with(cx, |c, _| {
                c.lines()
                    .iter()
                    .filter_map(|l| match &l.line {
                        Line::Message(m) => Some((m.id.clone(), l.deleted)),
                        _ => None,
                    })
                    .collect()
            })
        };
        kick.update(cx, |k, cx| k.on_event_batch([Event::Deleted { id: "m-2".into() }], cx));
        assert_eq!(deleted(&chat, cx), [("m-1".into(), false), ("m-2".into(), true), ("m-3".into(), false)]);
        kick.update(cx, |k, cx| k.on_event_batch([Event::Banned { user_id: "1001".into() }], cx));
        assert_eq!(deleted(&chat, cx), [("m-1".into(), true), ("m-2".into(), true), ("m-3".into(), false)]);
        shutdown(&main, cx);
    }

    #[gpui_kit::test]
    fn a_too_long_message_is_an_error_and_nothing_is_sent(cx: &mut TestAppContext) {
        let server = FakeHttp::start(vec![]);
        let (main, kick, chat) = setup(cx, Some(&server));
        assert!(!kick.update(cx, |k, cx| k.send_chat(&"a".repeat(501), cx)));
        assert!(errors(&chat, cx).iter().any(|e| e.contains("demasiado largo")), "{:?}", errors(&chat, cx));
        assert!(server.requests().is_empty());
        shutdown(&main, cx);
    }

    #[gpui_kit::test]
    fn a_failed_send_shows_kicks_error(cx: &mut TestAppContext) {
        let server = FakeHttp::start(vec![(500, r#"{"message":"boom"}"#.into())]);
        let (main, kick, chat) = setup(cx, Some(&server));
        assert!(kick.update(cx, |k, cx| k.send_chat("hola", cx)));
        wait_for(cx, |cx| errors(&chat, cx).iter().any(|e| e.contains("boom")));
        shutdown(&main, cx);
    }

    #[gpui_kit::test]
    fn the_ban_command_resolves_the_user_from_the_panel(cx: &mut TestAppContext) {
        let server = FakeHttp::start(vec![(200, "{}".into())]);
        let (main, kick, _) = setup(cx, Some(&server));
        kick.update(cx, |k, cx| k.on_event_batch([kick_message("m-1", "1001", "Ana_Prueba")], cx));
        assert!(kick.update(cx, |k, cx| k.send_chat("/ban ana_prueba spam", cx)));
        wait_for(cx, |_| !server.requests().is_empty());
        let req = &server.requests()[0];
        assert_eq!((req.method.as_str(), req.path.as_str()), ("POST", "/public/v1/moderation/bans"));
        let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!((body["user_id"].as_u64(), body["reason"].as_str()), (Some(1001), Some("spam")));
        shutdown(&main, cx);
    }

    #[gpui_kit::test]
    fn an_expired_session_keeps_reading(cx: &mut TestAppContext) {
        let server = FakeHttp::start(vec![(401, "{}".into()), (400, r#"{"error":"invalid_grant"}"#.into())]);
        let (main, kick, chat) = setup(cx, Some(&server));
        assert!(kick.update(cx, |k, cx| k.send_chat("hola", cx)));
        wait_for(cx, |cx| kick.read_with(cx, |k, _| k.expired));
        assert!(!kick.read_with(cx, |k, _| k.is_connected()));
        kick.update(cx, |k, cx| k.on_event_batch([kick_message("m-9", "1002", "Beto_Prueba")], cx));
        chat.read_with(cx, |c, _| {
            assert!(c.lines().iter().any(|l| matches!(&l.line, Line::Message(m) if m.id == "m-9")));
        });
        shutdown(&main, cx);
    }

    // --- Sesión y sala ---

    fn account(chatroom_id: Option<u64>) -> crate::config::KickAccount {
        crate::config::KickAccount {
            user_id: 7,
            slug: "canal".into(),
            chatroom_id,
            access_token: "a".into(),
            refresh_token: "r".into(),
        }
    }

    #[gpui_kit::test]
    fn a_saved_session_without_credentials_asks_to_reconnect(cx: &mut TestAppContext) {
        let (handle, main) = crate::ui::ui_tests::open(cx);
        let kick = main.read_with(cx, |m, _| m.kick.clone());
        kick.update(cx, |k, cx| k.start(Some(account(None)), handle.into(), cx));
        kick.read_with(cx, |k, cx| {
            assert!(k.expired);
            assert_eq!(k.channel, Some(Channel { broadcaster_user_id: 7, slug: "canal".into() }));
            assert_eq!(k.block(cx), Block::Expired);
        });
        shutdown(&main, cx);
    }

    #[gpui_kit::test]
    fn the_room_override_wins_and_needs_no_lookup(cx: &mut TestAppContext) {
        let server = FakeHttp::start(vec![]);
        let (main, kick, _) = setup(cx, Some(&server));
        main.update(cx, |m, _| {
            m.config.kick = Some(account(Some(99)));
            m.config.kick_chatroom_override = Some(5);
        });
        kick.update(cx, |k, cx| k.resolve_room(cx));
        assert_eq!(kick.read_with(cx, |k, _| k.reader_room()), Some(5));
        kick.update(cx, |k, cx| k.set_chatroom_override(None, cx));
        assert_eq!(kick.read_with(cx, |k, _| k.reader_room()), Some(99), "sin el pegado, la guardada");
        assert!(server.requests().is_empty());
        shutdown(&main, cx);
    }

    #[gpui_kit::test]
    fn a_found_room_is_saved_and_read(cx: &mut TestAppContext) {
        let server = FakeHttp::start(vec![(200, r#"{"id":5,"chatroom":{"id":42}}"#.into())]);
        let (main, kick, _) = setup(cx, Some(&server));
        main.update(cx, |m, _| m.config.kick = Some(account(None)));
        kick.update(cx, |k, cx| k.resolve_room(cx));
        wait_for(cx, |cx| kick.read_with(cx, |k, _| k.reader_room()) == Some(42));
        assert_eq!(main.read_with(cx, |m, _| m.config.kick.as_ref().and_then(|a| a.chatroom_id)), Some(42));
        shutdown(&main, cx);
    }

    #[gpui_kit::test]
    fn a_blocked_room_lookup_shows_the_manual_id_hint(cx: &mut TestAppContext) {
        let server = FakeHttp::start(vec![(403, "<!DOCTYPE html><title>Just a moment...</title>".into())]);
        let (main, kick, _) = setup(cx, Some(&server));
        main.update(cx, |m, _| m.config.kick = Some(account(None)));
        kick.update(cx, |k, cx| k.resolve_room(cx));
        wait_for(cx, |cx| kick.read_with(cx, |k, _| k.room_error.is_some()));
        kick.read_with(cx, |k, _| {
            assert!(k.room_error.as_deref().unwrap().contains("pega el id de la sala en Ajustes"));
            assert_eq!(k.reader_room(), None);
            assert!(k.is_connected(), "escribir y moderar siguen");
        });
        shutdown(&main, cx);
    }

    #[gpui_kit::test]
    fn logout_removes_kick_messages_and_the_account(cx: &mut TestAppContext) {
        let server = FakeHttp::start(vec![(200, "{}".into())]);
        let (main, kick, chat) = setup(cx, Some(&server));
        main.update(cx, |m, _| m.config.kick = Some(account(Some(5))));
        kick.update(cx, |k, cx| k.on_event_batch([kick_message("m-1", "1001", "Ana_Prueba")], cx));
        kick.update(cx, |k, cx| k.logout(cx));
        chat.read_with(cx, |c, _| {
            assert!(!c.lines().iter().any(|l| matches!(&l.line, Line::Message(m) if m.platform == Platform::Kick)));
        });
        assert_eq!(main.read_with(cx, |m, _| m.config.kick.clone()), None);
        kick.read_with(cx, |k, _| assert!(k.channel.is_none() && !k.is_connected()));
        // El token se revoca contra el servidor local, nunca contra Kick.
        wait_for(cx, |_| !server.requests().is_empty());
        assert!(server.requests()[0].path.starts_with("/oauth/revoke?token=r"));
        shutdown(&main, cx);
    }
}
