//! API oficial de Kick: inicio de sesión (OAuth 2.1 + PKCE, con la vuelta del
//! navegador a `localhost`) y las llamadas para escribir y moderar. Bloqueante.

use super::Credentials;
use crate::i18n::tr;
use crate::oauth::pkce::{Pkce, random_state};
use crate::oauth::{self, Service};
use crate::twitch::http::{self, Body, encode, form};
use anyhow::{Result, bail};
use serde::Deserialize;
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
}
