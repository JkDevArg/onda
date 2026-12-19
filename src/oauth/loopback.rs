//! Vuelta del navegador al iniciar sesión con OAuth (redirección a un puerto
//! local): espera el código y lo valida contra el `state`.

use crate::i18n::tr;
use anyhow::{Result, bail};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Con quién se inicia sesión: el servicio (lo que se conecta) y el proveedor
/// (quien pide el permiso). YouTube es `{ "YouTube", "Google" }`.
pub struct Service {
    pub name: &'static str,
    pub provider: &'static str,
}

/// Espera hasta 10 min la vuelta del navegador a alguno de los puertos (o
/// `cancel`). Las peticiones ajenas o con otro `state` se contestan y se ignoran.
pub fn wait_code(listeners: &[TcpListener], state: &str, service: &Service, cancel: &AtomicBool) -> Result<String> {
    let deadline = Instant::now() + Duration::from_secs(10 * 60);
    loop {
        if cancel.load(Ordering::Relaxed) {
            bail!("{}", tr("Cancelado", "Canceled"));
        }
        if Instant::now() > deadline {
            bail!("{}", tr("No se completó el inicio de sesión a tiempo. Vuelve a intentarlo.", "Sign-in was not completed in time. Try again."));
        }
        let mut idle = true;
        for listener in listeners {
            match listener.accept() {
                Ok((stream, _)) => {
                    idle = false;
                    if let Some(code) = handle_redirect(stream, state, service)? {
                        return Ok(code);
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        }
        if idle {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

const PAGE: &str = "<!doctype html><meta charset=utf-8><title>Onda</title>\
<body style=\"font:16px -apple-system,sans-serif;background:#0e0f13;color:#e6e8ee;display:grid;place-items:center;height:90vh\">\
<div style=\"text-align:center\"><h2>{title}</h2><p style=\"color:#8b93a7\">{detail}</p></div>";

/// Atiende una petición al puerto local. `Ok(Some(código))` si es la vuelta del proveedor.
fn handle_redirect(mut stream: TcpStream, state: &str, service: &Service) -> Result<Option<String>> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let read_deadline = Instant::now() + Duration::from_secs(5);
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 16 * 1024 {
        if Instant::now() >= read_deadline {
            break;
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let request = String::from_utf8_lossy(&buf);
    let request_line = request.lines().next().unwrap_or_default();
    let respond = |stream: &mut TcpStream, status: &str, title: &str, detail: &str| {
        let body = PAGE.replace("{title}", title).replace("{detail}", detail);
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    };
    let mut parts = request_line.split_whitespace();
    if parts.next() != Some("GET") {
        respond(&mut stream, "405 Method Not Allowed", "Onda", "");
        return Ok(None);
    }
    let target = parts.next().unwrap_or("/");
    let params = query_params(target);
    let param = |name: &str| params.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
    let (code, error) = (param("code"), param("error"));
    if code.is_none() && error.is_none() {
        respond(&mut stream, "404 Not Found", "Onda", "");
        return Ok(None);
    }
    if param("state").as_deref() != Some(state) {
        // Una pestaña antigua o petición ajena al puerto local no debe abortar el login activo.
        respond(
            &mut stream,
            "400 Bad Request",
            tr("Petición no válida", "Invalid request"),
            tr("Vuelve a Onda e inténtalo de nuevo.", "Go back to Onda and try again."),
        );
        return Ok(None);
    }
    if let Some(error) = error {
        respond(
            &mut stream,
            "200 OK",
            &trf!("No se ha conectado {}", "{} was not connected", service.name),
            tr("Puedes cerrar esta pestaña.", "You can close this tab."),
        );
        if error == "access_denied" {
            bail!("{}", trf!("Has rechazado el acceso en {}.", "You denied access on {}.", service.provider));
        }
        bail!("{}", trf!("{} devolvió un error: {error}", "{} returned an error: {error}", service.provider));
    }
    respond(
        &mut stream,
        "200 OK",
        &trf!("{} conectado", "{} connected", service.name),
        tr("Ya puedes cerrar esta pestaña y volver a Onda.", "You can now close this tab and go back to Onda."),
    );
    Ok(code)
}

fn percent_decode(text: &str) -> String {
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                (Some(high), Some(low)) => {
                    out.push(high * 16 + low);
                    i += 2;
                }
                _ => out.push(b'%'),
            },
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_params(target: &str) -> Vec<(String, String)> {
    let query = target.split_once('?').map(|(_, q)| q).unwrap_or_default();
    query
        .split('&')
        .filter(|kv| !kv.is_empty())
        .map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_redirect_query() {
        let params = query_params("/?state=abc&code=4%2F0AQ-x_y&scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fyoutube+x");
        assert_eq!(params[0], ("state".into(), "abc".into()));
        assert_eq!(params[1], ("code".into(), "4/0AQ-x_y".into()));
        assert_eq!(params[2].1, "https://www.googleapis.com/auth/youtube x");
        assert_eq!(percent_decode("100%"), "100%");
    }

    fn page_for(service: &Service, query: &str) -> (Result<Option<String>>, String) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        write!(client, "GET /cb?{query} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let (stream, _) = listener.accept().unwrap();
        let result = handle_redirect(stream, "s1", service);
        let mut page = String::new();
        client.read_to_string(&mut page).unwrap();
        (result, page)
    }

    #[test]
    fn pages_and_errors_name_the_service() {
        let kick = Service { name: "Kick", provider: "Kick" };
        let (code, page) = page_for(&kick, "code=c&state=s1");
        assert_eq!(code.unwrap().as_deref(), Some("c"));
        assert!(page.contains("Kick conectado") || page.contains("Kick connected"), "{page}");
        let (denied, page) = page_for(&kick, "error=access_denied&state=s1");
        let denied = denied.unwrap_err().to_string();
        assert!(denied.contains("en Kick") || denied.contains("on Kick"), "{denied}");
        assert!(page.contains("No se ha conectado Kick") || page.contains("Kick was not connected"), "{page}");
        let youtube = Service { name: "YouTube", provider: "Google" };
        let (other, _) = page_for(&youtube, "error=server_error&state=s1");
        let other = other.unwrap_err().to_string();
        assert!(other == "Google devolvió un error: server_error" || other == "Google returned an error: server_error", "{other}");
    }
}
