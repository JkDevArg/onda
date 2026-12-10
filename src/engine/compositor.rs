//! Composición de la escena en GPU.
//!
//! Task 3: stub con la API pública del compositor Metal de Midulive. Resuelve
//! la escena a capas vacías y no renderiza nada: el motor corre sin vídeo. La
//! Task 5 lo sustituye por el compositor de Direct3D 11 (mismo contrato:
//! programa NV12 rango vídeo BT.709, preview NV12 rango completo BT.601).
//!
//! `countdown_size` e `image_size` sí responden: la interfaz los usa para
//! colocar fuentes. La cuenta atrás se mide de forma aproximada hasta que el
//! texto se rasterice con DirectWrite (fase 2).

use super::sys::PixelBuffer;
use crate::config::{ChatHighlight, ChatMessage, Countdown, Scene, TwitchAlert};
use std::collections::HashMap;
use std::sync::Arc;

/// Frame de una fuente y, si se le quita el fondo, la máscara de la persona.
pub struct SourceFrame {
    pub frame: PixelBuffer,
    pub person: Option<PixelBuffer>,
}

/// Una capa ya resuelta: contenido + rectángulo de destino en coordenadas de lienzo.
#[derive(Clone)]
pub struct Layer {
    #[allow(dead_code)]
    frame: Option<PixelBuffer>,
    #[allow(dead_code)]
    opacity: f32,
}

/// Dónde se renderiza: la salida de programa (lienzo completo, para el
/// codificador) o el preview (al tamaño exacto en pantalla).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Target {
    Program,
    Preview(u32, u32),
}

/// Recursos de GPU compartidos por los compositores (dispositivo y shaders).
#[derive(Clone)]
pub struct MetalResources;

impl MetalResources {
    pub fn prepare() -> Option<Self> {
        super::not_yet_on_windows("compositor", "Direct3D 11 llega en la Task 5");
        Some(Self)
    }
}

/// Render encolado en la GPU, pendiente de completar.
pub struct PendingRender {
    output: PixelBuffer,
    preview: Option<PixelBuffer>,
}

/// Capas que sólo van a Twitch, para ponerlas encima del frame común.
pub struct TwitchLayers {
    pub layers: Vec<Layer>,
    /// Es una prueba del editor: sólo para el preview.
    pub preview_only: bool,
}

pub struct Compositor {
    canvas: (u32, u32),
    clock: std::time::Instant,
    /// Tamaño nativo de cada fuente (según el último frame o recurso cargado).
    pub native_sizes: HashMap<u64, (f32, f32)>,
    /// Dónde queda la tarjeta del mensaje del chat en el lienzo.
    pub chat_rect: Option<(f32, f32, f32, f32)>,
    alert: Option<Arc<TwitchAlert>>,
}

impl Compositor {
    pub fn new(_gpu: MetalResources) -> Self {
        Self {
            canvas: (1920, 1080),
            clock: std::time::Instant::now(),
            native_sizes: HashMap::new(),
            chat_rect: None,
            alert: None,
        }
    }

    pub fn renderer(&self) -> super::gpu::Renderer {
        super::gpu::Renderer::Pending
    }

    pub fn set_canvas(&mut self, width: u32, height: u32) {
        self.canvas = (width, height);
    }

    pub fn release_unused_pools(&mut self, _program: bool, _preview: bool) {}

    pub fn finish_transition(&self) {}

    pub fn share_images(&mut self, _other: &Compositor) {}

    pub fn clear_images(&self) {}

    pub fn retain_sources(&mut self, keep: &HashMap<u64, bool>, _chat: Option<Arc<ChatHighlight>>) {
        self.native_sizes.retain(|id, _| keep.contains_key(id));
    }

    pub fn take_sizes_changed(&mut self) -> bool {
        false
    }

    /// Resuelve la escena en una lista de capas (no renderiza aún).
    #[cfg(test)]
    pub fn compose(&mut self, scene: &Scene, frame_for: impl FnMut(usize) -> Option<SourceFrame>) -> Vec<Layer> {
        self.compose_at(scene, crate::config::now_ms(), frame_for)
    }

    pub fn compose_at(
        &mut self,
        _scene: &Scene,
        _now_ms: u64,
        _frame_for: impl FnMut(usize) -> Option<SourceFrame>,
    ) -> Vec<Layer> {
        Vec::new()
    }

    pub fn waiting_for_images(&self) -> bool {
        false
    }

    pub fn has_fresh_images(&self) -> bool {
        false
    }

    /// Pone en hora las animaciones: `tick` es el instante del fotograma.
    pub fn set_clock(&mut self, tick: std::time::Instant) {
        self.clock = tick;
    }

    pub fn animating(&self) -> bool {
        false
    }

    pub fn update_feeds(&mut self, _messages: &Arc<Vec<ChatMessage>>, _live: bool) -> bool {
        false
    }

    pub fn needs_chat_settle(&self) -> bool {
        false
    }

    pub fn render(&mut self, layers: &[Layer], target: Target) -> Option<PixelBuffer> {
        self.render_frame(layers, target, None).map(|(frame, _)| frame)
    }

    pub fn render_frame(
        &mut self,
        layers: &[Layer],
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        let pending = self.submit_frame(layers, target, preview_size)?;
        self.complete_render(pending)
    }

    pub fn submit_frame(
        &mut self,
        _layers: &[Layer],
        _target: Target,
        _preview_size: Option<(u32, u32)>,
    ) -> Option<PendingRender> {
        None
    }

    pub fn submit_transition(
        &mut self,
        _first: &[Layer],
        _second: Option<&[Layer]>,
        _opacity: f32,
        _target: Target,
        _preview_size: Option<(u32, u32)>,
    ) -> Option<PendingRender> {
        None
    }

    pub fn complete_render(&mut self, pending: PendingRender) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        Some((pending.output, pending.preview))
    }

    pub fn full_layer(&self, frame: PixelBuffer, opacity: f32) -> Layer {
        Layer { frame: Some(frame), opacity }
    }

    pub fn render_preview_from_output(&mut self, output: &PixelBuffer, pw: u32, ph: u32) -> Option<PixelBuffer> {
        let layer = self.full_layer(output.clone(), 1.0);
        self.render(&[layer], Target::Preview(pw, ph))
    }

    /// Muestra (o quita) una alerta en las fuentes «Alertas de Twitch».
    pub fn set_twitch_alert(&mut self, alert: Option<Arc<TwitchAlert>>) {
        self.alert = alert;
    }

    /// Las capas de Twitch del último `compose` (y las olvida).
    pub fn take_twitch_layers(&mut self) -> Option<TwitchLayers> {
        None
    }

    /// Hay una alerta que pintar (o que se está yendo).
    pub fn shows_twitch_alert(&self) -> bool {
        self.alert.is_some()
    }
}

/// Tamaño de una imagen (px), leyendo sólo su cabecera.
pub fn image_size(path: &str) -> Option<(f32, f32)> {
    let (w, h) = image::image_dimensions(path).ok()?;
    (w > 0 && h > 0).then_some((w as f32, h as f32))
}

/// Tamaño aproximado de un texto en una línea a `size` px: cifras de ancho fijo
/// (0,6 em) y una caja de 1,2 em de alto. Lo sustituye DirectWrite en la fase 2.
fn approx_text_size(text: &str, size: f32) -> (f32, f32) {
    let size = size.clamp(4.0, 2000.0);
    ((text.chars().count() as f32 * size * 0.6).ceil(), (size * 1.2).ceil())
}

/// Tamaño de la caja de una cuenta atrás: el de su texto más ancho (duración
/// completa o texto final), en píxeles de lienzo.
pub fn countdown_size(countdown: &Countdown) -> Option<(f32, f32)> {
    let style = &countdown.style;
    let pad = if style.background { style.bg_padding.clamp(0.0, 1000.0).round() * 2.0 } else { 0.0 };
    countdown
        .layout_texts()
        .iter()
        .filter(|text| !text.is_empty())
        .map(|text| approx_text_size(text, style.size))
        .map(|(w, h)| (w + pad, h + pad))
        .reduce(|a, b| (a.0.max(b.0), a.1.max(b.1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn countdown_box_grows_with_padding() {
        let mut countdown = Countdown::default();
        countdown.style.background = false;
        let (w, h) = countdown_size(&countdown).unwrap();
        assert!(w > 0.0 && h > 0.0);
        countdown.style.background = true;
        countdown.style.bg_padding = 10.0;
        assert_eq!(countdown_size(&countdown), Some((w + 20.0, h + 20.0)));
    }
}
