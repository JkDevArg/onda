//! Protocolo Pusher del chat de Kick (lo que usa kick.com en el navegador).

use crate::i18n::tr;
use crate::twitch::http;
use anyhow::{Result, anyhow};
use serde_json::Value;
use std::time::Duration;

/// Dónde está el servidor Pusher.
#[derive(Clone, Debug, PartialEq)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
    pub path: String,
    pub tls: bool,
}

impl Endpoint {
    /// El clúster `us2` con la clave pública de kick.com.
    pub fn kick() -> Self {
        Self {
            host: "ws-us2.pusher.com".into(),
            port: 443,
            path: "/app/32cbd69e4b950bf97679?protocol=7&client=js&version=8.4.0".into(),
            tls: true,
        }
    }

    #[cfg(test)]
    pub fn local(port: u16) -> Self {
        Self { host: "127.0.0.1".into(), port, path: "/app/test".into(), tls: false }
    }

    fn url(&self) -> String {
        let scheme = if self.tls { "wss" } else { "ws" };
        format!("{scheme}://{}:{}{}", self.host, self.port, self.path)
    }
}

pub type Socket = tungstenite::WebSocket<http::Conn>;

/// Abre el websocket (sólo el protocolo es de tungstenite; el TLS es el nuestro).
pub fn connect(endpoint: &Endpoint, timeout: Duration) -> Result<Socket> {
    let conn = http::connect(&endpoint.host, endpoint.port, endpoint.tls, timeout)?;
    match tungstenite::client::client(endpoint.url(), conn) {
        Ok((socket, _)) => Ok(socket),
        Err(tungstenite::HandshakeError::Failure(e)) => {
            Err(anyhow!(e).context(tr("No se pudo abrir el chat de Kick", "Could not open the Kick chat")))
        }
        Err(tungstenite::HandshakeError::Interrupted(_)) => {
            Err(anyhow!(tr("El chat de Kick no respondió a tiempo", "The Kick chat did not answer in time")))
        }
    }
}

/// Canal Pusher del chat de una sala.
pub fn channel(chatroom_id: u64) -> String {
    format!("chatrooms.{chatroom_id}.v2")
}

/// Suscripción a un canal público (sin autenticación).
pub fn subscribe(channel: &str) -> String {
    serde_json::json!({"event": "pusher:subscribe", "data": {"auth": "", "channel": channel}}).to_string()
}

pub const PING: &str = r#"{"event":"pusher:ping","data":{}}"#;
pub const PONG: &str = r#"{"event":"pusher:pong","data":{}}"#;

/// Un frame de Pusher ya interpretado.
#[derive(Clone, Debug, PartialEq)]
pub enum Frame {
    Established { activity_timeout: Duration },
    Subscribed,
    Ping,
    Pong,
    Error { code: Option<u16>, message: String },
    /// `data` es siempre el JSON interior en texto.
    Event { event: String, channel: Option<String>, data: String },
}

/// Lee un frame de texto. `data` llega como cadena JSON (doble codificación) o
/// como objeto. Lo que no es JSON con `event` da `None`.
pub fn parse_frame(text: &str) -> Option<Frame> {
    let frame: Value = serde_json::from_str(text).ok()?;
    let event = frame.get("event")?.as_str()?.to_string();
    let channel = frame.get("channel").and_then(Value::as_str).map(str::to_string);
    let (data_text, data) = match frame.get("data") {
        Some(Value::String(inner)) => (inner.clone(), serde_json::from_str(inner).unwrap_or(Value::Null)),
        Some(other) => (other.to_string(), other.clone()),
        None => ("{}".to_string(), Value::Null),
    };
    Some(match event.as_str() {
        "pusher:connection_established" => Frame::Established {
            activity_timeout: Duration::from_secs(data.get("activity_timeout").and_then(Value::as_u64).unwrap_or(120)),
        },
        "pusher_internal:subscription_succeeded" => Frame::Subscribed,
        "pusher:ping" => Frame::Ping,
        "pusher:pong" => Frame::Pong,
        "pusher:error" => Frame::Error {
            code: data.get("code").and_then(Value::as_u64).and_then(|c| u16::try_from(c).ok()),
            message: data.get("message").and_then(Value::as_str).unwrap_or_default().to_string(),
        },
        _ => Frame::Event { event, channel, data: data_text },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kick::testing::{FakePusher, Step, established};

    #[test]
    fn parse_frame_reads_double_encoded_data() {
        let text = r#"{"event":"App\\Events\\ChatMessageEvent","data":"{\"id\":\"m-1\"}","channel":"chatrooms.42.v2"}"#;
        let Some(Frame::Event { event, channel, data }) = parse_frame(text) else { panic!() };
        assert_eq!(event, r"App\Events\ChatMessageEvent");
        assert_eq!(channel.as_deref(), Some("chatrooms.42.v2"));
        assert_eq!(serde_json::from_str::<serde_json::Value>(&data).unwrap()["id"], "m-1");
    }

    #[test]
    fn parse_frame_reads_control_frames() {
        let established = r#"{"event":"pusher:connection_established","data":"{\"socket_id\":\"1.2\",\"activity_timeout\":120}"}"#;
        assert_eq!(parse_frame(established), Some(Frame::Established { activity_timeout: Duration::from_secs(120) }));
        assert_eq!(parse_frame(r#"{"event":"pusher:ping","data":{}}"#), Some(Frame::Ping));
        assert_eq!(parse_frame(r#"{"event":"pusher:pong","data":{}}"#), Some(Frame::Pong));
        assert_eq!(parse_frame(r#"{"event":"pusher_internal:subscription_succeeded","data":"{}","channel":"c"}"#), Some(Frame::Subscribed));
        assert_eq!(
            parse_frame(r#"{"event":"pusher:error","data":{"code":4201,"message":"Pong reply not received"}}"#),
            Some(Frame::Error { code: Some(4201), message: "Pong reply not received".into() })
        );
        assert_eq!(parse_frame("no es json"), None);
        assert_eq!(parse_frame(r#"{"data":{}}"#), None);
    }

    #[test]
    fn subscribe_names_the_chatroom_channel() {
        let v: serde_json::Value = serde_json::from_str(&subscribe(&channel(42))).unwrap();
        assert_eq!(v["event"], "pusher:subscribe");
        assert_eq!(v["data"]["channel"], "chatrooms.42.v2");
        assert_eq!(v["data"]["auth"], "");
        assert_eq!(parse_frame(PING), Some(Frame::Ping));
        assert_eq!(parse_frame(PONG), Some(Frame::Pong));
    }

    #[test]
    fn connect_subscribes_over_a_local_websocket() {
        let server = FakePusher::start(vec![vec![Step::Send(established(120)), Step::Expect("pusher:subscribe"), Step::Close]]);
        let mut socket = connect(&Endpoint::local(server.port()), Duration::from_secs(5)).unwrap();
        let first = socket.read().unwrap();
        assert!(matches!(parse_frame(first.to_text().unwrap()), Some(Frame::Established { .. })));
        socket.send(tungstenite::Message::Text(subscribe(&channel(42)).into())).unwrap();
        while socket.read().is_ok() {}
        assert!(server.received().iter().any(|f| f.contains(r#""channel":"chatrooms.42.v2""#)));
        assert_eq!(server.connections(), 1);
    }
}
