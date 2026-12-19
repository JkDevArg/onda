//! Kick en la interfaz: lee el chat (Pusher) y escribe y modera con la API.

use super::chat::{self as combined, Badge, Chat, Line};
use super::main_view::MainView;
use super::twitch::blocking;
use crate::config::Platform;
use crate::i18n::tr;
use crate::kick::api::{self, Channel, Client};
use crate::kick::chat::{self as kick_chat, ChatHandle, Event, Message as KickMessage, Status};
use crate::kick::commands::{Action, to_action};
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::notification::Notification;
use gpui_kit::prelude::*;
use gpui_kit::*;
use std::sync::Arc;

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
        self.reader = Some(kick_chat::connect(chatroom_id, tx));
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
}
