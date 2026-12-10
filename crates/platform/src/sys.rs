// SPDX-License-Identifier: GPL-3.0-only
//! Disco, configuración regional y monitores.

use std::path::Path;
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Globalization::GetUserDefaultLocaleName;
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::core::{BOOL, HSTRING};

const MONITORINFOF_PRIMARY: u32 = 1;

/// Bytes libres para el usuario en el volumen de `path`.
pub fn disk_free_bytes(path: &Path) -> Option<u64> {
    let dir = HSTRING::from(path.as_os_str());
    let mut free = 0u64;
    // SAFETY: `dir` está terminada en NUL y `free` vive durante la llamada.
    unsafe { GetDiskFreeSpaceExW(&dir, Some(&mut free), None, None) }.ok().map(|_| free)
}

/// Configuración regional del usuario en formato BCP 47, p. ej. "es-PE".
pub fn user_locale() -> String {
    let mut buf = [0u16; 85]; // LOCALE_NAME_MAX_LENGTH
    // SAFETY: el búfer tiene el tamaño máximo que documenta la API.
    let len = unsafe { GetUserDefaultLocaleName(&mut buf) };
    if len <= 1 {
        return "en-US".to_owned();
    }
    String::from_utf16_lossy(&buf[..len as usize - 1])
}

/// Un monitor conectado.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorInfo {
    /// HMONITOR como entero (válido mientras no cambie la configuración de pantallas).
    pub id: u64,
    /// Nombre de dispositivo GDI (p. ej. `\\.\DISPLAY1`), estable entre reinicios.
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// Monitores conectados, el principal primero.
pub fn monitors() -> Vec<MonitorInfo> {
    unsafe extern "system" fn collect(monitor: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        crate::from_system_or(BOOL(1), || {
            // SAFETY: `data` es el puntero al Vec que pasamos abajo y vive durante la enumeración.
            let out = unsafe { &mut *(data.0 as *mut Vec<MonitorInfo>) };
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            // SAFETY: `info` es un MONITORINFOEXW con cbSize correcto.
            let ok = unsafe { GetMonitorInfoW(monitor, (&mut info as *mut MONITORINFOEXW).cast::<MONITORINFO>()) };
            if ok.as_bool() {
                let r = info.monitorInfo.rcMonitor;
                let end = info.szDevice.iter().position(|&c| c == 0).unwrap_or(info.szDevice.len());
                out.push(MonitorInfo {
                    id: monitor.0 as usize as u64,
                    name: String::from_utf16_lossy(&info.szDevice[..end]),
                    width: (r.right - r.left).max(0) as u32,
                    height: (r.bottom - r.top).max(0) as u32,
                    primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
                });
            }
            BOOL(1)
        })
    }
    let mut out: Vec<MonitorInfo> = Vec::new();
    // SAFETY: el callback sólo usa `out`, que vive hasta que la función retorna.
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(collect), LPARAM(&mut out as *mut _ as isize)) };
    out.sort_by_key(|m| !m.primary);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_free_of_temp_is_some() {
        assert!(disk_free_bytes(&std::env::temp_dir()).unwrap() > 0);
    }

    #[test]
    fn locale_is_bcp47() {
        let l = user_locale();
        assert!(l.contains('-') && (2..=10).contains(&l.len()), "{l}");
    }

    #[test]
    fn there_is_a_primary_monitor() {
        let m = monitors();
        let primary: Vec<_> = m.iter().filter(|m| m.primary).collect();
        assert_eq!(primary.len(), 1, "{m:?}");
        assert!(primary[0].width > 0 && primary[0].height > 0);
        assert!(!primary[0].name.is_empty());
    }
}
