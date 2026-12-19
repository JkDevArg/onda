//! Integración con Kick: chat del directo (lectura por el websocket Pusher que
//! usa kick.com) y escritura y moderación con la API oficial (OAuth 2.1 + PKCE).

use crate::config::KickClient;

#[cfg(test)]
pub mod testing;

pub mod api;
pub mod capture;
pub mod chat;
pub mod commands;
pub mod pusher;

/// App de Kick Developer con la que se inicia sesión. Kick exige el secreto.
#[derive(Clone, Debug, PartialEq)]
pub struct Credentials {
    pub id: String,
    pub secret: String,
}

/// Elige el ID y el secreto. Un valor sólo cuenta si no está vacío.
/// Con ID de entorno, el secreto es el de entorno o, si no hay, el guardado.
/// Sin él, el ID y el secreto guardados, o el secreto de entorno si falta.
pub fn resolve(env_id: Option<&str>, env_secret: Option<&str>, saved: &KickClient) -> Option<Credentials> {
    let value = |v: Option<&str>| v.map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
    let (env_id, env_secret) = (value(env_id), value(env_secret));
    let (saved_id, saved_secret) = (value(Some(&saved.id)), value(Some(&saved.secret)));
    let (id, secret) = match env_id {
        Some(id) => (Some(id), env_secret.or(saved_secret)),
        None => (saved_id, saved_secret.or(env_secret)),
    };
    Some(Credentials { id: id?, secret: secret? })
}

/// El ID de entorno (o fijado al compilar), si lo hay. El secreto sólo se lee
/// al ejecutar: nunca va dentro del exe.
fn env_id() -> Option<String> {
    std::env::var("ONDA_KICK_CLIENT_ID").ok().or_else(|| option_env!("ONDA_KICK_CLIENT_ID").map(str::to_string))
}

/// Las credenciales con que se conecta Kick (entorno y Ajustes).
pub fn credentials(saved: &KickClient) -> Option<Credentials> {
    if cfg!(test) {
        return resolve(None, None, saved);
    }
    let secret = std::env::var("ONDA_KICK_CLIENT_SECRET").ok();
    resolve(env_id().as_deref(), secret.as_deref(), saved)
}

/// Si el ID viene fijado (al compilar o por entorno): Ajustes no lo pide.
pub fn built_in_id() -> bool {
    !cfg!(test) && env_id().is_some_and(|id| !id.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_need_id_and_secret() {
        let saved = |id: &str, secret: &str| KickClient { id: id.into(), secret: secret.into() };
        let c = |id: &str, secret: &str| Some(Credentials { id: id.into(), secret: secret.into() });
        assert_eq!(resolve(None, None, &saved("", "s")), None);
        assert_eq!(resolve(None, None, &saved("id", " ")), None);
        assert_eq!(resolve(None, None, &saved(" id ", " s ")), c("id", "s"));
        assert_eq!(resolve(Some("env"), None, &saved("id", "s")), c("env", "s"));
        assert_eq!(resolve(Some("env"), Some("es"), &saved("id", "s")), c("env", "es"));
        assert_eq!(resolve(None, Some("es"), &saved("id", "")), c("id", "es"));
        assert_eq!(resolve(Some("env"), None, &saved("", "")), None);
    }

    #[test]
    fn the_secret_is_never_built_in() {
        let build = include_str!("../../build.rs");
        assert!(build.contains("ONDA_KICK_CLIENT_ID"));
        assert!(!build.contains("ONDA_KICK_CLIENT_SECRET"));
    }
}
