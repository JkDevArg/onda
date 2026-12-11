//! Captura nativa en Windows: Windows Graphics Capture (pantallas y ventanas),
//! WASAPI (micrófonos y audio del sistema) y Media Foundation (cámaras).
//!
//! Pantallas y ventanas (Task 4), audio (Task 10) y cámaras (Task 11).

use super::audio::AudioInput;
use super::capture::FrameSlot;
use crate::config::VideoSettings;
use platform::capture::{ScreenStream, StreamOptions, StreamTarget};
use platform::wasapi::{AudioStream, AudioTarget};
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
    platform::camera::list_cameras().into_iter().map(|c| DeviceInfo { id: c.id, name: c.name }).collect()
}

pub fn list_microphones() -> Vec<DeviceInfo> {
    platform::wasapi::list_inputs().into_iter().map(|d| DeviceInfo { id: d.id, name: d.name }).collect()
}

/// Micrófono por defecto del sistema.
pub fn default_microphone() -> Option<DeviceInfo> {
    platform::wasapi::default_input().map(|d| DeviceInfo { id: d.id, name: d.name })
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
        audio: Option<Arc<AudioInput>>,
        video: &VideoSettings,
        active: Option<Arc<AtomicBool>>,
    ) -> Self {
        let cancelled = Arc::new(AtomicBool::new(false));
        let Some(slot) = slot.filter(|_| !matches!(target, ScreenTarget::SystemAudio)) else {
            match audio {
                Some(input) => spawn_system_audio(input, cancelled.clone()),
                None => log::warn!("Captura de {target:?} sin imagen ni audio: no hay nada que capturar"),
            }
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

/// Lo que suena en el equipo hacia `input` hasta que se cancele; si el
/// dispositivo de salida desaparece o cambia, se vuelve a abrir.
fn spawn_system_audio(input: Arc<AudioInput>, cancelled: Arc<AtomicBool>) {
    let spawned = std::thread::Builder::new().name("onda-system-audio".into()).spawn(move || {
        let mut stream: Option<AudioStream> = None;
        let mut next_try = Instant::now();
        let mut warned = false;
        while !cancelled.load(Ordering::Relaxed) {
            if stream.as_ref().is_some_and(AudioStream::failed) {
                log::info!("La captura del audio del sistema se cortó; se reabrirá");
                stream = None;
            }
            if stream.is_none() && Instant::now() >= next_try {
                let sink_input = input.clone();
                let sink: platform::wasapi::BlockSink = Arc::new(move |block| push_block(&sink_input, block));
                match AudioStream::start(AudioTarget::Loopback, sink) {
                    Ok(open) => {
                        log::info!("Capturando el audio del sistema");
                        stream = Some(open);
                        warned = false;
                    }
                    Err(e) => {
                        if !warned {
                            log::warn!("No se pudo capturar el audio del sistema: {e:#}; se reintentará");
                            warned = true;
                        }
                        next_try = Instant::now() + RETRY_AFTER;
                    }
                }
            }
            std::thread::sleep(WATCH_EVERY);
        }
        if let Some(mut open) = stream {
            open.stop();
        }
    });
    if let Err(e) = spawned {
        log::error!("No se pudo iniciar el hilo del audio del sistema: {e}");
    }
}

impl Drop for ScreenCapture {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

// ---------- Cámara y micrófono ----------

/// Lleva un paquete de WASAPI a la entrada: 48 kHz tal cual (mono duplicado,
/// más de dos canales → delantero izquierdo y derecho); otra frecuencia, remuestreada.
pub(super) fn push_block(input: &AudioInput, block: &platform::wasapi::AudioBlock) {
    let channels = usize::from(block.channels);
    if channels == 0 {
        return;
    }
    if block.rate == super::audio::SAMPLE_RATE {
        input.push_interleaved(block.samples, channels, Some(block.time));
        return;
    }
    let samples = block.samples;
    let right = usize::from(channels > 1);
    input.push_resampled(samples.len() / channels, block.rate, Some(block.time), |i| {
        [samples[i * channels], samples[i * channels + right]]
    });
}

/// Tras un intento fallido de abrir la cámara o el micrófono, cuándo se reintenta.
const REOPEN_AFTER: Duration = Duration::from_secs(3);
/// Sin paquetes ni frames durante este tiempo, la captura se da por colgada y
/// se reabre (WASAPI entrega paquetes aunque haya silencio y una cámara, frames
/// aunque la imagen no cambie).
const STALLED_AFTER: Duration = Duration::from_secs(3);

/// Cómo quedó abierta la captura, para decidir si se reabre.
#[derive(Clone, Copy, Debug)]
enum Opened<'a> {
    /// No se pudo abrir; `retry_due`: ya pasó la espera entre intentos.
    Failed { retry_due: bool },
    /// Abierto en `device`; `broken`: falló o dejó de entregar audio.
    Running { device: &'a str, broken: bool },
}

/// Si hay que reabrir la captura. `target`: el dispositivo que tocaría abrir
/// ahora (el elegido si está conectado; si no, el predeterminado del micro);
/// `chosen`: el usuario eligió uno (una cámara siempre lo está). En directo (`follow_default` falso) no se cambia al
/// nuevo predeterminado del sistema mientras el abierto funcione, pero sí se
/// recupera el elegido cuando vuelve.
fn should_reopen(opened: Opened, target: Option<&str>, chosen: bool, follow_default: bool) -> bool {
    match opened {
        Opened::Failed { retry_due } => retry_due && target.is_some(),
        Opened::Running { broken: true, .. } => true,
        Opened::Running { device, .. } => target.is_some_and(|t| t != device) && (chosen || follow_default),
    }
}

/// El dispositivo que toca abrir: el elegido si está conectado; si no, el predeterminado.
fn mic_target(chosen: Option<&str>) -> Option<String> {
    let inputs = platform::wasapi::list_inputs();
    chosen
        .and_then(|id| inputs.iter().find(|d| d.id == id))
        .or_else(|| inputs.iter().find(|d| d.is_default))
        .map(|d| d.id.clone())
}

enum Running {
    Mic(AudioStream),
    Camera(platform::camera::CameraStream),
}

struct Open {
    running: Running,
    /// Último paquete o frame recibido.
    seen: Arc<parking_lot::Mutex<Instant>>,
}

pub struct AvCapture {
    video: bool,
    chosen: Option<String>,
    open: Option<Open>,
    opened_at: Instant,
}

impl AvCapture {
    /// `canvas`: alto y fps del lienzo; se pide el modo 16:9 de ese alto (o el
    /// más cercano). `_active` (si alguien usa los frames) no se usa: la cámara
    /// sigue entregando para que al volver la imagen esté al día.
    pub fn camera(device_id: &str, slot: Arc<FrameSlot>, canvas: (u32, u32), _active: Arc<AtomicBool>) -> Self {
        let (height, fps) = (canvas.0.max(2) & !1, canvas.1.max(1));
        let want = ((height * 16 / 9) & !1, height, fps);
        let seen = Arc::new(parking_lot::Mutex::new(Instant::now()));
        let sink_seen = seen.clone();
        let interval = Duration::from_secs_f64(1.0 / f64::from(fps));
        let sink: platform::capture::FrameSink = Arc::new(move |frame, captured: Instant| {
            let now = Instant::now();
            *sink_seen.lock() = now;
            let age = now.saturating_duration_since(captured).as_secs_f64();
            slot.schedule(capture_deadline(now, age, now.checked_sub(interval).unwrap_or(now)), frame);
        });
        let open = match platform::camera::CameraStream::start(device_id, want, sink) {
            Ok(stream) => {
                log::info!("Capturando la cámara {device_id}");
                Some(Open { running: Running::Camera(stream), seen })
            }
            Err(e) => {
                log::warn!("No se pudo abrir la cámara {device_id}: {e:#}");
                None
            }
        };
        Self { video: true, chosen: Some(device_id.to_string()), open, opened_at: Instant::now() }
    }

    /// Abre el micrófono elegido o, si no está conectado, el predeterminado.
    pub fn microphone(device_id: Option<&str>, input: Arc<AudioInput>) -> Self {
        let chosen = device_id.map(str::to_string);
        let target = mic_target(device_id);
        let seen = Arc::new(parking_lot::Mutex::new(Instant::now()));
        let sink_seen = seen.clone();
        let sink: platform::wasapi::BlockSink = Arc::new(move |block| {
            *sink_seen.lock() = Instant::now();
            push_block(&input, block);
        });
        let open = match AudioStream::start(AudioTarget::Input(target.clone()), sink) {
            Ok(stream) => {
                log::info!("Capturando el micrófono {}", stream.device_id());
                Some(Open { running: Running::Mic(stream), seen })
            }
            Err(e) => {
                log::warn!("No se pudo abrir el micrófono ({}): {e:#}", target.as_deref().unwrap_or("predeterminado"));
                None
            }
        };
        Self { video: false, chosen, open, opened_at: Instant::now() }
    }

    /// Hay que reabrir la captura (ver `should_reopen`).
    pub fn needs_restart(&self, follow_default: bool) -> bool {
        let chosen = self.chosen.as_deref();
        let opened = match &self.open {
            None => Opened::Failed { retry_due: self.opened_at.elapsed() >= REOPEN_AFTER },
            Some(open) => {
                let stalled = open.seen.lock().elapsed() >= STALLED_AFTER;
                match &open.running {
                    Running::Mic(stream) => Opened::Running { device: stream.device_id(), broken: stream.failed() || stalled },
                    Running::Camera(stream) => {
                        Opened::Running { device: chosen.unwrap_or_default(), broken: stream.failed() || stalled }
                    }
                }
            }
        };
        // Una cámara abierta y sana no se compara con nada: no hace falta enumerar.
        let target = match (self.video, opened) {
            (true, Opened::Running { broken: false, .. }) => chosen.map(str::to_string),
            (true, _) => chosen.filter(|id| platform::camera::connected(id)).map(str::to_string),
            (false, _) => mic_target(chosen),
        };
        should_reopen(opened, target.as_deref(), self.chosen.is_some(), follow_default)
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

    fn block(samples: &[f32], channels: u16, rate: u32) -> platform::wasapi::AudioBlock<'_> {
        platform::wasapi::AudioBlock { samples, channels, rate, time: Instant::now() }
    }

    #[test]
    fn mono_44100_becomes_48k_stereo() {
        let input = AudioInput::default();
        let samples: Vec<f32> = (0..4410).map(|i| (i as f32 * 0.01).sin() * 0.5).collect();
        push_block(&input, &block(&samples, 1, 44_100));
        let out = input.buffered();
        assert!((4798..=4802).contains(&out.len()), "{} frames", out.len());
        assert!(out.iter().all(|[l, r]| l == r));
        assert!(out.iter().any(|[l, _]| *l > 0.4));
    }

    #[test]
    fn six_channels_take_front_pair() {
        let input = AudioInput::default();
        let samples: Vec<f32> = (0..480).flat_map(|_| [0.1, 0.2, 0.3, 0.4, 0.5, 0.6]).collect();
        push_block(&input, &block(&samples, 6, 48_000));
        let out = input.buffered();
        assert_eq!(out.len(), 480);
        assert!(out.iter().all(|&s| s == [0.1, 0.2]));
    }

    #[test]
    fn a_working_mic_on_the_right_device_stays_open() {
        let opened = Opened::Running { device: "a", broken: false };
        assert!(!should_reopen(opened, Some("a"), true, true));
        assert!(!should_reopen(opened, Some("a"), false, false));
    }

    #[test]
    fn a_broken_or_stalled_mic_is_reopened() {
        let opened = Opened::Running { device: "a", broken: true };
        assert!(should_reopen(opened, Some("a"), false, false));
    }

    #[test]
    fn the_chosen_mic_is_taken_back_when_it_returns() {
        // Se abrió el predeterminado porque el elegido no estaba; vuelve a estar.
        let opened = Opened::Running { device: "default", broken: false };
        assert!(should_reopen(opened, Some("chosen"), true, false), "incluso en directo");
    }

    #[test]
    fn a_new_system_default_is_followed_only_off_air() {
        let opened = Opened::Running { device: "old", broken: false };
        assert!(should_reopen(opened, Some("new"), false, true));
        assert!(!should_reopen(opened, Some("new"), false, false), "en directo no se cambia");
    }

    #[test]
    fn a_failed_open_is_retried_only_after_the_wait_and_with_a_device() {
        assert!(!should_reopen(Opened::Failed { retry_due: false }, Some("a"), false, true));
        assert!(!should_reopen(Opened::Failed { retry_due: true }, None, false, true), "sin micros no hay nada que abrir");
        assert!(should_reopen(Opened::Failed { retry_due: true }, Some("a"), false, true));
    }

    #[test]
    #[ignore = "hw: abre el micrófono predeterminado (no guarda nada)"]
    fn microphone_capture_feeds_the_input() {
        let input = Arc::new(AudioInput::default());
        let mic = AvCapture::microphone(None, input.clone());
        std::thread::sleep(Duration::from_millis(500));
        assert!(!mic.needs_restart(false), "recién abierto y funcionando");
        drop(mic);
        assert!(input.buffered().len() > 4800, "llegan al menos 100 ms de audio");
    }

    #[test]
    fn microphones_are_listed_with_the_default_among_them() {
        let mics = list_microphones();
        if let Some(default) = default_microphone() {
            assert!(mics.contains(&default));
        }
        assert!(mics.iter().all(|m| !m.id.is_empty() && !m.name.is_empty()));
    }

    #[test]
    fn the_main_display_is_listed() {
        let content = list_shareable();
        assert!(content.displays.iter().any(|d| d.id == main_display_id()));
        assert!(content.displays.iter().all(|d| d.width > 0 && d.height > 0 && d.uuid.starts_with(r"\\.\DISPLAY")));
    }
}
