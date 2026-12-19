//! Servidores locales para probar Kick sin internet (sólo en los tests).

use parking_lot::Mutex;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Una petición recibida por `FakeHttp`. Las cabeceras van en minúsculas.
#[derive(Clone, Debug)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Recorded {
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers.iter().find(|(k, _)| *k == name).map(|(_, v)| v.as_str())
    }
}

/// Servidor HTTP en `127.0.0.1` que contesta, en orden, una respuesta por conexión.
pub struct FakeHttp {
    port: u16,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

impl FakeHttp {
    /// `(status, cuerpo)`: el cuerpo es JSON salvo que empiece por `<` (HTML).
    pub fn start(responses: Vec<(u16, String)>) -> FakeHttp {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        std::thread::spawn(move || {
            for (status, body) in responses {
                let Ok((mut sock, _)) = listener.accept() else { return };
                let Some(request) = read_request(&mut sock) else { continue };
                recorded.lock().push(request);
                let kind = if body.starts_with('<') { "text/html" } else { "application/json" };
                let head = if status == 204 {
                    "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_string()
                } else {
                    format!(
                        "HTTP/1.1 {status} Prueba\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                };
                let _ = sock.write_all(head.as_bytes());
                if status != 204 {
                    let _ = sock.write_all(body.as_bytes());
                }
                let _ = sock.flush();
            }
        });
        FakeHttp { port, requests }
    }

    pub fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().clone()
    }
}

fn read_request(sock: &mut TcpStream) -> Option<Recorded> {
    sock.set_read_timeout(Some(std::time::Duration::from_secs(5))).ok()?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let end = loop {
        if let Some(ix) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break ix;
        }
        let n = sock.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..end]).to_string();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split_whitespace();
    let (method, path) = (first.next()?.to_string(), first.next()?.to_string());
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let length: usize =
        headers.iter().find(|(k, _)| k == "content-length").and_then(|(_, v)| v.parse().ok()).unwrap_or(0);
    let mut body = buf[end + 4..].to_vec();
    while body.len() < length {
        let n = sock.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Some(Recorded { method, path, headers, body: String::from_utf8_lossy(&body).to_string() })
}

/// Un paso del guion de una conexión de `FakePusher`.
pub enum Step {
    Send(String),
    /// Lee frames hasta uno de texto que contenga la cadena (o falla tras 5 s).
    Expect(&'static str),
    Close,
    Wait(Duration),
}

/// Servidor websocket local que sigue un guion por conexión aceptada, en orden.
/// Al agotar los guiones deja de aceptar.
pub struct FakePusher {
    port: u16,
    received: Arc<Mutex<Vec<String>>>,
    connections: Arc<AtomicUsize>,
}

impl FakePusher {
    pub fn start(sessions: Vec<Vec<Step>>) -> FakePusher {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let received = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(AtomicUsize::new(0));
        let (got, count) = (received.clone(), connections.clone());
        std::thread::spawn(move || {
            for steps in sessions {
                let Ok((sock, _)) = listener.accept() else { return };
                sock.set_read_timeout(Some(Duration::from_secs(5))).ok();
                let Ok(mut ws) = tungstenite::accept(sock) else { continue };
                count.fetch_add(1, Ordering::SeqCst);
                // Cada guion en su hilo: uno que espera no impide aceptar el siguiente.
                let got = got.clone();
                std::thread::spawn(move || run_script(&mut ws, steps, &got));
            }
        });
        FakePusher { port, received, connections }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn received(&self) -> Vec<String> {
        self.received.lock().clone()
    }

    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

fn run_script(ws: &mut tungstenite::WebSocket<TcpStream>, steps: Vec<Step>, got: &Mutex<Vec<String>>) {
    for step in steps {
        match step {
            Step::Send(text) => {
                if ws.send(tungstenite::Message::Text(text.into())).is_err() {
                    return;
                }
            }
            Step::Expect(needle) => {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    assert!(Instant::now() < deadline, "FakePusher: no llegó «{needle}»");
                    match ws.read() {
                        Ok(tungstenite::Message::Text(text)) => {
                            let text = text.to_string();
                            got.lock().push(text.clone());
                            if text.contains(needle) {
                                break;
                            }
                        }
                        Ok(_) => {}
                        Err(_) => return,
                    }
                }
            }
            Step::Close => {
                let _ = ws.close(None);
                // Termina el cierre: lee hasta que el cliente responde o se va.
                while let Ok(msg) = ws.read() {
                    if let tungstenite::Message::Text(text) = msg {
                        got.lock().push(text.to_string());
                    }
                }
                return;
            }
            Step::Wait(d) => std::thread::sleep(d),
        }
    }
}

fn frame(event: &str, channel: Option<&str>, data: &serde_json::Value) -> String {
    let mut frame = serde_json::json!({"event": event, "data": data.to_string()});
    if let Some(channel) = channel {
        frame["channel"] = channel.into();
    }
    frame.to_string()
}

pub fn established(activity_secs: u64) -> String {
    frame(
        "pusher:connection_established",
        None,
        &serde_json::json!({"socket_id": "123.456", "activity_timeout": activity_secs}),
    )
}

pub fn subscribed(channel: &str) -> String {
    frame("pusher_internal:subscription_succeeded", Some(channel), &serde_json::json!({}))
}

/// Un evento con `data` doblemente codificada, como los manda Kick.
pub fn event(name: &str, channel: &str, data_json: &str) -> String {
    let data: serde_json::Value = serde_json::from_str(data_json).unwrap();
    frame(name, Some(channel), &data)
}
