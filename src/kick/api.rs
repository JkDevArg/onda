//! API oficial de Kick: inicio de sesión (OAuth 2.1 + PKCE, con la vuelta del
//! navegador a `localhost`) y las llamadas para escribir y moderar. Bloqueante.

use super::Credentials;
use crate::i18n::tr;
use crate::oauth::pkce::{Pkce, random_state};
use crate::oauth::{self, Service};
use crate::twitch::http::{self, Body, encode, form};
use anyhow::{Result, anyhow, bail};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::TcpListener;
use std::sync::atomic::AtomicBool;

/// Puertos de la vuelta del navegador: los dos se registran en la app de Kick.
pub const PORTS: [u16; 2] = [47813, 47814];
pub const SCOPES: &str = "user:read channel:read chat:write moderation:ban moderation:chat_message:manage";
const KICK: Service = Service { name: "Kick", provider: "Kick" };

/// URI de retorno exacta que hay que registrar en la app de Kick.
pub fn redirect_uri(port: u16) -> String {
    format!("http://localhost:{port}/kick/callback")
}

/// Dónde están el OAuth, la API y la web de Kick.
#[derive(Clone, Debug, PartialEq)]
pub struct Endpoints {
    pub authorize: String,
    pub token: String,
    pub revoke: String,
    pub api: String,
    pub site: String,
}

impl Endpoints {
    pub fn kick() -> Self {
        Self {
            authorize: "https://id.kick.com/oauth/authorize".into(),
            token: "https://id.kick.com/oauth/token".into(),
            revoke: "https://id.kick.com/oauth/revoke".into(),
            api: "https://api.kick.com/public/v1".into(),
            site: "https://kick.com".into(),
        }
    }

    /// Todo bajo un servidor local de prueba (la autorización sólo va en la URL).
    #[cfg(test)]
    pub fn local(base: &str) -> Self {
        Self {
            authorize: "https://id.kick.com/oauth/authorize".into(),
            token: format!("{base}/oauth/token"),
            revoke: format!("{base}/oauth/revoke"),
            api: format!("{base}/public/v1"),
            site: base.to_string(),
        }
    }
}

/// La sesión de Kick caducó o se revocó: hay que volver a conectar.
#[derive(Debug)]
pub struct NeedsLogin;

impl std::fmt::Display for NeedsLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(tr(
            "La sesión de Kick ha caducado: vuelve a conectar Kick",
            "Your Kick session has expired: reconnect Kick",
        ))
    }
}

impl std::error::Error for NeedsLogin {}

pub fn needs_login(error: &anyhow::Error) -> bool {
    error.downcast_ref::<NeedsLogin>().is_some()
}

#[derive(Clone, Debug, Deserialize)]
pub struct Tokens {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
}

/// POST de formulario al endpoint de tokens. Al renovar, un rechazo (400/401 o
/// `invalid_grant`) significa que hay que volver a conectar: `NeedsLogin`.
pub(crate) fn token_request(endpoints: &Endpoints, fields: &[(&str, &str)]) -> Result<Tokens> {
    let resp = http::request("POST", &endpoints.token, &[], Body::Form(form(fields)))?;
    if resp.ok() {
        return resp.json();
    }
    #[derive(Deserialize)]
    struct OAuthError {
        error: String,
        #[serde(default)]
        error_description: String,
    }
    let refreshing = fields.contains(&("grant_type", "refresh_token"));
    let error = serde_json::from_slice::<OAuthError>(&resp.body).ok();
    if error.as_ref().is_some_and(|e| e.error == "invalid_grant") || (refreshing && matches!(resp.status, 400 | 401)) {
        return Err(NeedsLogin.into());
    }
    match error {
        Some(e) => bail!(
            "{}",
            trf!("Kick rechazó el inicio de sesión: {} {}", "Kick rejected the sign-in: {} {}", e.error, e.error_description)
        ),
        None => bail!("{}", trf!("Kick rechazó el inicio de sesión ({})", "Kick rejected the sign-in ({})", resp.status)),
    }
}

/// Inicio de sesión en curso: el navegador vuelve a `localhost:{puerto}/kick/callback`.
pub struct Authorization {
    listeners: Vec<TcpListener>,
    pkce: Pkce,
    state: String,
    endpoints: Endpoints,
    pub redirect_uri: String,
    pub url: String,
}

impl Authorization {
    pub fn start(client_id: &str) -> Result<Self> {
        Self::start_on(client_id, &PORTS, Endpoints::kick())
    }

    /// Usa el primer puerto libre. Escucha en `127.0.0.1` y, si se puede, en
    /// `[::1]`: el navegador puede resolver `localhost` a cualquiera de los dos.
    pub fn start_on(client_id: &str, ports: &[u16], endpoints: Endpoints) -> Result<Self> {
        let (port, listeners) = ports
            .iter()
            .find_map(|&port| {
                let v4 = TcpListener::bind(("127.0.0.1", port)).ok()?;
                let mut listeners = vec![v4];
                listeners.extend(TcpListener::bind(("::1", port)).ok());
                for listener in &listeners {
                    listener.set_nonblocking(true).ok()?;
                }
                Some((port, listeners))
            })
            .ok_or_else(|| {
                let list = ports.iter().map(u16::to_string).collect::<Vec<_>>().join(" y ");
                anyhow::anyhow!(trf!(
                    "No se pudo abrir el puerto local para conectar Kick: {list} están ocupados. Cierra el programa que los usa y vuelve a intentarlo.",
                    "Could not open the local port to connect Kick: {list} are in use. Close the program using them and try again."
                ))
            })?;
        let redirect_uri = redirect_uri(port);
        let (pkce, state) = (Pkce::new(), random_state());
        let url = format!(
            "{}?response_type=code&client_id={}&redirect_uri={}&scope={}&code_challenge={}&code_challenge_method=S256&state={}",
            endpoints.authorize,
            encode(client_id),
            encode(&redirect_uri),
            encode(SCOPES),
            pkce.challenge,
            state
        );
        Ok(Self { listeners, pkce, state, endpoints, redirect_uri, url })
    }

    /// Espera la vuelta del navegador (o `cancel`) y canjea el código por tokens.
    pub fn finish(self, credentials: &Credentials, cancel: &AtomicBool) -> Result<Tokens> {
        let code = oauth::wait_code(&self.listeners, &self.state, &KICK, cancel)?;
        let fields = [
            ("grant_type", "authorization_code"),
            ("client_id", credentials.id.as_str()),
            ("client_secret", credentials.secret.as_str()),
            ("code", code.as_str()),
            ("redirect_uri", self.redirect_uri.as_str()),
            ("code_verifier", self.pkce.verifier.as_str()),
        ];
        token_request(&self.endpoints, &fields)
    }

    #[cfg(test)]
    pub fn state(&self) -> &str {
        &self.state
    }
}

// ---------- Cliente ----------

/// Lo que Kick deja ver de la cuenta conectada.
#[derive(Clone, Debug, PartialEq)]
pub struct Channel {
    pub broadcaster_user_id: u64,
    pub slug: String,
}

/// Error de la API de Kick, con su `message`.
#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Kick: {} ({})", self.message, self.status)
    }
}

impl std::error::Error for ApiError {}

/// Kick no admite mensajes de más de 500 caracteres: no se parten. Contar
/// `char` es una cota superior de lo que Kick cuenta, y 500 ocupan como mucho
/// 2000 bytes, bajo su límite de 2048.
pub fn check_length(text: &str) -> Result<(), String> {
    if text.chars().count() > 500 {
        return Err(tr(
            "El mensaje es demasiado largo para Kick (máx. 500 caracteres)",
            "The message is too long for Kick (max. 500 characters)",
        )
        .into());
    }
    Ok(())
}

/// Revoca el token al desconectar. Un fallo sólo se registra (sin el token).
pub fn revoke(endpoints: &Endpoints, token: &str) {
    let url = format!("{}?token={}&token_hint_type=refresh_token", endpoints.revoke, encode(token));
    match http::request("POST", &url, &[], Body::None) {
        Ok(resp) if resp.ok() => {}
        Ok(resp) => log::warn!("Kick no revocó el token ({})", resp.status),
        Err(e) => log::warn!("No se pudo revocar el token de Kick: {e:#}"),
    }
}

/// La consulta de la sala es la web de kick.com (no la API): va sin token y
/// como un navegador, porque Cloudflare corta otros clientes.
const BROWSER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

struct Session {
    access: String,
    refresh: String,
    generation: u64,
}

type RefreshCallback = Box<dyn Fn(String, String) + Send + Sync>;

pub struct Client {
    credentials: Credentials,
    endpoints: Endpoints,
    session: Mutex<Session>,
    /// Un solo refresco a la vez, con la petición fuera del cerrojo de `session`.
    refreshing: Mutex<()>,
    on_refresh: Mutex<Option<RefreshCallback>>,
}

impl Client {
    pub fn new(credentials: Credentials, access: String, refresh: String, endpoints: Endpoints) -> Self {
        Self {
            credentials,
            endpoints,
            session: Mutex::new(Session { access, refresh, generation: 0 }),
            refreshing: Mutex::new(()),
            on_refresh: Mutex::new(None),
        }
    }

    pub fn set_on_refresh(&self, callback: impl Fn(String, String) + Send + Sync + 'static) {
        *self.on_refresh.lock() = Some(Box::new(callback));
    }

    pub fn tokens(&self) -> (String, String) {
        let s = self.session.lock();
        (s.access.clone(), s.refresh.clone())
    }

    pub fn endpoints(&self) -> &Endpoints {
        &self.endpoints
    }

    fn refresh(&self, generation: u64) -> Result<()> {
        let _one = self.refreshing.lock();
        let refresh = {
            let s = self.session.lock();
            if s.generation != generation {
                return Ok(());
            }
            s.refresh.clone()
        };
        if refresh.is_empty() {
            return Err(NeedsLogin.into());
        }
        let fields = [
            ("grant_type", "refresh_token"),
            ("client_id", self.credentials.id.as_str()),
            ("client_secret", self.credentials.secret.as_str()),
            ("refresh_token", refresh.as_str()),
        ];
        let tokens = token_request(&self.endpoints, &fields)?;
        let (access, refresh) = {
            let mut s = self.session.lock();
            s.access = tokens.access_token;
            if !tokens.refresh_token.is_empty() {
                s.refresh = tokens.refresh_token;
            }
            s.generation += 1;
            (s.access.clone(), s.refresh.clone())
        };
        if let Some(cb) = self.on_refresh.lock().as_ref() {
            cb(access, refresh);
        }
        Ok(())
    }

    /// Llamada a la API con el token; un 401 renueva una vez y reintenta.
    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        let url = format!("{}{path}", self.endpoints.api);
        let send = |token: &str| {
            let auth = format!("Bearer {token}");
            http::request(method, &url, &[("Authorization", &auth)], body.map_or(Body::None, Body::Json))
        };
        let (token, generation) = {
            let s = self.session.lock();
            (s.access.clone(), s.generation)
        };
        let mut resp = send(&token)?;
        if resp.status == 401 {
            self.refresh(generation)?;
            resp = send(&self.tokens().0)?;
            if resp.status == 401 {
                return Err(NeedsLogin.into());
            }
        }
        if !resp.ok() {
            return Err(ApiError { status: resp.status, message: resp.error_message() }.into());
        }
        if resp.body.is_empty() { Ok(Value::Null) } else { resp.json() }
    }

    /// El canal de la cuenta conectada.
    pub fn me(&self) -> Result<Channel> {
        let data = self.call("GET", "/channels", None)?;
        let channel = &data["data"][0];
        Ok(Channel {
            broadcaster_user_id: channel["broadcaster_user_id"]
                .as_u64()
                .ok_or_else(|| anyhow!(tr("Kick no devolvió el canal de la cuenta", "Kick did not return the account's channel")))?,
            slug: channel["slug"].as_str().unwrap_or_default().to_string(),
        })
    }

    pub fn send(&self, broadcaster_user_id: u64, text: &str) -> Result<()> {
        let body = json!({"type": "user", "broadcaster_user_id": broadcaster_user_id, "content": text});
        self.call("POST", "/chat", Some(&body)).map(drop)
    }

    pub fn delete_message(&self, message_id: &str) -> Result<()> {
        self.call("DELETE", &format!("/chat/{}", encode(message_id)), None).map(drop)
    }

    /// `minutes`: `Some` es un timeout; `None`, un ban permanente.
    pub fn ban(&self, broadcaster_user_id: u64, user_id: u64, minutes: Option<u32>, reason: &str) -> Result<()> {
        let mut body = json!({"broadcaster_user_id": broadcaster_user_id, "user_id": user_id});
        if let Some(minutes) = minutes {
            body["duration"] = minutes.into();
        }
        let reason = reason.trim();
        if !reason.is_empty() {
            body["reason"] = reason.chars().take(100).collect::<String>().into();
        }
        self.call("POST", "/moderation/bans", Some(&body)).map(drop)
    }

    pub fn unban(&self, broadcaster_user_id: u64, user_id: u64) -> Result<()> {
        let body = json!({"broadcaster_user_id": broadcaster_user_id, "user_id": user_id});
        self.call("DELETE", "/moderation/bans", Some(&body)).map(drop)
    }

    /// Id de la sala del chat (lo necesita la lectura por Pusher).
    pub fn chatroom_id(&self, slug: &str) -> Result<u64> {
        let url = format!("{}/api/v2/channels/{}", self.endpoints.site, encode(slug));
        let blocked = || {
            anyhow!(tr(
                "Kick bloqueó la consulta de la sala: pega el id de la sala en Ajustes",
                "Kick blocked the chat room lookup: paste the chat room id in Settings",
            ))
        };
        let resp = http::request("GET", &url, &[("User-Agent", BROWSER_AGENT)], Body::None)?;
        if resp.status != 200 {
            log::warn!("La consulta de la sala de Kick devolvió {}", resp.status);
            return Err(blocked());
        }
        let data: Value = serde_json::from_slice(&resp.body).map_err(|_| blocked())?;
        data["chatroom"]["id"].as_u64().ok_or_else(blocked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kick::Credentials;
    use crate::kick::testing::FakeHttp;
    use std::io::Write;
    use std::net::TcpStream;
    use std::sync::atomic::AtomicBool;

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    #[test]
    fn authorize_url_has_pkce_state_and_the_exact_redirect() {
        let port = free_port();
        let auth = Authorization::start_on("abc", &[port], Endpoints::kick()).unwrap();
        assert!(auth.url.starts_with("https://id.kick.com/oauth/authorize?"));
        assert_eq!(auth.redirect_uri, format!("http://localhost:{port}/kick/callback"));
        for part in [
            "response_type=code",
            "client_id=abc",
            "code_challenge_method=S256",
            "code_challenge=",
            "state=",
            &format!("redirect_uri=http%3A%2F%2Flocalhost%3A{port}%2Fkick%2Fcallback"),
            "scope=user%3Aread%20channel%3Aread%20chat%3Awrite%20moderation%3Aban%20moderation%3Achat_message%3Amanage",
        ] {
            assert!(auth.url.contains(part), "{part} en {}", auth.url);
        }
    }

    #[test]
    fn a_busy_first_port_falls_back_to_the_second() {
        let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (p1, p2) = (busy.local_addr().unwrap().port(), free_port());
        let auth = Authorization::start_on("abc", &[p1, p2], Endpoints::kick()).unwrap();
        assert_eq!(auth.redirect_uri, redirect_uri(p2));
    }

    #[test]
    fn both_ports_busy_is_a_clear_error() {
        let (a, b) = (std::net::TcpListener::bind("127.0.0.1:0").unwrap(), std::net::TcpListener::bind("127.0.0.1:0").unwrap());
        let ports = [a.local_addr().unwrap().port(), b.local_addr().unwrap().port()];
        let error = Authorization::start_on("abc", &ports, Endpoints::kick()).err().unwrap().to_string();
        assert!(error.contains(&ports[0].to_string()) && error.contains(&ports[1].to_string()), "{error}");
    }

    #[test]
    fn finish_exchanges_the_code_with_secret_and_verifier() {
        let token =
            FakeHttp::start(vec![(200, r#"{"access_token":"a","refresh_token":"r","token_type":"Bearer","expires_in":3600}"#.into())]);
        let port = free_port();
        let auth = Authorization::start_on("abc", &[port], Endpoints::local(&token.base())).unwrap();
        let state = auth.state().to_string();
        let browser = std::thread::spawn(move || {
            for path in ["/kick/callback?state=otro&code=x".to_string(), format!("/kick/callback?code=c1&state={state}")] {
                let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
                write!(stream, "GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
                let mut page = String::new();
                std::io::Read::read_to_string(&mut stream, &mut page).unwrap();
            }
        });
        let tokens = auth.finish(&Credentials { id: "abc".into(), secret: "s".into() }, &AtomicBool::new(false)).unwrap();
        browser.join().unwrap();
        assert_eq!((tokens.access_token.as_str(), tokens.refresh_token.as_str()), ("a", "r"));
        let body = &token.requests()[0].body;
        for part in [
            "grant_type=authorization_code",
            "client_id=abc",
            "client_secret=s",
            "code=c1",
            "code_verifier=",
            &format!("redirect_uri=http%3A%2F%2Flocalhost%3A{port}%2Fkick%2Fcallback"),
        ] {
            assert!(body.contains(part), "{part} en {body}");
        }
    }

    // --- Cliente ---

    use parking_lot::Mutex;
    use serde_json::{Value, json};
    use std::sync::Arc;

    fn client(server: &FakeHttp) -> Client {
        Client::new(Credentials { id: "abc".into(), secret: "s".into() }, "a".into(), "r".into(), Endpoints::local(&server.base()))
    }

    #[test]
    fn me_reads_the_broadcaster_and_slug() {
        let server = FakeHttp::start(vec![(200, r#"{"data":[{"broadcaster_user_id":7,"slug":"canal"}],"message":"OK"}"#.into())]);
        assert_eq!(client(&server).me().unwrap(), Channel { broadcaster_user_id: 7, slug: "canal".into() });
        let req = &server.requests()[0];
        assert_eq!((req.method.as_str(), req.path.as_str()), ("GET", "/public/v1/channels"));
        assert_eq!(req.header("authorization"), Some("Bearer a"));
    }

    #[test]
    fn send_posts_a_user_message() {
        let server = FakeHttp::start(vec![(200, r#"{"data":{"is_sent":true,"message_id":"x"},"message":"OK"}"#.into())]);
        client(&server).send(7, "hola").unwrap();
        let req = &server.requests()[0];
        assert_eq!(req.path, "/public/v1/chat");
        assert_eq!(serde_json::from_str::<Value>(&req.body).unwrap(), json!({"type":"user","broadcaster_user_id":7,"content":"hola"}));
    }

    #[test]
    fn an_expired_token_is_refreshed_once_and_retried() {
        let server = FakeHttp::start(vec![
            (401, r#"{"message":"Unauthorized"}"#.into()),
            (200, r#"{"access_token":"a2","refresh_token":"r2"}"#.into()),
            (200, r#"{"data":{"is_sent":true},"message":"OK"}"#.into()),
        ]);
        let c = client(&server);
        let seen = Arc::new(Mutex::new(None));
        let s = seen.clone();
        c.set_on_refresh(move |a, r| *s.lock() = Some((a, r)));
        c.send(7, "hola").unwrap();
        assert_eq!(*seen.lock(), Some(("a2".into(), "r2".into())));
        assert_eq!(c.tokens(), ("a2".into(), "r2".into()));
        let reqs = server.requests();
        assert!(
            reqs[1].body.contains("grant_type=refresh_token")
                && reqs[1].body.contains("client_secret=s")
                && reqs[1].body.contains("refresh_token=r")
        );
        assert_eq!(reqs[2].header("authorization"), Some("Bearer a2"));
    }

    #[test]
    fn a_rejected_refresh_means_reconnect() {
        let server = FakeHttp::start(vec![(401, "{}".into()), (400, r#"{"error":"invalid_grant"}"#.into())]);
        let error = client(&server).send(7, "hola").unwrap_err();
        assert!(needs_login(&error));
        assert_eq!(server.requests().len(), 2, "sin bucles de reintento");
    }

    #[test]
    fn a_second_401_after_refreshing_means_reconnect() {
        let server = FakeHttp::start(vec![
            (401, "{}".into()),
            (200, r#"{"access_token":"a2","refresh_token":"r2"}"#.into()),
            (401, "{}".into()),
        ]);
        assert!(needs_login(&client(&server).send(7, "hola").unwrap_err()));
        assert_eq!(server.requests().len(), 3);
    }

    #[test]
    fn timeout_sends_minutes_and_ban_is_permanent() {
        let server = FakeHttp::start(vec![(200, "{}".into()), (200, "{}".into())]);
        let c = client(&server);
        c.ban(7, 1002, Some(10), "").unwrap();
        c.ban(7, 1002, None, "spam").unwrap();
        let body = |i: usize| serde_json::from_str::<Value>(&server.requests()[i].body).unwrap();
        assert_eq!(body(0), json!({"broadcaster_user_id":7,"user_id":1002,"duration":10}));
        assert_eq!(body(1), json!({"broadcaster_user_id":7,"user_id":1002,"reason":"spam"}));
        assert_eq!(server.requests()[0].path, "/public/v1/moderation/bans");
    }

    #[test]
    fn ban_reasons_are_cut_to_100_characters() {
        let server = FakeHttp::start(vec![(200, "{}".into())]);
        client(&server).ban(7, 1002, None, &"x".repeat(150)).unwrap();
        let body: Value = serde_json::from_str(&server.requests()[0].body).unwrap();
        assert_eq!(body["reason"].as_str().unwrap().chars().count(), 100);
    }

    #[test]
    fn unban_and_delete_use_delete() {
        let server = FakeHttp::start(vec![(200, "{}".into()), (204, String::new())]);
        let c = client(&server);
        c.unban(7, 1002).unwrap();
        c.delete_message("m-1").unwrap();
        let reqs = server.requests();
        assert_eq!((reqs[0].method.as_str(), reqs[0].path.as_str()), ("DELETE", "/public/v1/moderation/bans"));
        assert_eq!(serde_json::from_str::<Value>(&reqs[0].body).unwrap(), json!({"broadcaster_user_id":7,"user_id":1002}));
        assert_eq!((reqs[1].method.as_str(), reqs[1].path.as_str()), ("DELETE", "/public/v1/chat/m-1"));
    }

    #[test]
    fn api_errors_show_kicks_message() {
        let server = FakeHttp::start(vec![(403, r#"{"message":"Forbidden"}"#.into())]);
        let error = client(&server).send(7, "hola").unwrap_err().to_string();
        assert_eq!(error, "Kick: Forbidden (403)");
    }

    #[test]
    fn the_chatroom_is_read_with_a_browser_user_agent() {
        let server = FakeHttp::start(vec![(200, r#"{"id":5,"chatroom":{"id":99}}"#.into())]);
        assert_eq!(client(&server).chatroom_id("canal").unwrap(), 99);
        let req = &server.requests()[0];
        assert_eq!(req.path, "/api/v2/channels/canal");
        assert!(req.header("user-agent").unwrap().starts_with("Mozilla/5.0"));
        assert_eq!(req.header("authorization"), None);
    }

    #[test]
    fn a_blocked_chatroom_lookup_asks_for_the_manual_id() {
        let server = FakeHttp::start(vec![(403, "<!DOCTYPE html><title>Just a moment...</title>".into())]);
        let error = client(&server).chatroom_id("canal").unwrap_err().to_string();
        assert!(error.contains("pega el id de la sala en Ajustes"), "{error}");
        let server = FakeHttp::start(vec![(200, "<!DOCTYPE html><title>Just a moment...</title>".into())]);
        let error = client(&server).chatroom_id("canal").unwrap_err().to_string();
        assert!(error.contains("pega el id de la sala en Ajustes"), "{error}");
    }

    #[test]
    fn revoke_posts_the_token_as_a_query() {
        let server = FakeHttp::start(vec![(200, "{}".into())]);
        revoke(&Endpoints::local(&server.base()), "r1");
        let req = &server.requests()[0];
        assert_eq!((req.method.as_str(), req.path.as_str()), ("POST", "/oauth/revoke?token=r1&token_hint_type=refresh_token"));
    }

    #[test]
    fn long_messages_are_rejected_not_split() {
        assert!(check_length(&"a".repeat(500)).is_ok());
        assert!(check_length(&"a".repeat(501)).is_err());
        assert!(check_length(&"😀".repeat(500)).is_ok());
    }
}
