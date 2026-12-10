// SPDX-License-Identifier: GPL-3.0-only
//! Utilidades de red: un par de sockets conectados (despertador) y la espera
//! de lectura sobre dos sockets a la vez (WSAPoll).

use std::io;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::windows::io::AsRawSocket;
use std::time::Duration;
use windows::Win32::Networking::WinSock::{POLLERR, POLLHUP, POLLRDNORM, SOCKET, WSAPOLLFD, WSAPoll};

/// Dos sockets TCP conectados entre sí por la interfaz de bucle local, en modo
/// no bloqueante. Hace de `UnixStream::pair` en Windows.
pub fn socket_pair() -> io::Result<(TcpStream, TcpStream)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let a = TcpStream::connect(listener.local_addr()?)?;
    let local = a.local_addr()?;
    // Sólo se acepta la conexión que viene de `a` (otro proceso podría colarse).
    let b = loop {
        let (b, peer) = listener.accept()?;
        if peer == local {
            break b;
        }
    };
    for s in [&a, &b] {
        s.set_nodelay(true)?;
        s.set_nonblocking(true)?;
    }
    Ok((a, b))
}

/// Espera hasta `timeout` a que `a` o `b` tengan algo que leer (datos o cierre).
/// Devuelve qué lado está listo.
pub fn poll_readable(a: &TcpStream, b: &TcpStream, timeout: Duration) -> io::Result<(bool, bool)> {
    let mut fds = [a, b].map(|s| WSAPOLLFD { fd: SOCKET(s.as_raw_socket() as usize), events: POLLRDNORM, revents: Default::default() });
    // Se redondea hacia arriba al milisegundo: nunca antes de tiempo.
    let millis = (timeout.as_millis() + 1).min(i32::MAX as u128) as i32;
    // SAFETY: `fds` es un arreglo válido de 2 WSAPOLLFD con sockets abiertos que
    // viven durante la llamada (los préstamos de `a` y `b`).
    let ready = unsafe { WSAPoll(fds.as_mut_ptr(), fds.len() as u32, millis) };
    if ready < 0 {
        return Err(io::Error::last_os_error());
    }
    let hit = |f: &WSAPOLLFD| f.revents.0 & (POLLRDNORM.0 | POLLHUP.0 | POLLERR.0) != 0;
    Ok((hit(&fds[0]), hit(&fds[1])))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};

    #[test]
    fn poll_times_out_without_data() {
        let (_a, b) = socket_pair().unwrap();
        let (_c, d) = socket_pair().unwrap();
        let start = Instant::now();
        assert_eq!(poll_readable(&b, &d, Duration::from_millis(60)).unwrap(), (false, false));
        assert!(start.elapsed() >= Duration::from_millis(50));
    }

    #[test]
    fn poll_sees_each_side() {
        let (mut a, b) = socket_pair().unwrap();
        let (mut c, d) = socket_pair().unwrap();
        c.write_all(&[1]).unwrap();
        assert_eq!(poll_readable(&b, &d, Duration::from_secs(5)).unwrap(), (false, true));
        let mut buf = [0u8; 8];
        assert_eq!((&d).read(&mut buf).unwrap(), 1);
        a.write_all(b"hola").unwrap();
        assert_eq!(poll_readable(&b, &d, Duration::from_secs(5)).unwrap(), (true, false));
    }

    #[test]
    fn closed_peer_counts_as_readable() {
        let (a, b) = socket_pair().unwrap();
        let (_c, d) = socket_pair().unwrap();
        drop(a);
        assert_eq!(poll_readable(&b, &d, Duration::from_secs(5)).unwrap().0, true);
    }
}
