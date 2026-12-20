//! Composición de la escena en la GPU con Direct3D 11, directamente sobre las
//! texturas de los frames (port del compositor Metal de Midulive).
//!
//! Cada capa es un quad; el mismo shader escribe en los planos Y y CbCr del
//! buffer de destino, así que no hay texturas intermedias ni copias por CPU:
//! - salida de programa: NV12 rango vídeo BT.709 a resolución de lienzo → codificador
//! - preview: BGRA a resolución de pantalla → la interfaz lo pinta directamente
//!
//! Los shaders, los estados y todo el `unsafe` viven en `platform::compose`;
//! aquí se resuelve la escena en capas y se calculan sus uniformes.
//!
//! Las imágenes de archivo se decodifican en otro hilo. El texto, la cuenta
//! atrás y las alertas de Twitch se dibujan con DirectWrite; las tarjetas del
//! chat todavía no (se avisa una vez en el registro).

use super::sys::{BufferPool, ColorMatrix, PixelBuffer, PixelFormat};
use crate::config::{
    ChatHighlight, ChatMessage, Countdown, CountdownFont, CountdownStyle, CountdownWeight, Mask, Scene, Source, SourceKind, TwitchAlert, contain,
};
use platform::compose::{Composer, DrawLayer, Fence, LayerUniforms, Scratch, Texture};
use std::collections::HashMap;
use std::sync::Arc;

mod twitch_alerts;

fn set_nv12(uniforms: &mut LayerUniforms, bt601: bool, video_range: bool) {
    uniforms.modes[0] = 2;
    uniforms.modes[1] = i32::from(!bt601);
    if video_range {
        uniforms.decode[0] = 16.0 / 255.0;
        uniforms.decode[1] = 255.0 / 219.0;
        uniforms.decode[2] = 255.0 / 224.0;
    }
}

#[derive(Clone)]
enum LayerContent {
    Color(u32),
    Frame(LayerFrame),
}

#[derive(Clone)]
enum LayerFrame {
    Live(PixelBuffer),
    Raster(std::rc::Rc<Raster>),
}

impl LayerFrame {
    fn buffer(&self) -> &PixelBuffer {
        match self {
            Self::Live(frame) => frame,
            Self::Raster(image) => &image.buffer,
        }
    }
}

/// Una imagen rasterizada (archivo, texto…), compartida entre los dos lienzos.
/// Sus vistas de GPU viven en el propio frame.
struct Raster {
    buffer: PixelBuffer,
}

/// Frame de una fuente y, si se le quita el fondo, la máscara de la persona.
pub struct SourceFrame {
    pub frame: PixelBuffer,
    pub person: Option<PixelBuffer>,
}

/// Forma a la que se recorta una capa (px de lienzo).
#[derive(Clone, Copy)]
struct Shape {
    w: f32,
    h: f32,
    radius: f32,
    border: f32,
    border_rgb: u32,
}

#[derive(Clone, Default)]
struct LayerFx {
    /// Máscara de la persona (quitar el fondo).
    person: Option<PixelBuffer>,
    /// Recorta a esta forma (y dibuja su borde).
    shape: Option<Shape>,
    /// Capa de sombra: desenfoque (px de lienzo) y opacidad. Usa `shape` (o la
    /// silueta de `person`) como forma.
    shadow: Option<(f32, f32)>,
}

/// Una capa ya resuelta: contenido + rectángulo de destino en coordenadas de lienzo.
#[derive(Clone)]
pub struct Layer {
    content: LayerContent,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    opacity: f32,
    /// Parte del contenido que se dibuja (u0, v0, u1, v1).
    region: [f32; 4],
    fx: LayerFx,
}

const FULL_REGION: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

/// Formato de color del buffer de destino.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Format {
    Nv12 { matrix: ColorMatrix, video_range: bool },
    Bgra,
}

impl Format {
    /// El mismo color opaco que escribe `to_target`, para el clear del destino:
    /// [Y, Cb, Cr] en un NV12, [R, G, B] en un BGRA.
    fn background(self, rgb: u32) -> [f32; 3] {
        let r = ((rgb >> 16) & 255) as f32 / 255.0;
        let g = ((rgb >> 8) & 255) as f32 / 255.0;
        let b = (rgb & 255) as f32 / 255.0;
        let Format::Nv12 { matrix, video_range } = self else { return [r, g, b] };
        let (y, cb, cr) = match matrix {
            ColorMatrix::Bt709 => {
                let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                (y, (b - y) / 1.8556, (r - y) / 1.5748)
            }
            ColorMatrix::Bt601 => {
                let y = 0.299 * r + 0.587 * g + 0.114 * b;
                (y, (b - y) / 1.772, (r - y) / 1.402)
            }
        };
        if video_range {
            [16.0 / 255.0 + y * (219.0 / 255.0), 128.0 / 255.0 + cb * (224.0 / 255.0), 128.0 / 255.0 + cr * (224.0 / 255.0)]
        } else {
            [y, 0.5 + cb, 0.5 + cr]
        }
    }

    /// Flags de destino del shader: bit0 = BT.709, bit1 = rango vídeo.
    fn flags(self) -> i32 {
        match self {
            Format::Nv12 { matrix, video_range } => i32::from(matrix == ColorMatrix::Bt709) | (i32::from(video_range) << 1),
            Format::Bgra => 0,
        }
    }
}

/// Dónde se renderiza: la salida de programa (lienzo completo, para el
/// codificador) o el preview (al tamaño exacto en pantalla).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Target {
    Program,
    Preview(u32, u32),
}

impl Target {
    fn format(self) -> Format {
        match self {
            Target::Program => Format::Nv12 { matrix: ColorMatrix::Bt709, video_range: true },
            Target::Preview(..) => Format::Bgra,
        }
    }
}

struct CachedImage {
    kind: SourceKind,
    detail: ImageDetail,
    raster: Option<std::rc::Rc<Raster>>,
    /// Desde cuándo no se ve en ningún lienzo (ver `Compositor::retain_sources`).
    hidden_since: Option<std::time::Instant>,
    /// Imagen de archivo que se está preparando en otro hilo (ver `Compositor::file_image`).
    loading: Option<std::sync::mpsc::Receiver<Option<PixelBuffer>>>,
}

/// Memoria para imágenes y textos que ya no se ven. Volver a su escena no los
/// rasteriza otra vez en el hilo de composición. Se sueltan los que llevan más
/// tiempo ocultos.
const HIDDEN_IMAGES_BYTES: u64 = 256 * 1024 * 1024;

/// Suelta las imágenes ocultas más antiguas hasta que las ocultas ocupen como
/// mucho `budget` bytes.
fn evict_hidden(cache: &mut HashMap<u64, Vec<CachedImage>>, budget: u64) {
    let mut hidden: Vec<(std::time::Instant, u64, u64)> = cache
        .iter()
        .flat_map(|(id, entries)| {
            entries.iter().filter_map(move |e| {
                let raster = e.raster.as_ref()?;
                Some((e.hidden_since?, *id, raster.buffer.width() as u64 * raster.buffer.height() as u64 * 4))
            })
        })
        .collect();
    let mut bytes: u64 = hidden.iter().map(|(.., size)| size).sum();
    hidden.sort_by_key(|(since, ..)| *since);
    for (_, id, size) in hidden {
        if bytes <= budget {
            break;
        }
        if let Some(entries) = cache.get_mut(&id) {
            entries.retain(|e| e.hidden_since.is_none());
            if entries.is_empty() {
                cache.remove(&id);
            }
        }
        bytes = bytes.saturating_sub(size);
    }
}

// Estado visible que no forma parte de la configuración de la fuente.
#[derive(PartialEq)]
enum ImageDetail {
    Static,
    Countdown { seconds: u64, finished: bool },
    Chat(Arc<ChatHighlight>, f32),
    TwitchAlert(Arc<TwitchAlert>, f32),
}

/// Recursos de GPU compartidos por los compositores: el dispositivo Direct3D 11
/// del proceso y los shaders ya compilados.
#[derive(Clone)]
pub struct GpuResources {
    composer: &'static Composer,
    name: String,
    luid: i64,
}

impl GpuResources {
    pub fn prepare() -> Option<Self> {
        let start = std::time::Instant::now();
        let gpu = platform::d3d::try_gpu()?;
        let composer = platform::compose::composer().ok()?;
        if super::frame_timings_enabled() {
            log::info!("Preparación Direct3D 11: {:.2} ms", start.elapsed().as_secs_f64() * 1000.0);
        }
        Some(Self { composer, name: gpu.adapter_name.clone(), luid: gpu.luid })
    }
}

/// Imágenes ya rasterizadas (archivos, textos, cuentas atrás, chat) por fuente.
/// La comparten los dos lienzos: una imagen no se rasteriza ni se guarda dos
/// veces. `loaded_seq` sube cuando termina una carga en segundo plano para que
/// ambos lienzos se enteren aunque el primero ya consumiera el receptor.
#[derive(Default)]
struct SharedImages {
    entries: HashMap<u64, Vec<CachedImage>>,
    loaded_seq: u64,
}

impl std::ops::Deref for SharedImages {
    type Target = HashMap<u64, Vec<CachedImage>>;
    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl std::ops::DerefMut for SharedImages {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.entries
    }
}

type ImageCache = std::rc::Rc<std::cell::RefCell<SharedImages>>;

/// Composición ya enviada a la GPU, pendiente de que termine.
pub struct PendingRender {
    fence: Option<Fence>,
    buffer: PixelBuffer,
    preview: Option<PixelBuffer>,
}

/// Capas que no van en la imagen común: la alerta de prueba del editor, que el
/// motor pinta encima del preview.
pub struct TwitchLayers {
    pub layers: Vec<Layer>,
    /// Sólo para el preview (hoy, siempre).
    pub preview_only: bool,
}

pub struct Compositor {
    gpu: GpuResources,
    canvas: (u32, u32),
    out_pool: Option<BufferPool>,
    preview_pool: Option<BufferPool>,
    cache: ImageCache,
    seen_loaded_seq: u64,
    /// Copias reducidas de las texturas que se reducen mucho (ver `reduce_strong_downscales`).
    reduced_pool: Vec<Scratch>,
    warned_format: bool,
    /// Tamaño nativo de cada fuente (según el último frame o recurso cargado).
    pub native_sizes: HashMap<u64, (f32, f32)>,
    sizes_changed: bool,
    /// Mensaje del chat que pintan las fuentes «Chat individual»; sin él no se ven.
    chat: Option<Arc<ChatHighlight>>,
    /// Cuándo empieza a entrar ese mensaje (al acabar de irse el anterior).
    chat_since: Option<std::time::Instant>,
    /// Mensaje que se está yendo, desde cuándo y dónde estaba.
    chat_leaving: Option<(Arc<ChatHighlight>, std::time::Instant, ChatPose)>,
    /// Instante del fotograma que se compone: con él avanzan las animaciones del
    /// mensaje, a pasos iguales aunque la composición empiece antes o después.
    clock: std::time::Instant,
    /// Queda por renderizar al menos el fotograma final reposado (ya dentro o ya fuera).
    chat_settling: bool,
    /// Dónde queda la tarjeta de ese mensaje en el lienzo (x, y, ancho, alto), ya reposada.
    pub chat_rect: Option<(f32, f32, f32, f32)>,
    /// Alerta de Twitch que se ve y su animación.
    alert: twitch_alerts::Shown,
    /// Capas de la alerta de prueba del último `compose` (ver `take_twitch_layers`).
    twitch_layers: Vec<Layer>,
}

impl Compositor {
    pub fn new(gpu: GpuResources) -> Self {
        Self {
            gpu,
            canvas: (0, 0),
            out_pool: None,
            preview_pool: None,
            cache: ImageCache::default(),
            seen_loaded_seq: 0,
            reduced_pool: Vec::new(),
            warned_format: false,
            native_sizes: HashMap::new(),
            sizes_changed: false,
            chat: None,
            chat_since: None,
            chat_leaving: None,
            clock: std::time::Instant::now(),
            chat_settling: false,
            chat_rect: None,
            alert: Default::default(),
            twitch_layers: Vec::new(),
        }
    }

    /// Dispositivo con el que compone.
    pub fn renderer(&self) -> super::gpu::Renderer {
        super::gpu::Renderer::Direct3D { name: self.gpu.name.clone(), luid: self.gpu.luid }
    }

    pub fn set_canvas(&mut self, width: u32, height: u32) {
        if self.canvas != (width, height) {
            self.canvas = (width, height);
            self.out_pool = None;
        }
    }

    pub fn release_unused_pools(&mut self, program: bool, preview: bool) {
        if !program {
            self.out_pool = None;
        }
        if !preview {
            self.preview_pool = None;
        }
        if !program && !preview {
            self.reduced_pool.clear();
        }
    }

    /// Al acabar el fundido sólo sobran los buffers intermedios. Los pools
    /// conservan los que siguen usando el preview o el codificador.
    pub fn finish_transition(&self) {
        for pool in self.out_pool.iter().chain(&self.preview_pool) {
            pool.release_unused();
        }
    }

    /// Usa la caché de imágenes de `other` (deben componer en el mismo hilo).
    pub fn share_images(&mut self, other: &Compositor) {
        self.cache = other.cache.clone();
    }

    /// Ambos lienzos están inactivos. Al despertar se resolverá la escena actual.
    pub fn clear_images(&self) {
        self.cache.borrow_mut().clear();
    }

    /// Conserva el tamaño de las fuentes de ambas escenas para el editor.
    /// Sólo los ids con valor true siguen mostrando una imagen en algún lienzo.
    pub fn retain_sources(&mut self, keep: &HashMap<u64, bool>, chat: Option<Arc<ChatHighlight>>) {
        let chat_changed = self.chat != chat;
        let now = std::time::Instant::now();
        let same_message = matches!((&self.chat, &chat), (Some(old), Some(new)) if old.key == new.key);
        if chat_changed && !same_message {
            let pose = self.chat_entrance();
            if let Some(old) = self.chat.take().filter(|_| pose.opacity > 0.0) {
                self.chat_leaving = Some((old, self.clock, pose));
            }
            let free = self.chat_leaving.as_ref().map_or(self.clock, |(_, since, _)| self.clock.max(*since + CHAT_EXIT));
            self.chat_since = chat.is_some().then_some(free);
            self.chat_settling = true;
        }
        self.chat = chat;
        let mut cache = self.cache.borrow_mut();
        cache.retain(|id, entries| {
            if keep.get(id) == Some(&true) {
                entries.iter_mut().for_each(|e| e.hidden_since = None);
                return true;
            }
            // Las cuentas atrás y el chat cambian solos: no merece la pena guardarlos.
            entries.retain(|e| e.detail == ImageDetail::Static && e.raster.is_some());
            entries.iter_mut().for_each(|e| _ = e.hidden_since.get_or_insert(now));
            !entries.is_empty()
        });
        evict_hidden(&mut cache, HIDDEN_IMAGES_BYTES);
        drop(cache);
        let previous = self.native_sizes.len();
        self.native_sizes.retain(|id, _| keep.contains_key(id));
        self.sizes_changed |= self.native_sizes.len() != previous;
    }

    fn note_size(&mut self, id: u64, size: (f32, f32)) {
        self.sizes_changed |= self.native_sizes.insert(id, size) != Some(size);
    }

    pub fn take_sizes_changed(&mut self) -> bool {
        std::mem::take(&mut self.sizes_changed)
    }

    /// Resuelve la escena en una lista de capas (no renderiza aún).
    #[cfg(test)]
    pub fn compose(&mut self, scene: &Scene, frame_for: impl FnMut(usize) -> Option<SourceFrame>) -> Vec<Layer> {
        self.compose_at(scene, crate::config::now_ms(), frame_for)
    }

    pub fn compose_at(
        &mut self,
        scene: &Scene,
        now_ms: u64,
        mut frame_for: impl FnMut(usize) -> Option<SourceFrame>,
    ) -> Vec<Layer> {
        self.seen_loaded_seq = self.cache.borrow().loaded_seq;
        self.chat_rect = None;
        self.twitch_layers.clear();
        let mut layers = Vec::with_capacity(scene.sources.len());
        // Las alertas van encima de todo lo demás.
        let mut on_top = Vec::new();
        for (index, source) in scene.sources.iter().enumerate() {
            if !source.visible || source.w < 1.0 || source.h < 1.0 || source.opacity <= 0.001 {
                continue;
            }
            let frame = match &source.kind {
                SourceKind::TwitchAlerts(style) => {
                    self.compose_twitch_alerts(source, style, &mut on_top);
                    continue;
                }
                SourceKind::ChatFeed(_) => {
                    self.note_size(source.id, (source.w, source.h));
                    super::not_yet_on_windows("chat", "se dibuja con DirectWrite en la fase 2");
                    continue;
                }
                SourceKind::Color { rgb } => {
                    self.note_size(source.id, (source.w, source.h));
                    layers.push(Layer {
                        content: LayerContent::Color(*rgb),
                        x: source.x,
                        y: source.y,
                        w: source.w,
                        h: source.h,
                        opacity: source.opacity,
                        region: FULL_REGION,
                        fx: LayerFx::default(),
                    });
                    continue;
                }
                SourceKind::Image { path } => {
                    let loaded = self.file_image(source, path);
                    self.seen_loaded_seq = self.cache.borrow().loaded_seq;
                    loaded.map(|image| (LayerFrame::Raster(image), None))
                }
                SourceKind::Text { text, size, rgb } => self
                    .cached(source, ImageDetail::Static, |_| rasterize_card(&text_card(text, *size, *rgb)?))
                    .map(|image| (LayerFrame::Raster(image), None)),
                SourceKind::Countdown(countdown) => {
                    let detail = ImageDetail::Countdown {
                        seconds: countdown.remaining_secs(now_ms),
                        finished: countdown.is_finished(now_ms),
                    };
                    self.cached(source, detail, |_| {
                        rasterize_card(&countdown_card(&countdown.display_text(now_ms), &countdown.style)?)
                    })
                    .map(|image| (LayerFrame::Raster(image), None))
                }
                SourceKind::Chat(style) => {
                    let Some((chat, pose)) = self.shown_chat() else {
                        // Ya se ha ido (o no había): sobra su tarjeta.
                        self.cache.borrow_mut().remove(&source.id);
                        continue;
                    };
                    let wrap = source.w.max(120.0);
                    let drawing = std::time::Instant::now();
                    let mut drawn = false;
                    let image = self.cached(source, ImageDetail::Chat(chat.clone(), wrap), |_| {
                        drawn = true;
                        text_raster("mensaje del chat")
                    });
                    // Lo que tarda en dibujarse no se descuenta de su entrada: no la empieza a saltos.
                    if drawn && let Some(since) = &mut self.chat_since {
                        *since += drawing.elapsed();
                    }
                    let Some(frame) = image else { continue };
                    let (iw, ih) = (frame.buffer.width() as f32, frame.buffer.height() as f32);
                    if iw < 1.0 || ih < 1.0 {
                        continue;
                    }
                    self.note_size(source.id, (iw, ih));
                    // Si no cabe en su rectángulo, se reduce.
                    let fit = (source.w / iw).min(source.h / ih).min(1.0);
                    // Sólo se desplaza: cambiar el tamaño del texto en cada fotograma lo hace temblar.
                    let opacity = source.opacity * pose.opacity;
                    // En horizontal va pegado al borde inferior izquierdo del rectángulo (crece
                    // hacia arriba); en vertical, centrado en él.
                    let vertical = self.canvas.1 > self.canvas.0;
                    let (w, h) = (iw * fit, ih * fit);
                    let (x, y) = if vertical {
                        (source.x + (source.w - w) / 2.0, source.y + (source.h - h) / 2.0)
                    } else {
                        (source.x, source.y + source.h - h)
                    };
                    if self.chat.is_some() {
                        self.chat_rect = Some((x, y, w, h));
                    }
                    let y = y + pose.drop * (h * 0.4).clamp(16.0, 64.0);
                    // Sombra suave con la forma de la tarjeta, para que se lea sobre lo que tape.
                    let size = style.size.clamp(8.0, 400.0) * fit;
                    let radius = (size as f64 * CHAT_RADIUS) as f32;
                    let blur = (size * 0.6).clamp(6.0, 48.0);
                    layers.push(Layer {
                        content: LayerContent::Color(0),
                        x: x - blur * 1.5,
                        y: y - blur * 1.5 + blur * 0.45,
                        w: w + blur * 3.0,
                        h: h + blur * 3.0,
                        opacity,
                        region: FULL_REGION,
                        fx: LayerFx {
                            shape: Some(Shape { w, h, radius, border: 0.0, border_rgb: 0 }),
                            shadow: Some((blur, 0.45)),
                            ..LayerFx::default()
                        },
                    });
                    layers.push(Layer {
                        content: LayerContent::Frame(LayerFrame::Raster(frame)),
                        x,
                        y,
                        w,
                        h,
                        opacity,
                        region: FULL_REGION,
                        fx: LayerFx::default(),
                    });
                    continue;
                }
                SourceKind::Display { .. }
                | SourceKind::Window { .. }
                | SourceKind::Camera { .. }
                | SourceKind::Video { .. }
                | SourceKind::Browser(_) => frame_for(index).map(|s| (LayerFrame::Live(s.frame), s.person)),
            };
            let Some((frame, person)) = frame else { continue };
            let (iw, ih) = (frame.buffer().width() as f32, frame.buffer().height() as f32);
            if iw < 1.0 || ih < 1.0 {
                continue;
            }
            // Se guarda el tamaño sin recortar: es la referencia del recorte.
            self.note_size(source.id, (iw, ih));
            // "Contain": la parte visible nunca se deforma dentro de su rectángulo.
            let ((x, y, w, h), _) = contain(source.rect(), source.crop.visible((iw, ih)));
            let region = source.crop.uv((iw, ih));
            let effects = &source.effects;
            let person = person.filter(|_| effects.remove_background);
            let radius = match effects.mask {
                Mask::None => 0.0,
                Mask::Rounded => effects.radius.max(0.0),
                Mask::Circle => 1.0e6,
            };
            let border = effects.border_width.clamp(0.0, w.min(h) / 2.0);
            // El círculo es de verdad un círculo, centrado en la imagen (no una cápsula).
            let (shape_w, shape_h) = if effects.mask == Mask::Circle { (w.min(h), w.min(h)) } else { (w, h) };
            let shape = Shape { w: shape_w, h: shape_h, radius, border, border_rgb: effects.border_rgb };
            if effects.shadow {
                let blur = (w.min(h) * 0.05).clamp(6.0, 48.0);
                let dy = blur * 0.45;
                // La silueta de la persona proyecta su sombra en el mismo rectángulo;
                // la forma, en uno ampliado para que quepa el desenfoque.
                let (sx, sy, sw, sh) = if person.is_some() {
                    (x, y + dy, w, h)
                } else {
                    (x - blur * 1.5, y - blur * 1.5 + dy, w + blur * 3.0, h + blur * 3.0)
                };
                layers.push(Layer {
                    content: LayerContent::Color(0),
                    x: sx,
                    y: sy,
                    w: sw,
                    h: sh,
                    opacity: source.opacity,
                    region,
                    fx: LayerFx { person: person.clone(), shape: Some(shape), shadow: Some((blur, 0.5)) },
                });
            }
            let shaped = effects.mask != Mask::None || border > 0.0;
            layers.push(Layer {
                content: LayerContent::Frame(frame),
                x,
                y,
                w,
                h,
                opacity: source.opacity,
                region,
                fx: LayerFx { person, shape: shaped.then_some(shape), shadow: None },
            });
        }
        layers.append(&mut on_top);
        // Con la animación acabada, esto ya es su estado final.
        self.chat_settling &= self.chat_animating();
        self.alert.settling &= self.alert.animating(self.clock);
        layers
    }

    fn cached(
        &mut self,
        source: &Source,
        detail: ImageDetail,
        make: impl FnOnce(&mut Self) -> Option<PixelBuffer>,
    ) -> Option<std::rc::Rc<Raster>> {
        if let Some(entries) = self.cache.borrow_mut().get_mut(&source.id) {
            if let Some(hit) = entries.iter().find(|e| e.kind == source.kind && e.detail == detail) {
                return hit.raster.clone();
            }
            // Sólo el chat y las alertas tienen dos variantes simultáneas (ancho por lienzo).
            // Suelta el mensaje o el segundo de la cuenta atrás anterior antes de rasterizar el nuevo.
            entries.retain(|e| match (&e.detail, &detail) {
                (ImageDetail::Chat(old, _), ImageDetail::Chat(new, _)) => old == new && e.kind == source.kind,
                (ImageDetail::TwitchAlert(old, _), ImageDetail::TwitchAlert(new, _)) => {
                    old == new && e.kind == source.kind
                }
                _ => false,
            });
            if entries.len() == 2 {
                entries.remove(0);
            }
        }
        let raster = make(self).map(|buffer| std::rc::Rc::new(Raster { buffer }));
        self.cache.borrow_mut().entry(source.id).or_default().push(CachedImage {
            kind: source.kind.clone(),
            detail,
            raster: raster.clone(),
            hidden_since: None,
            loading: None,
        });
        raster
    }

    /// Imagen de archivo. Decodificarla tarda decenas de ms (una 4K, unos 70):
    /// se hace en otro hilo para que su primera aparición no se coma frames del
    /// directo. Mientras tanto no se dibuja (aparece unos frames después) y
    /// `waiting_for_images` pide seguir componiendo.
    fn file_image(&mut self, source: &Source, path: &str) -> Option<std::rc::Rc<Raster>> {
        let mut cache = self.cache.borrow_mut();
        let mut finished = false;
        let out = 'lookup: {
            let entries = cache.entry(source.id).or_default();
            if let Some(entry) = entries.iter_mut().find(|e| e.kind == source.kind && e.detail == ImageDetail::Static) {
                if let Some(loading) = &entry.loading {
                    match loading.try_recv() {
                        Ok(buffer) => {
                            entry.raster = buffer.map(|buffer| std::rc::Rc::new(Raster { buffer }));
                            finished = true;
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => break 'lookup None,
                        // No se pudo leer: como un archivo que no existe.
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => finished = true,
                    }
                    entry.loading = None;
                }
                break 'lookup entry.raster.clone();
            }
            // Otra imagen en esta fuente: la anterior ya no sirve.
            entries.clear();
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            let path = path.to_string();
            let spawned = std::thread::Builder::new().name("onda-image".into()).spawn(move || {
                let _ = tx.send(load_image(&path));
            });
            if let Err(e) = spawned {
                log::warn!("No se pudo cargar una imagen en segundo plano: {e}");
            }
            entries.push(CachedImage {
                kind: source.kind.clone(),
                detail: ImageDetail::Static,
                raster: None,
                hidden_since: None,
                loading: Some(rx),
            });
            None
        };
        if finished {
            cache.loaded_seq = cache.loaded_seq.wrapping_add(1);
        }
        out
    }

    /// ¿Falta por llegar alguna imagen de archivo? Hasta entonces hay que
    /// volver a componer aunque no cambie nada más.
    pub fn waiting_for_images(&self) -> bool {
        self.cache.borrow().values().flatten().any(|e| e.loading.is_some())
    }

    /// ¿Llegó alguna imagen en segundo plano que este lienzo aún no ha compuesto?
    pub fn has_fresh_images(&self) -> bool {
        self.cache.borrow().loaded_seq != self.seen_loaded_seq
    }

    /// Pone en hora las animaciones del mensaje del chat: `tick` es el instante del fotograma.
    pub fn set_clock(&mut self, tick: std::time::Instant) {
        self.clock = tick;
    }

    /// Por dónde va la entrada del mensaje del chat.
    fn chat_entrance(&self) -> ChatPose {
        self.chat_since.map_or(ChatPose::RESTED, |since| ChatPose::entering(self.clock.saturating_duration_since(since)))
    }

    /// El mensaje del chat que toca pintar y dónde: el que se está yendo o, en
    /// cuanto deja el sitio, el actual.
    fn shown_chat(&self) -> Option<(Arc<ChatHighlight>, ChatPose)> {
        if let Some((chat, since, from)) = &self.chat_leaving
            && let Some(pose) = from.leaving(self.clock.saturating_duration_since(*since))
        {
            return Some((chat.clone(), pose));
        }
        self.chat.as_ref().map(|chat| (chat.clone(), self.chat_entrance()))
    }

    /// El mensaje del chat sigue entrando o saliendo: hay que componer cada
    /// frame aunque no cambie nada más.
    pub fn animating(&self) -> bool {
        self.chat_animating() || self.alert.animating(self.clock)
    }

    fn chat_animating(&self) -> bool {
        match &self.chat {
            Some(_) => self.chat_since.is_some_and(|since| self.clock < since + CHAT_ENTRANCE),
            None => self.chat_leaving.as_ref().is_some_and(|(_, since, _)| self.clock < *since + CHAT_EXIT),
        }
    }

    /// Pone al día las fuentes «Chat» con los últimos mensajes. Devuelve si hay
    /// que volver a componer. El chat se dibuja con DirectWrite (fase 2).
    pub fn update_feeds(&mut self, _messages: &Arc<Vec<ChatMessage>>, _live: bool) -> bool {
        false
    }

    /// Sigue pendiente de componer el estado final reposado (dentro o fuera del todo).
    pub fn needs_chat_settle(&self) -> bool {
        self.chat_settling || self.alert.settling
    }
}

/// La tarjeta del chat todavía no se dibuja en Windows (plan aparte: depende del
/// login de Twitch y YouTube). Hasta entonces la fuente no se dibuja.
fn text_raster(kind: &'static str) -> Option<PixelBuffer> {
    super::not_yet_on_windows(kind, "la tarjeta del chat llega en un plan aparte");
    None
}

// ---------- Textos con DirectWrite ----------

/// Pinta `card` y la sube como frame BGRA premultiplicado.
fn rasterize_card(card: &platform::text::Card) -> Option<PixelBuffer> {
    let pixels = platform::text::rasterize(card)?;
    PixelBuffer::from_bgra(card.width, card.height, &pixels)
}

/// Lado de una tarjeta en píxeles; `None` si no es un tamaño que se pueda pintar.
fn card_side(side: f32) -> Option<u32> {
    let side = side.ceil();
    (side.is_finite() && (1.0..=16384.0).contains(&side)).then_some(side as u32)
}

/// Un texto suelto (fuente «Texto»): negrita del sistema, del tamaño de su caja.
fn text_card(text: &str, size: f32, rgb: u32) -> Option<platform::text::Card> {
    use platform::text::{Card, Family, Font, TextRun};
    let font = Font { family: Family::System, size: size.clamp(4.0, 2000.0), weight: 700, tabular: false };
    let (w, h) = platform::text::measure(text, &font)?;
    let run = TextRun { text: text.to_string(), font, rgb, x: 0.0, y: 0.0 };
    Some(Card { width: card_side(w)?, height: card_side(h)?, fills: Vec::new(), images: Vec::new(), texts: vec![run] })
}

/// Fuente de la cuenta atrás, siempre con cifras de ancho fijo.
fn countdown_font(style: &CountdownStyle) -> platform::text::Font {
    use platform::text::Family;
    let family = match style.font {
        CountdownFont::System => Family::System,
        CountdownFont::Rounded => Family::Rounded,
        CountdownFont::Serif => Family::Serif,
        CountdownFont::Mono => Family::Mono,
    };
    let weight = match style.weight {
        CountdownWeight::Regular => 400,
        CountdownWeight::Semibold => 600,
        CountdownWeight::Bold => 700,
        CountdownWeight::Black => 900,
    };
    platform::text::Font { family, size: style.size.clamp(4.0, 2000.0), weight, tabular: true }
}

/// Texto de la cuenta atrás con su caja de fondo opcional (esquinas redondeadas).
fn countdown_card(text: &str, style: &CountdownStyle) -> Option<platform::text::Card> {
    use platform::text::{Card, Fill, TextRun};
    let font = countdown_font(style);
    let (tw, th) = platform::text::measure(text, &font)?;
    let (tw, th) = (tw.ceil(), th.ceil());
    let pad = if style.background { style.bg_padding.clamp(0.0, 1000.0).round() } else { 0.0 };
    let (w, h) = (tw + pad * 2.0, th + pad * 2.0);
    let fills = if style.background {
        let radius = style.bg_radius.max(0.0).min(w.min(h) / 2.0);
        vec![Fill { x: 0.0, y: 0.0, w, h, rgb: style.bg_rgb, alpha: style.bg_opacity.clamp(0.0, 1.0), radius }]
    } else {
        Vec::new()
    };
    let run = TextRun { text: text.to_string(), font, rgb: style.rgb, x: pad, y: pad };
    Some(Card { width: card_side(w)?, height: card_side(h)?, fills, images: Vec::new(), texts: vec![run] })
}

/// Lee y decodifica una imagen de archivo (PNG o JPEG) a un frame BGRA
/// premultiplicado. En el hilo de carga, nunca en el de composición.
fn load_image(path: &str) -> Option<PixelBuffer> {
    if path.is_empty() || !std::path::Path::new(path).is_file() {
        return None;
    }
    let decoded = image::ImageReader::open(path)
        .and_then(|reader| reader.with_guessed_format())
        .map_err(image::ImageError::IoError)
        .and_then(|reader| reader.decode())
        .map_err(|e| log::warn!("No se pudo leer la imagen {path}: {e}"))
        .ok()?
        .to_rgba8();
    let (w, h) = decoded.dimensions();
    if w == 0 || h == 0 || w > 16384 || h > 16384 {
        return None;
    }
    let mut bgra = decoded.into_raw();
    let premultiply = |c: u8, a: u8| ((u16::from(c) * u16::from(a) + 127) / 255) as u8;
    for px in bgra.chunks_exact_mut(4) {
        let [r, g, b, a] = [px[0], px[1], px[2], px[3]];
        px.copy_from_slice(&[premultiply(b, a), premultiply(g, a), premultiply(r, a), a]);
    }
    PixelBuffer::from_bgra(w, h, &bgra)
}

/// Una capa lista para dibujar: sus uniformes y sus texturas (plano principal,
/// croma y máscara de la persona).
type PreparedLayer = (LayerUniforms, Option<Texture>, Option<Texture>, Option<Texture>);

impl Compositor {
    /// Renderiza las capas en `target`: la salida de programa a resolución de
    /// lienzo (NV12 rango vídeo BT.709, para el codificador) o el preview a su
    /// tamaño en pantalla (BGRA).
    pub fn render(&mut self, layers: &[Layer], target: Target) -> Option<PixelBuffer> {
        self.render_frame(layers, target, None).map(|(frame, _)| frame)
    }

    /// La previsualización opcional lee la salida que se acaba de escribir.
    /// Ambos trabajos se completan antes de publicar cualquiera de los dos.
    pub fn render_frame(
        &mut self,
        layers: &[Layer],
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        let frame = self.submit_frame(layers, target, preview_size).and_then(|p| self.complete_render(p));
        // Un fallo en la conversión opcional no debe estropear el fotograma de emisión.
        frame.or_else(|| preview_size.and_then(|_| self.render(layers, target).map(|frame| (frame, None))))
    }

    /// Envía la composición de un fotograma a la GPU sin esperar aún: permite
    /// encadenar ambos lienzos antes de esperar.
    pub fn submit_frame(
        &mut self,
        layers: &[Layer],
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<PendingRender> {
        let buffer = self.encode_layers(layers, target)?;
        self.commit_frame(buffer, target, preview_size)
    }

    /// Las escenas intermedias, el fundido y su preview comparten un envío.
    #[cfg(test)]
    pub fn render_transition(
        &mut self,
        first: &[Layer],
        second: Option<&[Layer]>,
        opacity: f32,
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        let pending = self.submit_transition(first, second, opacity, target, preview_size)?;
        self.complete_render(pending)
    }

    pub fn submit_transition(
        &mut self,
        first: &[Layer],
        second: Option<&[Layer]>,
        opacity: f32,
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<PendingRender> {
        let first_frame = self.encode_layers(first, target)?;
        let second_frame = match second {
            Some(layers) => Some(self.encode_layers(layers, target)?),
            None => None,
        };
        let first_opacity = if second_frame.is_some() { 1.0 } else { opacity };
        let mut layers = vec![self.full_layer(first_frame, first_opacity)];
        if let Some(frame) = second_frame {
            layers.push(self.full_layer(frame, opacity));
        }
        let buffer = self.encode_layers(&layers, target)?;
        self.commit_frame(buffer, target, preview_size)
    }

    /// Dibuja las capas en un buffer nuevo del destino.
    fn encode_layers(&mut self, layers: &[Layer], target: Target) -> Option<PixelBuffer> {
        let buffer = match target {
            Target::Program => {
                let (w, h) = self.canvas;
                if self.out_pool.as_ref().is_none_or(|p| (p.width, p.height) != (w, h)) {
                    self.out_pool = BufferPool::new(w, h, PixelFormat::Nv12Video, ColorMatrix::Bt709);
                }
                self.out_pool.as_ref()?.next()?
            }
            Target::Preview(pw, ph) => self.preview_buffer(pw, ph)?,
        };
        self.draw(layers, &buffer, target)?;
        Some(buffer)
    }

    /// Añade al envío el preview reducido (si se pide) y lo pone en marcha.
    fn commit_frame(&mut self, buffer: PixelBuffer, target: Target, preview_size: Option<(u32, u32)>) -> Option<PendingRender> {
        debug_assert!(preview_size.is_none() || target == Target::Program);
        let preview = preview_size.and_then(|(w, h)| {
            let preview = self.preview_buffer(w, h)?;
            let layer = self.full_layer(buffer.clone(), 1.0);
            self.draw(&[layer], &preview, Target::Preview(w, h))?;
            Some(preview)
        });
        let fence = self.gpu.composer.fence();
        Some(PendingRender { fence, buffer, preview })
    }

    pub fn complete_render(&mut self, pending: PendingRender) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        let done = pending.fence.is_none_or(Fence::wait);
        done.then_some((pending.buffer, pending.preview))
    }

    fn preview_buffer(&mut self, pw: u32, ph: u32) -> Option<PixelBuffer> {
        let (pw, ph) = (pw.max(16) & !1, ph.max(16) & !1);
        if self.preview_pool.as_ref().is_none_or(|p| (p.width, p.height) != (pw, ph)) {
            self.preview_pool = BufferPool::new(pw, ph, PixelFormat::Bgra8, ColorMatrix::Bt709);
        }
        self.preview_pool.as_ref()?.next()
    }

    /// Capa que cubre todo el lienzo con `frame` (un render anterior).
    pub fn full_layer(&self, frame: PixelBuffer, opacity: f32) -> Layer {
        Layer {
            content: LayerContent::Frame(LayerFrame::Live(frame)),
            x: 0.0,
            y: 0.0,
            w: self.canvas.0 as f32,
            h: self.canvas.1 as f32,
            opacity,
            region: FULL_REGION,
            fx: LayerFx::default(),
        }
    }

    /// Preview a partir de la salida de programa ya renderizada (una sola capa).
    pub fn render_preview_from_output(&mut self, output: &PixelBuffer, pw: u32, ph: u32) -> Option<PixelBuffer> {
        let layer = self.full_layer(output.clone(), 1.0);
        self.render(&[layer], Target::Preview(pw, ph))
    }

    fn draw(&mut self, layers: &[Layer], target_buffer: &PixelBuffer, target: Target) -> Option<()> {
        let (cw, ch) = (self.canvas.0 as f32, self.canvas.1 as f32);
        let format = target.format();
        // Píxeles de destino por píxel de lienzo (para el antialias de las formas).
        let k = target_buffer.width() as f32 / cw.max(1.0);
        // Una capa de color opaco que cubre todo el destino tapa por completo las
        // anteriores. Sus tamaños nativos ya se han resuelto para el editor.
        let background = layers.iter().enumerate().rev().find_map(|(i, layer)| {
            let LayerContent::Color(rgb) = layer.content else { return None };
            (layer.opacity >= 1.0
                && layer.fx.shadow.is_none()
                && layer.fx.shape.is_none()
                && layer.fx.person.is_none()
                && layer.x <= 0.0
                && layer.y <= 0.0
                && layer.x + layer.w >= cw
                && layer.y + layer.h >= ch)
                .then_some((i + 1, rgb))
        });
        let (first, rgb) = background.unwrap_or((0, 0));
        let mut prepared: Vec<PreparedLayer> = Vec::with_capacity(layers.len() - first);
        for layer in &layers[first..] {
            if layer.x >= cw || layer.y >= ch || layer.x + layer.w <= 0.0 || layer.y + layer.h <= 0.0 {
                continue;
            }
            let mut uniforms = LayerUniforms {
                rect: [
                    layer.x / cw * 2.0 - 1.0,
                    1.0 - layer.y / ch * 2.0,
                    (layer.x + layer.w) / cw * 2.0 - 1.0,
                    1.0 - (layer.y + layer.h) / ch * 2.0,
                ],
                color: [0.0; 4],
                decode: [0.0, 1.0, 1.0, layer.opacity.clamp(0.0, 1.0)],
                region: layer.region,
                modes: [0, 1, 0, format.flags()],
                shape: [0.0; 4],
                quad: [layer.w * k, layer.h * k, 0.0, 0.0],
                border: [0.0; 4],
                fx: [0, 0, 0, i32::from(layer.region != FULL_REGION)],
            };
            if let Some(shape) = layer.fx.shape {
                uniforms.fx[0] = layer.fx.shadow.is_none() as i32;
                uniforms.shape = [shape.w * k, shape.h * k, shape.radius * k, shape.border * k];
                uniforms.border = [
                    ((shape.border_rgb >> 16) & 0xFF) as f32 / 255.0,
                    ((shape.border_rgb >> 8) & 0xFF) as f32 / 255.0,
                    (shape.border_rgb & 0xFF) as f32 / 255.0,
                    1.0,
                ];
            }
            if let Some((blur, alpha)) = layer.fx.shadow {
                uniforms.fx[2] = 1;
                uniforms.quad[2] = blur * k;
                uniforms.quad[3] = alpha;
            }
            let person = layer.fx.person.as_ref().and_then(|mask| mask.plane(0));
            if person.is_some() {
                uniforms.fx[1] = 1;
            }
            match &layer.content {
                LayerContent::Color(rgb) => {
                    uniforms.color = [
                        ((rgb >> 16) & 0xFF) as f32 / 255.0,
                        ((rgb >> 8) & 0xFF) as f32 / 255.0,
                        (rgb & 0xFF) as f32 / 255.0,
                        1.0,
                    ];
                    prepared.push((uniforms, None, None, person));
                }
                LayerContent::Frame(frame) => {
                    let buffer = frame.buffer();
                    match buffer.format() {
                        PixelFormat::Bgra8 => {
                            let Some(texture) = buffer.plane(0) else { continue };
                            uniforms.modes[0] = 1;
                            prepared.push((uniforms, Some(texture), None, person));
                        }
                        PixelFormat::Nv12Video | PixelFormat::Nv12Full => {
                            let (Some(y), Some(c)) = (buffer.plane(0), buffer.plane(1)) else { continue };
                            set_nv12(&mut uniforms, buffer.is_bt601(), buffer.format() == PixelFormat::Nv12Video);
                            prepared.push((uniforms, Some(y), Some(c), person));
                        }
                        other => {
                            if !self.warned_format {
                                self.warned_format = true;
                                log::warn!("Formato de píxel no soportado en una fuente: {other:?}");
                            }
                        }
                    }
                }
            }
        }

        self.reduce_strong_downscales(&mut prepared);

        let draw: Vec<DrawLayer<'_>> = prepared
            .iter()
            .map(|(uniforms, t0, t1, t2)| DrawLayer { uniforms: *uniforms, textures: [t0.as_ref(), t1.as_ref(), t2.as_ref()] })
            .collect();
        self.gpu.composer.draw(target_buffer, format.background(rgb), &draw).then_some(())
    }
}

/// Texturas reducidas que se conservan para los frames siguientes.
const REDUCED_POOL_MAX: usize = 6;

/// Reducción (texels de origen por píxel de destino, en el eje mayor) con la
/// que se dibujará `texture` en la capa.
fn downscale(uniforms: &LayerUniforms, texture: &Texture) -> f32 {
    let [u0, v0, u1, v1] = uniforms.region;
    let sx = (u1 - u0).abs() * texture.width() as f32 / uniforms.quad[0].max(1.0);
    let sy = (v1 - v0).abs() * texture.height() as f32 / uniforms.quad[1].max(1.0);
    sx.max(sy)
}

/// Factor de reducción previa (potencia de 2) que deja `scale` en 2× o menos.
fn reduction_factor(scale: f32) -> u32 {
    if scale <= 2.5 {
        return 1;
    }
    let levels = (scale / 2.0).log2().ceil().clamp(1.0, 6.0) as u32;
    1 << levels
}

impl Compositor {
    /// Las texturas que se reducen más de 2,5× (una pantalla 4K en un recuadro
    /// o en el lienzo vertical) se sustituyen por una copia reducida por bloques
    /// hasta que quede 2× o menos: el Lanczos de 4 taps sólo filtra bien hasta
    /// ahí y, sin ella, las líneas finas y el texto salen con moiré y parpadean
    /// al moverse. Sale en la GPU, en el mismo envío, antes de dibujar.
    fn reduce_strong_downscales(&mut self, prepared: &mut [PreparedLayer]) {
        reduce_layers(self.gpu.composer, &mut self.reduced_pool, prepared);
    }
}

/// Ver [`Compositor::reduce_strong_downscales`]. `pool` guarda las texturas
/// reducidas entre frames.
fn reduce_layers(composer: &Composer, reduced_pool: &mut Vec<Scratch>, prepared: &mut [PreparedLayer]) {
    {
        let mut used = vec![false; reduced_pool.len()];
        for (uniforms, tex0, tex1, _) in prepared.iter_mut() {
            for slot in [tex0, tex1] {
                let Some(texture) = slot.as_ref() else { continue };
                let n = reduction_factor(downscale(uniforms, texture));
                if n == 1 {
                    continue;
                }
                let kind = texture.kind();
                let (w, h) = (texture.width().div_ceil(n), texture.height().div_ceil(n));
                let free = reduced_pool.iter().enumerate().position(|(i, r)| {
                    let r = r.texture();
                    !used[i] && r.kind() == kind && (r.width(), r.height()) == (w, h)
                });
                let ix = match free {
                    Some(ix) => ix,
                    None => {
                        let Some(created) = Scratch::new(kind, w, h) else { continue };
                        reduced_pool.push(created);
                        used.push(false);
                        reduced_pool.len() - 1
                    }
                };
                used[ix] = true;
                let reduced = &reduced_pool[ix];
                if composer.reduce(texture, reduced, n) {
                    *slot = Some(reduced.texture().clone());
                }
            }
        }
        // Se conservan las usadas ahora y, de las demás, las más recientes.
        while reduced_pool.len() > REDUCED_POOL_MAX {
            let Some(ix) = used.iter().position(|u| !u) else { break };
            reduced_pool.remove(ix);
            used.remove(ix);
        }
    }
}

/// Escala frames NV12 del lienzo al tamaño de una calidad de Twitch Enhanced,
/// con el mismo filtrado que el compositor (reducción por bloques y Lanczos).
pub struct FrameScaler {
    composer: &'static Composer,
    pool: BufferPool,
    reduced: Vec<Scratch>,
}

impl FrameScaler {
    pub fn new(width: u32, height: u32) -> Option<Self> {
        let composer = platform::compose::composer().ok()?;
        let pool = BufferPool::new(width, height, PixelFormat::Nv12Video, ColorMatrix::Bt709)?;
        Some(Self { composer, pool, reduced: Vec::new() })
    }

    /// `src` escalado a este tamaño (NV12 BT.709, rango de vídeo), ya dibujado en la GPU.
    pub fn scale(&mut self, src: &PixelBuffer) -> Option<PixelBuffer> {
        let dst = self.pool.next()?;
        let format = Format::Nv12 { matrix: ColorMatrix::Bt709, video_range: true };
        let mut uniforms = LayerUniforms {
            rect: [-1.0, 1.0, 1.0, -1.0],
            color: [0.0; 4],
            decode: [0.0, 1.0, 1.0, 1.0],
            region: FULL_REGION,
            modes: [0, 1, 0, format.flags()],
            shape: [0.0; 4],
            quad: [dst.width() as f32, dst.height() as f32, 0.0, 0.0],
            border: [0.0; 4],
            fx: [0; 4],
        };
        set_nv12(&mut uniforms, src.is_bt601(), src.format() == PixelFormat::Nv12Video);
        let mut prepared: Vec<PreparedLayer> = vec![(uniforms, Some(src.plane(0)?), Some(src.plane(1)?), None)];
        reduce_layers(self.composer, &mut self.reduced, &mut prepared);
        let draw: Vec<DrawLayer<'_>> = prepared
            .iter()
            .map(|(uniforms, t0, t1, t2)| DrawLayer { uniforms: *uniforms, textures: [t0.as_ref(), t1.as_ref(), t2.as_ref()] })
            .collect();
        if !self.composer.draw(&dst, format.background(0), &draw) {
            return None;
        }
        self.composer.fence()?.wait().then_some(dst)
    }
}

/// Tamaño de una imagen (px), leyendo sólo su cabecera.
pub fn image_size(path: &str) -> Option<(f32, f32)> {
    let (w, h) = image::image_dimensions(path).ok()?;
    (w > 0 && h > 0).then_some((w as f32, h as f32))
}


/// Tamaño de la caja de una cuenta atrás: el de su texto más ancho (duración
/// completa o texto final), en píxeles de lienzo.
pub fn countdown_size(countdown: &Countdown) -> Option<(f32, f32)> {
    countdown
        .layout_texts()
        .iter()
        .filter_map(|text| countdown_card(text, &countdown.style))
        .map(|card| (card.width as f32, card.height as f32))
        .reduce(|a, b| (a.0.max(b.0), a.1.max(b.1)))
}

// ---------- Mensaje del chat ----------

/// Reparte `text` en líneas que no superan `max` según `measure`. Las palabras
/// más largas que una línea se parten por caracteres. Busca cada corte por
/// bisección: medir texto es lo que más cuesta, y un enlace o un mensaje de spam
/// de cientos de caracteres no puede costar una medida por carácter.
fn wrap_lines(text: &str, max: f64, mut measure: impl FnMut(&str) -> f64) -> Vec<String> {
    // El mayor `n` de `1..=len` con el que cabe `text(n)`; 0 si no cabe ninguno.
    let mut longest = |len: usize, text: &dyn Fn(usize) -> String| {
        let (mut lo, mut hi, mut mid) = (0, len, len);
        while lo < hi {
            if measure(&text(mid)) <= max {
                lo = mid
            } else {
                hi = mid - 1
            }
            mid = (lo + hi).div_ceil(2);
        }
        lo
    };
    let mut lines = Vec::new();
    for paragraph in text.lines() {
        let mut words: std::collections::VecDeque<String> = paragraph.split_whitespace().map(String::from).collect();
        while !words.is_empty() {
            let line = |n: usize| words.range(..n).map(String::as_str).collect::<Vec<_>>().join(" ");
            let fit = longest(words.len(), &line);
            if fit > 0 {
                lines.push(line(fit));
                words.drain(..fit);
                continue;
            }
            // No cabe ni una palabra: lo que quepa de ella, y el resto sigue en la siguiente línea.
            let chars: Vec<char> = words.pop_front().unwrap_or_default().chars().collect();
            let fit = longest(chars.len(), &|n| chars[..n].iter().collect()).max(1);
            lines.push(chars.iter().take(fit).collect());
            if fit < chars.len() {
                words.push_front(chars[fit..].iter().collect());
            }
        }
    }
    lines
}

/// Fondo de la tarjeta del chat (y color de la inicial del autor).
const CHAT_BACKGROUND: u32 = 0x101116;

/// Inicial del autor para su círculo: la primera letra o cifra del nombre (sin
/// la @ de YouTube), en mayúscula.
fn chat_initial(name: &str) -> Option<String> {
    let name = name.trim();
    let first = name.chars().find(|c| c.is_alphanumeric()).or_else(|| name.chars().next())?;
    Some(first.to_uppercase().collect())
}

/// Ocupa en el texto el sitio de un emoji con imagen.
const EMOTE: char = '\u{FFFC}';

/// Imagen de un emoji: sus bytes y su tamaño; `None` si aún no ha llegado (hueco).
type EmoteImage = Option<(Arc<[u8]>, (u32, u32))>;

/// El texto del mensaje con `EMOTE` en lugar de cada emoji con imagen, y esas
/// imágenes en orden. Las que no se pueden leer se quedan como texto; las que aún
/// no han llegado (sin bytes), como un hueco.
fn rich_text(message: &str, emotes: &[(std::ops::Range<usize>, Arc<[u8]>)]) -> (String, Vec<EmoteImage>) {
    let (mut text, mut images, mut at) = (String::new(), Vec::new(), 0);
    let plain = |part: &str| part.replace(EMOTE, "");
    for (range, bytes) in emotes {
        let (Some(before), true) = (message.get(at..range.start), message.is_char_boundary(range.end)) else { continue };
        if range.end > message.len() || range.end < range.start {
            continue;
        }
        let image = if bytes.is_empty() {
            None
        } else {
            match platform::text::image_size(bytes) {
                Some(size) => Some((bytes.clone(), size)),
                None => continue,
            }
        };
        text.push_str(&plain(before));
        text.push(EMOTE);
        images.push(image);
        at = range.end;
    }
    text.push_str(&plain(message.get(at..).unwrap_or_default()));
    (text, images)
}

/// Un texto medido, listo para colocar en una tarjeta.
struct Block {
    text: String,
    font: platform::text::Font,
    rgb: u32,
    w: f32,
    h: f32,
}

impl Block {
    fn new(text: &str, font: platform::text::Font, rgb: u32) -> Option<Self> {
        let (w, h) = platform::text::measure(text, &font)?;
        Some(Self { text: text.to_string(), font, rgb, w: w.ceil(), h: h.ceil() })
    }

    /// Con la esquina superior izquierda de su caja en (`x`, `y`).
    fn at(self, x: f32, y: f32) -> platform::text::TextRun {
        platform::text::TextRun { text: self.text, font: self.font, rgb: self.rgb, x, y }
    }
}

fn emote_size(size: f32) -> f32 {
    (size * 1.35).round()
}

/// Línea de un mensaje: textos y emojis (`None`), cada uno con su x.
struct ChatCardLine {
    parts: Vec<(f32, Option<Block>)>,
    width: f32,
    height: f32,
    /// Lado de sus emojis.
    emote: f32,
}

/// Reparte el texto de un mensaje (ver `rich_text`) en líneas de como mucho
/// `max` píxeles, con sus textos (los crea `block`, a tamaño `size`) y emojis
/// colocados.
fn chat_lines(text: &str, size: f32, max: f32, block: impl Fn(&str) -> Option<Block>) -> Vec<ChatCardLine> {
    let (emote, space) = (emote_size(size), (size * 0.28).round());
    // Reparte una línea en textos y emojis (`None`), cada uno con su x; y su ancho.
    let place = |line: &str| {
        let (mut parts, mut x) = (Vec::new(), 0.0);
        for (i, part) in line.split(EMOTE).enumerate() {
            if i > 0 {
                parts.push((x, None));
                x += emote;
            }
            let word = part.trim();
            if part.starts_with(' ') {
                x += space;
            }
            if let Some(block) = block(word) {
                let width = block.w;
                parts.push((x, Some(block)));
                x += width;
                if part.ends_with(' ') {
                    x += space;
                }
            }
        }
        (parts, x)
    };
    wrap_lines(text, f64::from(max), |line| f64::from(place(line).1))
        .iter()
        .map(|line| {
            let (parts, width) = place(line);
            let height = parts.iter().map(|(_, part)| part.as_ref().map_or(emote, |b| b.h)).fold(0.0, f32::max);
            ChatCardLine { width: width.ceil(), height, parts, emote }
        })
        .filter(|line| line.width > 0.0)
        .collect()
}

/// Tarjeta a medio montar, en píxeles con el origen arriba a la izquierda.
struct CardDraft {
    size: (f32, f32),
    fills: Vec<platform::text::Fill>,
    images: Vec<platform::text::CardImage>,
    texts: Vec<platform::text::TextRun>,
}

impl CardDraft {
    fn new(size: (f32, f32)) -> Self {
        Self { size, fills: Vec::new(), images: Vec::new(), texts: Vec::new() }
    }

    /// Pone las líneas de un mensaje, con sus emojis en orden, desde `top` hacia abajo.
    fn add_lines(&mut self, lines: Vec<ChatCardLine>, emotes: Vec<EmoteImage>, left: f32, mut top: f32) {
        let mut emotes = emotes.into_iter();
        for line in lines {
            for (x, part) in line.parts {
                let height = part.as_ref().map_or(line.emote, |block| block.h);
                let y = top + ((line.height - height) / 2.0).round();
                match part {
                    Some(block) => self.texts.push(block.at(left + x, y)),
                    // Entera y centrada en su cuadrado, sin deformarla.
                    None => self.images.extend(emotes.next().flatten().map(|(bytes, (iw, ih))| {
                        let side = line.emote;
                        let scale = (side / iw.max(1) as f32).min(side / ih.max(1) as f32);
                        let (w, h) = (iw as f32 * scale, ih as f32 * scale);
                        let (ex, ey) = (left + x + (side - w) / 2.0, y + (side - h) / 2.0);
                        platform::text::CardImage { bytes, x: ex, y: ey, w, h, radius: 0.0 }
                    })),
                }
            }
            top += line.height;
        }
    }

    /// `None` si no es un tamaño que se pueda pintar.
    fn finish(self) -> Option<platform::text::Card> {
        Some(platform::text::Card {
            width: card_side(self.size.0)?,
            height: card_side(self.size.1)?,
            fills: self.fills,
            images: self.images,
            texts: self.texts,
        })
    }
}

/// Lo que tarda en entrar el mensaje del chat.
const CHAT_ENTRANCE: std::time::Duration = std::time::Duration::from_millis(700);
/// Lo que tarda en irse.
const CHAT_EXIT: std::time::Duration = std::time::Duration::from_millis(300);

/// Dónde está el mensaje del chat mientras entra o sale.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ChatPose {
    /// Cuánto le falta por subir: de 1 (abajo del todo) a 0 (en su sitio).
    drop: f32,
    opacity: f32,
}

impl ChatPose {
    const RESTED: Self = Self { drop: 0.0, opacity: 1.0 };

    /// Sube como un muelle sin rebote (arranca y frena poco a poco) y aparece del
    /// todo en el primer tercio, para que se vea subir.
    fn entering(elapsed: std::time::Duration) -> Self {
        const STIFFNESS: f32 = 8.0;
        let t = elapsed.as_secs_f32() / CHAT_ENTRANCE.as_secs_f32();
        if t >= 1.0 {
            return Self::RESTED;
        }
        let spring = |t: f32| (1.0 + STIFFNESS * t) * (-STIFFNESS * t).exp();
        Self { drop: (spring(t) - spring(1.0)) / (1.0 - spring(1.0)), opacity: super::core::ease(t * 3.0) }
    }

    /// Baja y se desvanece desde donde estuviera; `None` cuando ya se ha ido.
    fn leaving(self, elapsed: std::time::Duration) -> Option<Self> {
        let t = elapsed.as_secs_f32() / CHAT_EXIT.as_secs_f32();
        (t < 1.0)
            .then(|| Self { drop: self.drop + (1.0 - self.drop) * t * t, opacity: self.opacity * (1.0 - super::core::ease(t)) })
    }
}

/// Radio de la tarjeta del chat, en proporción al tamaño de letra.
const CHAT_RADIUS: f64 = 0.55;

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

    fn raster_size(layer: &Layer) -> Option<(usize, usize)> {
        match &layer.content {
            LayerContent::Frame(LayerFrame::Raster(r)) => Some((r.buffer.width(), r.buffer.height())),
            _ => None,
        }
    }

    #[test]
    fn text_source_draws_a_raster_of_its_measured_size() {
        let mut comp = Compositor::new(GpuResources::prepare().expect("GPU"));
        comp.set_canvas(1920, 1080);
        let mut scene = Scene::new("Texto");
        let kind = SourceKind::Text { text: "Onda".into(), size: 96.0, rgb: 0xFFFFFF };
        scene.sources.push(Source::new("Título", kind, (1920, 1080)));
        let layers = comp.compose(&scene, |_| None);
        assert_eq!(layers.len(), 1, "el texto no produjo capa");
        let font = platform::text::Font { family: platform::text::Family::System, size: 96.0, weight: 700, tabular: false };
        let (w, h) = platform::text::measure("Onda", &font).unwrap();
        assert_eq!(raster_size(&layers[0]), Some((w.ceil() as usize, h.ceil() as usize)));
    }

    #[test]
    fn countdown_digits_have_fixed_width() {
        let mut ones = Countdown::default();
        ones.duration_secs = 11 * 60 + 11;
        let mut eights = Countdown::default();
        eights.duration_secs = 58 * 60 + 58;
        let (a, b) = (countdown_size(&ones).unwrap(), countdown_size(&eights).unwrap());
        assert!((a.0 - b.0).abs() <= 1.0 && a.1 == b.1, "{a:?} {b:?}");
    }

    #[test]
    fn countdown_fonts_are_distinct() {
        let mut system = Countdown::default();
        system.style.background = false;
        let mut serif = system.clone();
        serif.style.font = CountdownFont::Serif;
        let mut mono = system.clone();
        mono.style.font = CountdownFont::Mono;
        let sizes = [countdown_size(&system).unwrap(), countdown_size(&serif).unwrap(), countdown_size(&mono).unwrap()];
        assert!(sizes[0] != sizes[1] && sizes[0] != sizes[2] && sizes[1] != sizes[2], "{sizes:?}");
    }

    #[test]
    fn huge_text_does_not_panic() {
        let mut comp = Compositor::new(GpuResources::prepare().expect("GPU"));
        comp.set_canvas(1920, 1080);
        let mut scene = Scene::new("Texto");
        let kind = SourceKind::Text { text: "W".repeat(5000), size: 2000.0, rgb: 0xFFFFFF };
        scene.sources.push(Source::new("Enorme", kind, (1920, 1080)));
        assert!(comp.compose(&scene, |_| None).is_empty());
    }
}

#[cfg(test)]
mod chat_tests {
    use super::*;

    /// A 30 fps ningún fotograma da un salto, ni al arrancar ni al frenar.
    #[test]
    fn chat_moves_in_small_steps() {
        let frame = std::time::Duration::from_secs(1) / 30;
        let poses: Vec<_> = (0..=22).map(|i| ChatPose::entering(frame * i)).collect();
        assert_eq!((poses[0], poses[22]), (ChatPose { drop: 1.0, opacity: 0.0 }, ChatPose::RESTED));
        let steps: Vec<_> = poses.windows(2).map(|p| p[0].drop - p[1].drop).collect();
        assert!(steps.iter().all(|step| (0.0..0.15).contains(step)), "{steps:?}");
        assert!(steps.windows(2).all(|s| (s[0] - s[1]).abs() < 0.07), "{steps:?}");
    }

    #[test]
    fn wraps_words_and_long_words() {
        let measure = |t: &str| t.chars().count() as f64 * 10.0;
        assert_eq!(wrap_lines("hola que tal estas", 90.0, measure), ["hola que", "tal estas"]);
        assert_eq!(wrap_lines("abcdefghijkl", 50.0, measure), ["abcde", "fghij", "kl"]);
        assert_eq!(wrap_lines("uno\ndos", 500.0, measure), ["uno", "dos"]);
        assert!(wrap_lines("   ", 50.0, measure).is_empty());
    }

    /// Sin la tarjeta (fase 2) el mensaje no se pinta, pero su animación sigue
    /// el mismo reloj: entra, reposa y sale.
    #[test]
    fn chat_animation_follows_the_clock_without_a_card() {
        let mut comp = Compositor::new(GpuResources::prepare().expect("GPU"));
        comp.set_canvas(1920, 1080);
        let mut scene = Scene::new("Chat");
        scene.sources.push(Source::new("Chat", SourceKind::Chat(Default::default()), (1920, 1080)));
        let keep = HashMap::from([(scene.sources[0].id, true)]);
        let chat = ChatHighlight { name: "midu".into(), color: 0xFFD600, text: "Hola".into(), ..Default::default() };
        comp.retain_sources(&keep, Some(Arc::new(chat)));
        assert!(comp.animating() && comp.needs_chat_settle());
        assert!(comp.compose(&scene, |_| None).is_empty(), "sin DirectWrite no hay tarjeta");
        comp.clock = comp.chat_since.unwrap() + CHAT_ENTRANCE;
        assert!(!comp.animating());
        comp.compose(&scene, |_| None);
        assert!(!comp.needs_chat_settle());
        comp.retain_sources(&keep, None);
        assert!(comp.animating());
        comp.clock += CHAT_EXIT;
        assert!(!comp.animating());
    }
}

#[cfg(test)]
mod preview_tests {
    use super::*;

    /// Bytes de un frame (NV12: Y y luego CbCr; BGRA: los píxeles) y bytes por fila.
    fn pixels(frame: &PixelBuffer) -> (Vec<u8>, usize) {
        match frame.read_nv12() {
            Some((mut y, uv)) => {
                y.extend(uv);
                (y, frame.width())
            }
            None => (frame.read_bgra().expect("BGRA").bgra.to_vec(), frame.width() * 4),
        }
    }

    fn comp(w: u32, h: u32) -> Compositor {
        let mut comp = Compositor::new(GpuResources::prepare().expect("GPU"));
        comp.set_canvas(w, h);
        comp
    }

    /// Líneas de 1 px reducidas 2×, 3×, 4× y 6× (una pantalla 4K en un recuadro
    /// o en el lienzo vertical): deben dar un gris uniforme, sin bandas de moiré.
    #[test]
    fn strong_downscales_do_not_alias_fine_lines() {
        let (sw, sh) = (3840usize, 64usize);
        let stripes: Vec<u8> = (0..sw * sh).flat_map(|i| if i % 2 == 0 { [255; 4] } else { [0, 0, 0, 255] }).collect();
        let lines = PixelBuffer::from_bgra(sw as u32, sh as u32, &stripes).unwrap();
        for factor in [2usize, 3, 4, 6] {
            let (w, h) = (sw / factor, 16);
            let mut comp = comp(w as u32, h as u32);
            let mut scene = Scene::new("Líneas");
            let display = SourceKind::Display { display_id: 1, show_cursor: false, uuid: None };
            let mut source = Source::new("Pantalla", display, (w as u32, h as u32));
            source.set_rect((0.0, 0.0, w as f32, sh as f32 / factor as f32));
            scene.sources.push(source);
            let layers = comp.compose(&scene, |_| Some(SourceFrame { frame: lines.clone(), person: None }));
            let out = comp.render(&layers, Target::Program).unwrap();
            let (luma, _) = out.read_nv12().unwrap();
            // La fila central del lienzo (en Midulive, `sh / factor / 2` caía en el
            // plano de croma con 2× y no medía la luma).
            let row = &luma[(h / 2) * w..][..w];
            // Lejos de los bordes (el recorte repite el texel del borde).
            let inner = &row[8..w - 8];
            let (lo, hi) = (*inner.iter().min().unwrap(), *inner.iter().max().unwrap());
            assert!(hi - lo <= 6, "{factor}×: luma entre {lo} y {hi}");
        }
    }

    #[test]
    fn opaque_clear_matches_the_drawn_background() {
        let mut comp = comp(32, 32);
        let mut scene = Scene::new("Fondo");
        scene.sources.push(Source::new("Color", SourceKind::Color { rgb: 0 }, (32, 32)));
        for rgb in [0, 0xffffff, 0x808080, 0xff0000, 0x00ff00, 0x0000ff, 0x1e3a8a, 0x166534] {
            scene.sources[0].kind = SourceKind::Color { rgb };
            let mut layers = comp.compose(&scene, |_| None);
            for target in [Target::Program, Target::Preview(32, 32)] {
                layers[0].w = 32.0;
                let (clear, row) = pixels(&comp.render(&layers, target).unwrap());
                layers[0].w = 30.0;
                let (draw, _) = pixels(&comp.render(&layers, target).unwrap());
                // Las 28 primeras columnas (las 2 últimas quedan sin pintar al dibujar).
                let compared = row / 32 * 28;
                for (a, b) in clear.chunks_exact(row).zip(draw.chunks_exact(row)) {
                    assert_eq!(&a[..compared], &b[..compared], "{rgb:06x} {target:?}");
                }
            }
        }
    }

    #[test]
    fn batched_transitions_match_separate_submissions() {
        let mut comp = comp(96, 64);
        let mut scene = Scene::new("Fundido");
        scene.sources.push(Source::new("Base", SourceKind::Color { rgb: 0x406020 }, (96, 64)));
        let first = comp.compose(&scene, |_| None);
        scene.sources[0].kind = SourceKind::Color { rgb: 0x3070ff };
        scene.sources[0].set_rect((11.0, 9.0, 51.0, 40.0));
        let second = comp.compose(&scene, |_| None);
        for target in [Target::Program, Target::Preview(64, 40)] {
            let preview = (target == Target::Program).then_some((30, 22));
            for second in [None, Some(second.as_slice())] {
                let opacity = 0.37;
                let buffer = comp.render(&first, target).unwrap();
                let mut layers = vec![comp.full_layer(buffer, if second.is_some() { 1.0 } else { opacity })];
                if let Some(second) = second {
                    let buffer = comp.render(second, target).unwrap();
                    layers.push(comp.full_layer(buffer, opacity));
                }
                let (expected, scaled) = comp.render_frame(&layers, target, preview).unwrap();
                let (actual, actual_scaled) = comp.render_transition(&first, second, opacity, target, preview).unwrap();
                assert!(pixels(&actual) == pixels(&expected), "target {target:?}, crossfade {}", second.is_some());
                assert_eq!(actual_scaled.as_ref().map(pixels), scaled.as_ref().map(pixels));
            }
        }
    }

    #[test]
    fn program_and_scaled_preview_match_separate_passes() {
        let size = (192, 108);
        let mut comp = comp(size.0, size.1);
        let mut scene = Scene::new("Preview");
        for (i, rgb) in [0xff0000, 0x00ff00, 0x0000ff, 0x7f91a3, 0xffffff].into_iter().enumerate() {
            let mut source = Source::new("Banda", SourceKind::Color { rgb }, size);
            source.set_rect((i as f32 * 35.0, i as f32 * 3.0, 44.0, 89.0));
            scene.sources.push(source);
        }
        let layers = comp.compose(&scene, |_| None);
        let reference = comp.render(&layers, Target::Program).unwrap();
        for size in [(192, 108), (98, 62), (227, 151), (1, 1)] {
            let (program, preview) = comp.render_frame(&layers, Target::Program, Some(size)).unwrap();
            assert_eq!(pixels(&program), pixels(&reference));
            let preview = preview.expect("preview en el mismo envío");
            assert_eq!(preview.format(), PixelFormat::Bgra8, "la interfaz pinta BGRA");
            let expected = comp.render_preview_from_output(&reference, size.0, size.1).unwrap();
            assert_eq!((preview.width(), preview.height()), (expected.width(), expected.height()));
            assert_eq!(pixels(&preview), pixels(&expected), "preview {size:?}");
        }
    }

    /// Un rojo sólido sale en el programa con los valores BT.709 de rango vídeo
    /// y en el preview como rojo.
    #[test]
    fn color_source_reaches_program_and_preview() {
        let mut comp = comp(64, 36);
        let mut scene = Scene::new("Rojo");
        scene.sources.push(Source::new("Rojo", SourceKind::Color { rgb: 0xff0000 }, (64, 36)));
        let layers = comp.compose(&scene, |_| None);
        let (program, preview) = comp.render_frame(&layers, Target::Program, Some((32, 18))).unwrap();
        let (y, uv) = program.read_nv12().unwrap();
        assert!(y[18 * 64 + 32].abs_diff(63) <= 1 && uv[9 * 64 + 32].abs_diff(102) <= 1 && uv[9 * 64 + 33].abs_diff(240) <= 1);
        let image = preview.unwrap().read_bgra().unwrap();
        let at = (9 * image.width as usize + 16) * 4;
        let [b, g, r, _] = image.bgra[at..at + 4] else { unreachable!() };
        assert!(r >= 250 && g <= 4 && b <= 4, "rojo en el preview: {r} {g} {b}");
    }
}

#[cfg(test)]
mod image_cache_tests {
    use super::*;

    fn write_png(path: &std::path::Path, w: u32, h: u32, rgba: [u8; 4]) {
        image::RgbaImage::from_pixel(w, h, image::Rgba(rgba)).save(path).unwrap();
    }

    /// Compone hasta que llegan las imágenes de archivo (o pasan 5 s).
    fn loaded(comp: &mut Compositor, scene: &Scene) -> Vec<Layer> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut layers = comp.compose(scene, |_| None);
        while comp.waiting_for_images() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(2));
            layers = comp.compose(scene, |_| None);
        }
        layers
    }

    fn frame_of(comp: &mut Compositor, scene: &Scene) -> PixelBuffer {
        let frame = loaded(comp, scene).into_iter().find_map(|l| match l.content {
            LayerContent::Frame(frame) => Some(frame),
            _ => None,
        });
        frame.expect("sin imagen").buffer().clone()
    }

    fn image_source(path: &std::path::Path) -> Source {
        Source::new("Logo", SourceKind::Image { path: path.to_string_lossy().into() }, (1920, 1080))
    }

    #[test]
    fn file_images_load_off_the_compositor_thread() {
        let mut comp = Compositor::new(GpuResources::prepare().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("logo.png");
        write_png(&png, 64, 32, [255, 0, 0, 128]);
        let mut scene = Scene::new("Prueba");
        scene.sources.push(image_source(&png));
        assert!(comp.compose(&scene, |_| None).is_empty(), "no espera a la imagen");
        assert!(comp.waiting_for_images(), "pide seguir componiendo hasta que llegue");
        let layers = loaded(&mut comp, &scene);
        assert_eq!(layers.len(), 1);
        assert!(!comp.waiting_for_images());
        // Llega premultiplicada, en BGRA.
        let LayerContent::Frame(frame) = &layers[0].content else { panic!("sin imagen") };
        let image = frame.buffer().read_bgra().unwrap();
        assert_eq!((image.width, image.height), (64, 32));
        assert_eq!(&image.bgra[..4], &[0, 0, 128, 128]);
        // Un archivo que no existe no deja la composición esperando.
        scene.sources[0].kind = SourceKind::Image { path: dir.path().join("no.png").to_string_lossy().into() };
        assert!(loaded(&mut comp, &scene).is_empty());
        assert!(!comp.waiting_for_images());
    }

    /// Los dos lienzos comparten las imágenes; al cambiar la fuente se rehace y
    /// la versión anterior se suelta.
    #[test]
    fn canvases_share_file_images() {
        let gpu = GpuResources::prepare().expect("GPU");
        let (mut main, mut vertical) = (Compositor::new(gpu.clone()), Compositor::new(gpu));
        vertical.share_images(&main);
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.png"), dir.path().join("b.png"));
        write_png(&a, 8, 8, [255; 4]);
        write_png(&b, 8, 8, [0, 0, 0, 255]);
        let mut scene = Scene::new("Prueba");
        scene.sources.push(image_source(&a));
        let first = frame_of(&mut main, &scene);
        assert_eq!(frame_of(&mut vertical, &scene), first, "el vertical reutiliza la imagen");
        scene.sources[0].kind = SourceKind::Image { path: b.to_string_lossy().into() };
        let second = frame_of(&mut vertical, &scene);
        assert_ne!(second, first);
        assert_eq!(frame_of(&mut main, &scene), second);
        let id = scene.sources[0].id;
        assert_eq!(main.cache.borrow()[&id].len(), 1, "no se queda la imagen anterior");
    }

    #[test]
    fn images_of_another_scene_stay_loaded_within_a_budget() {
        let mut comp = Compositor::new(GpuResources::prepare().expect("GPU"));
        let dir = tempfile::tempdir().unwrap();
        let mut scene = Scene::new("Prueba");
        for name in ["uno.png", "dos.png"] {
            let path = dir.path().join(name);
            write_png(&path, 16, 16, [255; 4]);
            scene.sources.push(image_source(&path));
        }
        loaded(&mut comp, &scene);
        let (first, second) = (scene.sources[0].id, scene.sources[1].id);
        let raster = |comp: &Compositor, id| comp.cache.borrow()[&id][0].raster.clone().unwrap();
        let before = raster(&comp, first);
        // Se cambia a una escena sin ellas: siguen cargadas…
        comp.retain_sources(&HashMap::from([(first, false)]), None);
        std::thread::sleep(std::time::Duration::from_millis(2));
        comp.retain_sources(&HashMap::new(), None);
        assert_eq!(comp.cache.borrow().len(), 2);
        // …y al volver se usa la misma imagen, sin leerla otra vez.
        comp.retain_sources(&HashMap::from([(first, true), (second, true)]), None);
        loaded(&mut comp, &scene);
        assert!(std::rc::Rc::ptr_eq(&before, &raster(&comp, first)));
        assert!(comp.cache.borrow()[&first][0].hidden_since.is_none());
        // Sin sitio para las dos ocultas, se suelta la que lleva más tiempo oculta.
        comp.retain_sources(&HashMap::from([(second, true)]), None);
        std::thread::sleep(std::time::Duration::from_millis(2));
        comp.retain_sources(&HashMap::new(), None);
        let one = {
            let r = raster(&comp, second);
            r.buffer.width() as u64 * r.buffer.height() as u64 * 4
        };
        evict_hidden(&mut comp.cache.borrow_mut(), one);
        let cache = comp.cache.borrow();
        assert!(!cache.contains_key(&first) && cache.contains_key(&second));
    }
}
