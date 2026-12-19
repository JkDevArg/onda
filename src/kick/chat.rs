//! Chat de Kick: eventos del canal Pusher de la sala.

use super::pusher::{self, Endpoint, Frame, PING, PONG, parse_frame};
use crate::i18n::tr;
use anyhow::{Result, anyhow, bail};
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tungstenite::Message as WsMessage;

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

/// Esperas del hilo lector.
#[derive(Clone, Debug)]
pub(crate) struct Timings {
    /// Cada cuánto vuelve a mirar si debe parar (timeout de lectura del socket).
    pub read_tick: Duration,
    /// Cuánto espera el pong tras mandar un ping.
    pub pong_wait: Duration,
    pub first_retry: Duration,
    pub max_retry: Duration,
    /// Tope del `activity_timeout` del servidor (para los tests).
    pub max_activity: Option<Duration>,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            read_tick: Duration::from_millis(500),
            pong_wait: Duration::from_secs(30),
            first_retry: Duration::from_secs(1),
            max_retry: Duration::from_secs(30),
            max_activity: None,
        }
    }
}

/// Espera antes del reintento `attempt` (desde 0): se duplica hasta el máximo.
pub(crate) fn retry_delay(timings: &Timings, attempt: u32) -> Duration {
    let factor = 1u32.checked_shl(attempt).unwrap_or(u32::MAX);
    timings.first_retry.saturating_mul(factor).min(timings.max_retry)
}

/// Mientras exista, el hilo lector sigue; al soltarlo para en menos de 1 s.
pub struct ChatHandle {
    stop: Arc<AtomicBool>,
}

impl ChatHandle {
    /// Lector que no abre ningún hilo: en los tests de interfaz un hilo que
    /// sobrevive al test despierta, al terminar, tareas del planificador de
    /// otro test y GPUI aborta el proceso.
    #[cfg(test)]
    pub(crate) fn idle() -> Self {
        ChatHandle { stop: Arc::new(AtomicBool::new(true)) }
    }
}

impl Drop for ChatHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Lee el chat de la sala en un hilo propio y manda los eventos por `events`.
// En los tests de interfaz no hay lector real (ver `ChatHandle::idle`).
#[cfg_attr(test, allow(dead_code))]
pub fn connect(chatroom_id: u64, events: async_channel::Sender<Event>) -> ChatHandle {
    connect_to(Endpoint::kick(), chatroom_id, events, Timings::default())
}

pub(crate) fn connect_to(
    endpoint: Endpoint,
    chatroom_id: u64,
    events: async_channel::Sender<Event>,
    timings: Timings,
) -> ChatHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let spawned = std::thread::Builder::new()
        .name("onda-kick-chat".into())
        .spawn(move || read_loop(&endpoint, chatroom_id, &events, &timings, &flag));
    if let Err(e) = spawned {
        log::error!("No se pudo iniciar el lector del chat de Kick: {e}");
    }
    ChatHandle { stop }
}

fn read_loop(endpoint: &Endpoint, chatroom_id: u64, events: &async_channel::Sender<Event>, timings: &Timings, stop: &AtomicBool) {
    let mut attempt = 0u32;
    loop {
        if stop.load(Ordering::Relaxed) || events.send_blocking(Event::Status(Status::Connecting)).is_err() {
            return;
        }
        let reason = match session(endpoint, chatroom_id, events, timings, stop, &mut attempt) {
            Ok(()) => return,
            Err(e) => format!("{e:#}"),
        };
        if stop.load(Ordering::Relaxed) {
            return;
        }
        log::warn!("Chat de Kick desconectado: {reason}");
        if events.send_blocking(Event::Status(Status::Disconnected(reason))).is_err() {
            return;
        }
        let until = Instant::now() + retry_delay(timings, attempt);
        attempt = attempt.saturating_add(1);
        while Instant::now() < until {
            if stop.load(Ordering::Relaxed) || events.is_closed() {
                return;
            }
            std::thread::sleep(timings.read_tick.min(until.saturating_duration_since(Instant::now())));
        }
    }
}

/// Una conexión. `Ok` si hay que parar (handle soltado o UI cerrada); `Err` con
/// el motivo si se cayó y hay que reconectar.
fn session(
    endpoint: &Endpoint,
    chatroom_id: u64,
    events: &async_channel::Sender<Event>,
    timings: &Timings,
    stop: &AtomicBool,
    attempt: &mut u32,
) -> Result<()> {
    let mut socket = pusher::connect(endpoint, Duration::from_secs(10))?;
    socket.get_ref().tcp().set_read_timeout(Some(timings.read_tick))?;
    let cap = |d: Duration| timings.max_activity.map_or(d, |max| d.min(max));
    let mut activity = cap(Duration::from_secs(120));
    let mut last_rx = Instant::now();
    let mut ping_sent: Option<Instant> = None;
    loop {
        if stop.load(Ordering::Relaxed) {
            let _ = socket.close(None);
            return Ok(());
        }
        if events.is_closed() {
            return Ok(());
        }
        match socket.read() {
            Ok(WsMessage::Text(text)) => {
                last_rx = Instant::now();
                ping_sent = None;
                match parse_frame(&text) {
                    Some(Frame::Established { activity_timeout }) => {
                        activity = cap(activity_timeout);
                        socket.send(WsMessage::Text(pusher::subscribe(&pusher::channel(chatroom_id)).into()))?;
                    }
                    Some(Frame::Subscribed) => {
                        *attempt = 0;
                        if events.send_blocking(Event::Status(Status::Connected)).is_err() {
                            return Ok(());
                        }
                    }
                    Some(Frame::Ping) => socket.send(WsMessage::Text(PONG.into()))?,
                    Some(Frame::Error { code, message }) => match code {
                        Some(code) => bail!("{message} ({code})"),
                        None => bail!("{message}"),
                    },
                    Some(Frame::Event { .. }) => {
                        if let Some(event) = parse_event(&text)
                            && events.send_blocking(event).is_err()
                        {
                            return Ok(());
                        }
                    }
                    Some(Frame::Pong) | None => {}
                }
            }
            Ok(WsMessage::Close(_)) | Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                bail!("{}", tr("Kick cerró la conexión", "Kick closed the connection"))
            }
            Ok(_) => {
                last_rx = Instant::now();
                ping_sent = None;
            }
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(e) => return Err(anyhow!(e)),
        }
        match ping_sent {
            None if last_rx.elapsed() >= activity => {
                socket.send(WsMessage::Text(PING.into()))?;
                ping_sent = Some(Instant::now());
            }
            Some(at) if at.elapsed() >= timings.pong_wait => {
                bail!("{}", trf!("Kick no respondió al ping en {} s", "Kick did not answer the ping in {} s", timings.pong_wait.as_secs()))
            }
            _ => {}
        }
    }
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

    // --- Hilo lector ---

    use crate::kick::pusher::Endpoint;
    use crate::kick::testing::{FakePusher, Step, established, subscribed};
    use std::time::{Duration, Instant};

    const ROOM: &str = "chatrooms.42.v2";

    fn timings() -> Timings {
        Timings {
            read_tick: Duration::from_millis(50),
            pong_wait: Duration::from_millis(300),
            first_retry: Duration::from_millis(50),
            max_retry: Duration::from_millis(200),
            max_activity: Some(Duration::from_millis(300)),
        }
    }

    fn message_frame() -> String {
        fixture("message").trim().to_string()
    }

    fn start(server: &FakePusher) -> (ChatHandle, async_channel::Receiver<Event>) {
        let (tx, rx) = async_channel::unbounded();
        (connect_to(Endpoint::local(server.port()), 42, tx, timings()), rx)
    }

    /// Recoge eventos hasta que `done` diga basta (o falla a los `secs`).
    fn collect(rx: &async_channel::Receiver<Event>, secs: u64, done: impl Fn(&[Event]) -> bool) -> Vec<Event> {
        let deadline = Instant::now() + Duration::from_secs(secs);
        let mut got = Vec::new();
        while !done(&got) {
            assert!(Instant::now() < deadline, "eventos hasta ahora: {got:?}");
            match rx.try_recv() {
                Ok(e) => got.push(e),
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        got
    }

    fn has_message(events: &[Event]) -> bool {
        events.iter().any(|e| matches!(e, Event::Message(m) if m.id == "m-1"))
    }

    fn connected_script(then: Vec<Step>) -> Vec<Step> {
        let mut steps = vec![Step::Send(established(120)), Step::Expect("pusher:subscribe"), Step::Send(subscribed(ROOM))];
        steps.extend(then);
        steps
    }

    #[test]
    fn retry_delays_grow_to_the_maximum() {
        let t = Timings::default();
        let secs: Vec<u64> = (0..7).map(|a| retry_delay(&t, a).as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 16, 30, 30]);
        assert_eq!(retry_delay(&t, 200), Duration::from_secs(30));
    }

    #[test]
    fn reader_reports_connected_and_delivers_messages() {
        let server = FakePusher::start(vec![connected_script(vec![Step::Send(message_frame()), Step::Wait(Duration::from_secs(1))])]);
        let (_handle, rx) = start(&server);
        let got = collect(&rx, 5, has_message);
        assert_eq!(got[0], Event::Status(Status::Connecting));
        assert_eq!(got[1], Event::Status(Status::Connected));
        assert!(matches!(&got[2], Event::Message(m) if m.id == "m-1"));
    }

    #[test]
    fn reader_answers_ping_with_pong() {
        let server = FakePusher::start(vec![connected_script(vec![
            Step::Send(r#"{"event":"pusher:ping","data":{}}"#.into()),
            Step::Expect("pusher:pong"),
        ])]);
        let (_handle, _rx) = start(&server);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !server.received().iter().any(|f| f.contains("pusher:pong")) {
            assert!(Instant::now() < deadline, "no llegó el pong: {:?}", server.received());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn reader_reconnects_after_the_server_closes() {
        let server = FakePusher::start(vec![
            connected_script(vec![Step::Close]),
            connected_script(vec![Step::Send(message_frame()), Step::Wait(Duration::from_secs(1))]),
        ]);
        let (_handle, rx) = start(&server);
        let got = collect(&rx, 5, has_message);
        let lost = got.iter().position(|e| matches!(e, Event::Status(Status::Disconnected(_)))).expect("sin Disconnected");
        let message = got.iter().position(|e| matches!(e, Event::Message(_))).unwrap();
        assert!(lost < message);
        assert_eq!(server.connections(), 2);
    }

    #[test]
    fn reader_reconnects_when_a_pusher_error_arrives() {
        let error = r#"{"event":"pusher:error","data":{"code":4200,"message":"Reconecta, por favor"}}"#;
        let server = FakePusher::start(vec![
            connected_script(vec![Step::Send(error.into()), Step::Wait(Duration::from_millis(500))]),
            connected_script(vec![Step::Send(message_frame()), Step::Wait(Duration::from_secs(1))]),
        ]);
        let (_handle, rx) = start(&server);
        let got = collect(&rx, 5, has_message);
        let reason = got
            .iter()
            .find_map(|e| match e {
                Event::Status(Status::Disconnected(r)) => Some(r.clone()),
                _ => None,
            })
            .expect("sin Disconnected");
        assert!(reason.contains("Reconecta, por favor"), "{reason}");
    }

    #[test]
    fn reader_pings_when_idle_and_reconnects_without_pong() {
        let server = FakePusher::start(vec![
            vec![
                Step::Send(established(1)),
                Step::Expect("pusher:subscribe"),
                Step::Send(subscribed(ROOM)),
                Step::Expect("pusher:ping"),
                Step::Wait(Duration::from_secs(2)),
            ],
            connected_script(vec![Step::Wait(Duration::from_secs(1))]),
        ]);
        let started = Instant::now();
        let (_handle, _rx) = start(&server);
        while server.connections() < 2 {
            assert!(started.elapsed() < Duration::from_secs(3), "no reconectó sin pong");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn dropping_the_handle_stops_the_reader() {
        let server = FakePusher::start(vec![connected_script(vec![Step::Wait(Duration::from_secs(5))])]);
        let (handle, rx) = start(&server);
        collect(&rx, 5, |got| got.contains(&Event::Status(Status::Connected)));
        drop(handle);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match rx.try_recv() {
                Err(async_channel::TryRecvError::Closed) => break,
                _ => {
                    assert!(Instant::now() < deadline, "el hilo sigue vivo");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
}
