//! `onda --kick-capture ARCHIVO SALA_ID [--secs N]`: guarda los frames crudos
//! del chat de una sala para escribir los tests con datos reales (anonimizados).

use super::pusher::{self, Endpoint, Frame};
use anyhow::{Context, Result};
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

const USAGE: &str = "Uso: onda --kick-capture ARCHIVO SALA_ID [--secs N]";

pub fn cli(args: &[String]) -> i32 {
    let Some(at) = args.iter().position(|a| a == "--kick-capture") else { return 2 };
    let (Some(file), Some(room)) = (args.get(at + 1), args.get(at + 2)) else {
        eprintln!("{USAGE}");
        return 2;
    };
    let Ok(room) = room.parse::<u64>() else {
        eprintln!("SALA_ID debe ser un número (chatroom.id de kick.com/api/v2/channels/SU_CANAL).\n{USAGE}");
        return 2;
    };
    let secs = match args.iter().position(|a| a == "--secs").map(|i| args.get(i + 1)) {
        None => 300,
        Some(Some(n)) if n.parse::<u64>().is_ok_and(|n| n > 0) => n.parse().unwrap_or(300),
        Some(_) => {
            eprintln!("--secs espera un número de segundos.\n{USAGE}");
            return 2;
        }
    };
    println!("Capturando el chat de la sala {room} durante {secs} s en {file}…");
    match run(&Endpoint::kick(), room, Path::new(file), Duration::from_secs(secs)) {
        Ok(lines) => {
            println!("Listo: {lines} frames en {file}.");
            println!("Pasa el archivo para anonimizarlo y BÓRRALO después: lleva nombres de usuario reales.");
            0
        }
        Err(e) => {
            eprintln!("No se pudo capturar el chat de Kick: {e:#}");
            1
        }
    }
}

/// Guarda una línea JSON por frame de texto hasta `duration` o hasta que se
/// cierre la conexión. Responde a los ping para no caerse. Devuelve las líneas.
fn run(endpoint: &Endpoint, chatroom_id: u64, path: &Path, duration: Duration) -> Result<usize> {
    let mut socket = pusher::connect(endpoint, Duration::from_secs(10))?;
    socket.get_ref().tcp().set_read_timeout(Some(Duration::from_millis(500)))?;
    let mut out = std::io::BufWriter::new(std::fs::File::create(path).with_context(|| path.display().to_string())?);
    let start = Instant::now();
    let mut lines = 0;
    while start.elapsed() < duration {
        let text = match socket.read() {
            Ok(tungstenite::Message::Text(text)) => text.to_string(),
            Ok(tungstenite::Message::Close(_)) => break,
            Ok(_) => continue,
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                continue;
            }
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => break,
            Err(e) => return Err(e.into()),
        };
        let line = serde_json::json!({"t": start.elapsed().as_millis() as u64, "frame": text});
        writeln!(out, "{line}")?;
        lines += 1;
        match pusher::parse_frame(&text) {
            Some(Frame::Established { .. }) => {
                socket.send(tungstenite::Message::Text(pusher::subscribe(&pusher::channel(chatroom_id)).into()))?
            }
            Some(Frame::Ping) => socket.send(tungstenite::Message::Text(pusher::PONG.into()))?,
            _ => {}
        }
    }
    out.flush()?;
    let _ = socket.close(None);
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kick::testing::{FakePusher, Step, established, event};

    #[test]
    fn capture_writes_one_line_per_frame() {
        let server = FakePusher::start(vec![vec![
            Step::Send(established(120)),
            Step::Expect("pusher:subscribe"),
            Step::Send(event(r"App\Events\ChatMessageEvent", "chatrooms.42.v2", r#"{"id":"m-1"}"#)),
            Step::Close,
        ]]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kick.jsonl");
        let lines = run(&Endpoint::local(server.port()), 42, &path, Duration::from_secs(5)).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), lines);
        assert!(lines >= 2);
        for line in text.lines() {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            assert!(v["t"].is_u64() && v["frame"].is_string());
        }
    }

    #[test]
    fn capture_rejects_bad_arguments() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(cli(&args(&["onda", "--kick-capture"])), 2);
        assert_eq!(cli(&args(&["onda", "--kick-capture", "f.jsonl", "sala"])), 2);
        assert_eq!(cli(&args(&["onda", "--kick-capture", "f.jsonl", "1", "--secs", "x"])), 2);
    }
}
