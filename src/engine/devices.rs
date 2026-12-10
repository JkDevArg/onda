//! Captura nativa en Windows: Windows Graphics Capture (pantallas y ventanas),
//! WASAPI (micrófonos y audio del sistema) y Media Foundation (cámaras).
//!
//! Task 3: la enumeración de pantallas es real (`platform::sys::monitors`);
//! las capturas son stubs que avisan una vez y no entregan frames. Las
//! implementan las Tasks 4 (pantalla), 10 (audio) y 11 (cámara).

use super::audio::AudioInput;
use super::capture::FrameSlot;
use crate::config::VideoSettings;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

// ---------- Permisos ----------

/// Windows no pide permiso para capturar la pantalla.
pub fn screen_permission() -> bool {
    true
}

pub fn request_screen_permission() -> bool {
    true
}

// ---------- Enumeración ----------

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayInfo {
    /// Número de Windows (`\\.\DISPLAY2` → 2).
    pub id: u32,
    /// Nombre de dispositivo GDI (`\\.\DISPLAY2`): identifica la pantalla
    /// aunque cambie el orden.
    pub uuid: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowInfo {
    pub id: u32,
    pub title: String,
    pub app: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShareableContent {
    pub displays: Vec<DisplayInfo>,
    pub windows: Vec<WindowInfo>,
}

/// Lista pantallas (y, más adelante, ventanas) capturables.
pub fn list_shareable() -> ShareableContent {
    let displays = platform::sys::monitors()
        .into_iter()
        .map(|m| DisplayInfo { id: m.number, uuid: m.name, width: m.width, height: m.height })
        .collect();
    ShareableContent { displays, windows: Vec::new() }
}

/// Nombre de cada pantalla por su número.
pub fn display_names() -> HashMap<u32, String> {
    platform::sys::monitors().into_iter().map(|m| (m.number, format!("Pantalla {}", m.number))).collect()
}

/// Pantalla principal.
pub fn main_display_id() -> u32 {
    platform::sys::monitors().into_iter().find(|m| m.primary).map_or(1, |m| m.number)
}

pub fn list_cameras() -> Vec<DeviceInfo> {
    Vec::new()
}

pub fn list_microphones() -> Vec<DeviceInfo> {
    Vec::new()
}

/// Micrófono por defecto del sistema.
pub fn default_microphone() -> Option<DeviceInfo> {
    None
}

/// Nombre aproximado de un dispositivo que no está conectado, sacado de su id.
/// En Windows el id de un endpoint no lleva el nombre: no hay nada que sacar.
pub fn name_from_unique_id(_id: &str) -> Option<String> {
    None
}

// ---------- Captura de pantalla / ventana / audio del sistema ----------

/// Ajustes → General → «Ocultar las notificaciones». En Windows la captura de
/// una pantalla no puede excluir los avisos; se guarda para cuando se pueda.
static HIDE_NOTIFICATIONS: AtomicBool = AtomicBool::new(true);

pub fn set_hide_notifications(on: bool) {
    HIDE_NOTIFICATIONS.store(on, Ordering::Relaxed);
}

#[derive(Clone, Debug)]
pub enum ScreenTarget {
    Display { display: super::capture::DisplayRef, cursor: bool },
    Window(u32),
    /// Sólo audio del sistema.
    SystemAudio,
}

pub struct ScreenCapture {
    _cancelled: Arc<AtomicBool>,
}

impl ScreenCapture {
    /// `active`: si alguien usa los frames; sin él (sólo audio) no se regula.
    pub fn start(
        target: ScreenTarget,
        _slot: Option<Arc<FrameSlot>>,
        _audio: Option<Arc<AudioInput>>,
        _video: &VideoSettings,
        _active: Option<Arc<AtomicBool>>,
    ) -> Self {
        let kind = if matches!(target, ScreenTarget::SystemAudio) { "audio del sistema" } else { "pantalla" };
        super::not_yet_on_windows(kind, &format!("{target:?}"));
        Self { _cancelled: Arc::new(AtomicBool::new(false)) }
    }
}

// ---------- Cámara y micrófono ----------

pub struct AvCapture {
    video: bool,
}

impl AvCapture {
    /// `active`: si alguien usa los frames. `canvas`: alto y fps del lienzo.
    pub fn camera(device_id: &str, _slot: Arc<FrameSlot>, _canvas: (u32, u32), _active: Arc<AtomicBool>) -> Self {
        super::not_yet_on_windows("cámara", device_id);
        Self { video: true }
    }

    pub fn microphone(device_id: Option<&str>, _input: Arc<AudioInput>) -> Self {
        super::not_yet_on_windows("micrófono", device_id.unwrap_or("predeterminado"));
        Self { video: false }
    }

    /// Hay que reabrir la captura. El stub nunca se reabre.
    pub fn needs_restart(&self, _follow_default: bool) -> bool {
        false
    }

    pub fn is_camera(&self) -> bool {
        self.video
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_main_display_is_listed() {
        let content = list_shareable();
        assert!(content.displays.iter().any(|d| d.id == main_display_id()));
        assert!(content.displays.iter().all(|d| d.width > 0 && d.height > 0 && d.uuid.starts_with(r"\\.\DISPLAY")));
    }
}
