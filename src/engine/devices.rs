//! Captura nativa en Windows: Windows Graphics Capture (pantallas y ventanas),
//! WASAPI (micrófonos y audio del sistema) y Media Foundation (cámaras).
//!
//! Pantallas y ventanas ya se capturan (Task 4); el audio (Task 10) y las
//! cámaras (Task 11) siguen en stub: avisan una vez y no entregan nada.

use super::audio::AudioInput;
use super::capture::FrameSlot;
use crate::config::VideoSettings;
use platform::capture::{ScreenStream, StreamOptions, StreamTarget};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

// ---------- Momento de presentación ----------

/// Margen compartido para absorber variaciones en la entrega de ambas pistas.
const CAPTURE_PLAYOUT: Duration = Duration::from_millis(50);

/// Cuándo se presenta una muestra recibida en `received` que se capturó hace
/// `age_secs` (negativo: el reloj del dispositivo va adelantado). Nunca antes
/// de `earliest`: un dispositivo que entrega bloques muy tarde sigue sonando.
fn capture_deadline(received: Instant, age_secs: f64, earliest: Instant) -> Instant {
    let delta = Duration::from_secs_f64(age_secs.abs());
    let captured = if age_secs >= 0.0 { received.checked_sub(delta).unwrap_or(received) } else { received + delta };
    (captured + CAPTURE_PLAYOUT).max(earliest)
}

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

/// Lista pantallas y ventanas capturables.
pub fn list_shareable() -> ShareableContent {
    let displays = platform::sys::monitors()
        .into_iter()
        .map(|m| DisplayInfo { id: m.number, uuid: m.name, width: m.width, height: m.height })
        .collect();
    let windows = platform::capture::list_windows()
        .into_iter()
        .filter_map(|w| {
            // Un HWND cabe en 32 bits (lo garantiza Windows para la interoperabilidad con 32 bits).
            let id = u32::try_from(w.id).ok()?;
            Some(WindowInfo { id, title: w.title, app: w.process, width: w.width, height: w.height })
        })
        .collect();
    ShareableContent { displays, windows }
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

impl ScreenTarget {
    /// El origen de WGC, si existe ahora (la pantalla puede estar desconectada).
    fn stream_target(&self) -> Option<StreamTarget> {
        match self {
            ScreenTarget::Display { display, .. } => {
                let monitors = platform::sys::monitors();
                let number = display.resolve(monitors.iter().map(|m| m.number), |n| {
                    monitors.iter().find(|m| m.number == n).map(|m| m.name.clone()).unwrap_or_default()
                })?;
                monitors.iter().find(|m| m.number == number).map(|m| StreamTarget::Monitor(m.id))
            }
            ScreenTarget::Window(id) => Some(StreamTarget::Window(u64::from(*id))),
            ScreenTarget::SystemAudio => None,
        }
    }

    fn cursor(&self) -> bool {
        matches!(self, ScreenTarget::Display { cursor: true, .. })
    }
}

/// Entre dos intentos de abrir un origen que no está (pantalla dormida o
/// desconectada, ventana cerrada…).
const RETRY_AFTER: Duration = Duration::from_secs(3);
/// Cada cuánto vigila el hilo de la captura.
const WATCH_EVERY: Duration = Duration::from_millis(100);

pub struct ScreenCapture {
    cancelled: Arc<AtomicBool>,
}

impl ScreenCapture {
    /// `active`: si alguien usa los frames; sin él (sólo audio) no se regula.
    /// Mientras nadie los usa se captura 1 frame por segundo: así no se copian
    /// 30-60 por segundo para nada y al volver hay una imagen reciente.
    pub fn start(
        target: ScreenTarget,
        slot: Option<Arc<FrameSlot>>,
        _audio: Option<Arc<AudioInput>>,
        video: &VideoSettings,
        active: Option<Arc<AtomicBool>>,
    ) -> Self {
        let cancelled = Arc::new(AtomicBool::new(false));
        let Some(slot) = slot.filter(|_| !matches!(target, ScreenTarget::SystemAudio)) else {
            super::not_yet_on_windows("audio del sistema", &format!("{target:?}"));
            return Self { cancelled };
        };
        let fps = video.fps.max(1);
        let cancel = cancelled.clone();
        let spawned = std::thread::Builder::new().name("onda-screen".into()).spawn(move || {
            platform::process::set_thread_qos(platform::process::ThreadQos::UserInitiated);
            let mut stream: Option<ScreenStream> = None;
            let mut next_try = Instant::now();
            let mut warned = false;
            while !cancel.load(Ordering::Relaxed) {
                let wanted = if active.as_ref().is_none_or(|a| a.load(Ordering::Relaxed)) { fps } else { 1 };
                match &stream {
                    Some(open) if open.closed() => {
                        log::info!("El origen de captura desapareció ({target:?}); se reintentará");
                        stream = None;
                        next_try = Instant::now();
                    }
                    Some(open) => open.set_max_fps(wanted),
                    None if Instant::now() >= next_try => {
                        stream = open_stream(&target, wanted, &slot, &cancel);
                        if stream.is_none() {
                            if !warned {
                                log::warn!("Origen de captura no disponible todavía ({target:?}); se reintentará");
                                warned = true;
                            }
                            next_try = Instant::now() + RETRY_AFTER;
                        } else {
                            warned = false;
                        }
                    }
                    None => {}
                }
                std::thread::sleep(WATCH_EVERY);
            }
            if let Some(open) = stream {
                open.stop();
            }
        });
        if let Err(e) = spawned {
            log::error!("No se pudo iniciar el hilo de captura: {e}");
        }
        Self { cancelled }
    }
}

/// Abre la captura de `target` (si existe) y entrega sus frames a `slot`.
fn open_stream(target: &ScreenTarget, fps: u32, slot: &Arc<FrameSlot>, cancelled: &Arc<AtomicBool>) -> Option<ScreenStream> {
    let source = target.stream_target()?;
    let (slot, cancelled) = (slot.clone(), cancelled.clone());
    let interval = Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));
    let sink: platform::capture::FrameSink = Arc::new(move |frame, captured: Instant| {
        // La captura se ha cerrado: lo que entregue mientras se detiene ya no cuenta.
        if cancelled.load(Ordering::Relaxed) {
            return;
        }
        let now = Instant::now();
        let age = now.saturating_duration_since(captured).as_secs_f64();
        slot.schedule(capture_deadline(now, age, now.checked_sub(interval).unwrap_or(now)), frame);
    });
    let opts = StreamOptions { show_cursor: target.cursor(), max_fps: fps };
    match ScreenStream::start(source, opts, sink) {
        Ok(stream) => {
            log::info!("Capturando {target:?}");
            Some(stream)
        }
        Err(e) => {
            log::debug!("No se pudo abrir la captura de {target:?}: {e}");
            None
        }
    }
}

impl Drop for ScreenCapture {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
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
    fn simultaneous_capture_uses_one_deadline_despite_different_callback_latency() {
        let capture = Instant::now();
        for lag_ms in [2, 17, 38] {
            let lag = Duration::from_millis(lag_ms);
            let arrived = capture + lag;
            assert_eq!(capture_deadline(arrived, lag.as_secs_f64(), arrived), capture + CAPTURE_PLAYOUT);
        }
        let late = capture + Duration::from_millis(150);
        let first_sample = late - Duration::from_millis(21);
        assert_eq!(capture_deadline(late, 0.15, first_sample), first_sample);
    }

    #[test]
    fn displays_resolve_by_number_and_by_name() {
        use super::super::capture::DisplayRef;
        let main = platform::sys::monitors().into_iter().find(|m| m.primary).unwrap();
        let by_number = ScreenTarget::Display { display: DisplayRef::Id(main.number), cursor: true };
        let by_name = ScreenTarget::Display { display: DisplayRef::Uuid(main.name.to_lowercase()), cursor: false };
        assert_eq!(by_number.stream_target(), Some(StreamTarget::Monitor(main.id)));
        assert_eq!(by_name.stream_target(), Some(StreamTarget::Monitor(main.id)));
        let gone = ScreenTarget::Display { display: DisplayRef::Uuid(r"\\.\DISPLAY99".into()), cursor: true };
        assert_eq!(gone.stream_target(), None, "nunca otra pantalla en lugar de la elegida");
        assert!(by_number.cursor() && !by_name.cursor());
    }

    #[test]
    #[ignore = "hw: captura la pantalla principal"]
    fn screen_capture_fills_the_slot() {
        use super::super::capture::DisplayRef;
        let main = platform::sys::monitors().into_iter().find(|m| m.primary).unwrap();
        let slot = Arc::new(FrameSlot::default());
        let target = ScreenTarget::Display { display: DisplayRef::Id(main.number), cursor: true };
        let video = VideoSettings::default();
        let capture = ScreenCapture::start(target, Some(slot.clone()), None, &video, None);
        let start = Instant::now();
        while slot.get().is_none() && start.elapsed() < Duration::from_secs(3) {
            slot.present_through(Instant::now() + Duration::from_millis(100));
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(capture);
        let frame = slot.get().expect("llega un frame de la pantalla");
        assert_eq!((frame.width() as u32, frame.height() as u32), (main.width, main.height));
    }

    #[test]
    fn the_main_display_is_listed() {
        let content = list_shareable();
        assert!(content.displays.iter().any(|d| d.id == main_display_id()));
        assert!(content.displays.iter().all(|d| d.width > 0 && d.height > 0 && d.uuid.starts_with(r"\\.\DISPLAY")));
    }
}
