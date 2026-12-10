//! Fuente de vídeo (archivo). Pendiente en Windows (fase 2: Media Foundation
//! `IMFSourceReader`); por ahora la fuente se dibuja vacía y lo avisa en el log.
//! La versión de macOS está en upstream (`src/engine/media.rs`).

use super::audio::AudioInput;
use super::capture::FrameSlot;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Ajustes que cambian sin reiniciar la reproducción.
pub struct VideoControl {
    pub audio: Arc<AudioInput>,
    pub looping: AtomicBool,
}

impl Default for VideoControl {
    fn default() -> Self {
        Self { audio: Arc::new(AudioInput::default()), looping: AtomicBool::new(true) }
    }
}

/// Reproduce mientras existe; al soltarlo se detiene.
pub struct VideoPlayer {
    cancelled: Arc<AtomicBool>,
    control: Arc<VideoControl>,
}

impl VideoPlayer {
    /// `active`: si alguien usa los frames. Mientras no (ventana oculta y sin
    /// emisión ni grabación) el reloj y el audio siguen, pero no se decodifica la
    /// imagen; al volver, se retoma en el punto en que va la reproducción.
    pub fn start(path: &str, slot: Arc<FrameSlot>, control: Arc<VideoControl>, active: Arc<AtomicBool>, fps: u32) -> Self {
        let _ = (slot, active, fps);
        super::not_yet_on_windows("vídeo", path);
        Self { cancelled: Arc::new(AtomicBool::new(false)), control }
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.control.audio.clear();
    }
}

