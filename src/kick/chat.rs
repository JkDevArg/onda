//! Chat de Kick: eventos del canal Pusher de la sala.

use super::pusher::{Frame, parse_frame};
use serde_json::Value;

/// Un mensaje del chat, tal como llega de Kick.
#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub id: String,
    pub user_id: String,
    pub username: String,
    pub color: Option<u32>,
    /// Tipos de insignia (`broadcaster`, `moderator`, `subscriber`…).
    pub badges: Vec<String>,
    pub text: String,
}

/// Estado de la lectura del chat.
#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Connecting,
    Connected,
    Disconnected(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Message(Message),
    Deleted { id: String },
    Banned { user_id: String },
    Status(Status),
}

/// Un frame del canal de la sala: mensaje, borrado o ban. El resto, `None`.
pub fn parse_event(text: &str) -> Option<Event> {
    let Some(Frame::Event { event, data, .. }) = parse_frame(text) else { return None };
    let data: Value = serde_json::from_str(&data).ok()?;
    let id_text = |v: &Value| match v {
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    };
    match event.as_str() {
        r"App\Events\ChatMessageEvent" => {
            let kind = data.get("type").and_then(Value::as_str).unwrap_or("message");
            if !matches!(kind, "message" | "reply") {
                return None;
            }
            let sender = data.get("sender")?;
            let identity = sender.get("identity");
            let color = identity
                .and_then(|i| i.get("color"))
                .and_then(Value::as_str)
                .and_then(|c| c.strip_prefix('#'))
                .filter(|c| c.len() == 6)
                .and_then(|c| u32::from_str_radix(c, 16).ok());
            let badges = identity
                .and_then(|i| i.get("badges"))
                .and_then(Value::as_array)
                .map(|list| list.iter().filter_map(|b| b.get("type")?.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            Some(Event::Message(Message {
                id: id_text(data.get("id")?)?,
                user_id: id_text(sender.get("id")?)?,
                username: sender.get("username")?.as_str()?.to_string(),
                color,
                badges,
                text: emote_text(data.get("content").and_then(Value::as_str).unwrap_or_default()),
            }))
        }
        r"App\Events\MessageDeletedEvent" => Some(Event::Deleted { id: id_text(data.get("message")?.get("id")?)? }),
        r"App\Events\UserBannedEvent" => Some(Event::Banned { user_id: id_text(data.get("user")?.get("id")?)? }),
        _ => None,
    }
}

/// `[emote:ID:nombre]` → `:nombre:`. Un trozo mal formado se deja tal cual.
pub fn emote_text(content: &str) -> String {
    const OPEN: &str = "[emote:";
    let mut out = String::with_capacity(content.len());
    let mut rest = content;
    while let Some(start) = rest.find(OPEN) {
        out.push_str(&rest[..start]);
        let after = &rest[start + OPEN.len()..];
        let parsed = after.find(']').and_then(|end| {
            let (id, name) = after[..end].split_once(':')?;
            let valid = !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) && !name.is_empty();
            valid.then(|| (name, end))
        });
        match parsed {
            Some((name, end)) => {
                out.push(':');
                out.push_str(name);
                out.push(':');
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(OPEN);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!("{}/src/kick/testdata/{name}.json", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    #[test]
    fn chat_message_is_parsed() {
        let Some(Event::Message(m)) = parse_event(&fixture("message")) else { panic!() };
        assert_eq!(
            m,
            Message {
                id: "m-1".into(),
                user_id: "1001".into(),
                username: "Ana_Prueba".into(),
                color: Some(0xE9113C),
                badges: vec!["moderator".into(), "subscriber".into()],
                text: "hola".into(),
            }
        );
    }

    #[test]
    fn emotes_become_their_name() {
        assert_eq!(emote_text("hola [emote:37226:KEKW] y [emote:1:Prr]"), "hola :KEKW: y :Prr:");
        assert_eq!(emote_text("roto [emote:12"), "roto [emote:12");
        assert_eq!(emote_text("[emote:sin_nombre] ok"), "[emote:sin_nombre] ok");
        let Some(Event::Message(m)) = parse_event(&fixture("emote")) else { panic!() };
        assert!(m.text.contains(":KEKW:") && !m.text.contains("[emote"));
    }

    #[test]
    fn a_reply_is_a_normal_message() {
        assert!(matches!(parse_event(&fixture("reply")), Some(Event::Message(_))));
    }

    #[test]
    fn deletions_and_bans_carry_their_ids() {
        assert_eq!(parse_event(&fixture("deleted")), Some(Event::Deleted { id: "m-1".into() }));
        assert_eq!(parse_event(&fixture("banned")), Some(Event::Banned { user_id: "1002".into() }));
    }

    #[test]
    fn other_events_and_garbage_are_ignored() {
        assert_eq!(parse_event(&fixture("pinned")), None);
        assert_eq!(parse_event(r#"{"event":"pusher:ping","data":{}}"#), None);
        assert_eq!(parse_event("{"), None);
    }

    #[test]
    fn a_message_without_color_has_none() {
        let mut frame: serde_json::Value = serde_json::from_str(&fixture("message")).unwrap();
        let mut data: serde_json::Value = serde_json::from_str(frame["data"].as_str().unwrap()).unwrap();
        data["sender"]["identity"]["color"] = "".into();
        frame["data"] = data.to_string().into();
        let Some(Event::Message(m)) = parse_event(&frame.to_string()) else { panic!() };
        assert_eq!(m.color, None);
        data["sender"]["identity"].as_object_mut().unwrap().remove("color");
        frame["data"] = data.to_string().into();
        let Some(Event::Message(m)) = parse_event(&frame.to_string()) else { panic!() };
        assert_eq!(m.color, None);
    }
}
