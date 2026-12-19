//! Comandos de moderación del panel (`/ban`, `/unban`, `/timeout`) para Kick.
//! Se escriben como en Twitch; Kick pide el id del usuario, que sale del panel.

use crate::i18n::tr;
use crate::twitch::commands::Command;

/// Lo que se le pide a la API de Kick.
#[derive(Debug, PartialEq)]
pub enum Action {
    Ban { user_id: u64, reason: String },
    Unban { user_id: u64 },
    Timeout { user_id: u64, minutes: u32, reason: String },
}

/// Pasa un comando ya leído a una acción de Kick. `find` da el id de Kick de un
/// nombre (el del último mensaje suyo en el panel).
pub fn to_action(command: Command, find: impl Fn(&str) -> Option<String>) -> Result<Action, String> {
    let user_id = |name: &str| -> Result<u64, String> {
        find(name)
            .and_then(|id| id.parse().ok())
            .ok_or_else(|| tr("No hay mensajes de ese usuario en Kick", "There are no messages from that user on Kick").to_string())
    };
    match command {
        Command::Ban { user, reason } => Ok(Action::Ban { user_id: user_id(&user)?, reason }),
        Command::Unban(user) => Ok(Action::Unban { user_id: user_id(&user)? }),
        Command::Timeout { user, seconds, reason } => {
            let minutes = seconds.div_ceil(60);
            if !(1..=10_080).contains(&minutes) {
                return Err(tr("El timeout de Kick va de 1 minuto a 7 días", "Kick timeouts go from 1 minute to 7 days").into());
            }
            Ok(Action::Timeout { user_id: user_id(&user)?, minutes, reason })
        }
        _ => Err(tr("Ese comando sólo funciona en Twitch", "That command only works on Twitch").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(name: &str) -> Option<String> {
        (name == "ana_prueba").then(|| "1001".into())
    }

    fn action(text: &str) -> Result<Action, String> {
        to_action(crate::twitch::commands::parse(text).unwrap().unwrap(), find)
    }

    #[test]
    fn moderation_commands_map_to_kick_actions() {
        assert_eq!(action("/ban ana_prueba spam"), Ok(Action::Ban { user_id: 1001, reason: "spam".into() }));
        assert_eq!(action("/unban @Ana_Prueba"), Ok(Action::Unban { user_id: 1001 }));
        assert_eq!(action("/untimeout ana_prueba"), Ok(Action::Unban { user_id: 1001 }));
        assert_eq!(action("/timeout ana_prueba 61 calma"), Ok(Action::Timeout { user_id: 1001, minutes: 2, reason: "calma".into() }));
        assert_eq!(action("/timeout ana_prueba"), Ok(Action::Timeout { user_id: 1001, minutes: 10, reason: String::new() }));
    }

    #[test]
    fn unknown_users_and_twitch_only_commands_are_errors() {
        assert_eq!(action("/ban nadie"), Err("No hay mensajes de ese usuario en Kick".into()));
        assert_eq!(action("/slow 10"), Err("Ese comando sólo funciona en Twitch".into()));
        assert!(action("/timeout ana_prueba 1209600").unwrap_err().contains("7 días"));
        assert_eq!(action("/timeout ana_prueba 604800"), Ok(Action::Timeout { user_id: 1001, minutes: 10080, reason: String::new() }));
    }
}
