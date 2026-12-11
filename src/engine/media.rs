//! Fuente de vídeo: decodifica un archivo con Media Foundation (en la GPU,
//! `platform::media`) en su propio hilo y publica cada fotograma a su hora. El
//! audio entra en el mezclador como una entrada más, al mismo reloj que la imagen.
//! Es el bucle del `media.rs` original (macOS) sobre el lector de Windows.

use super::audio::{AudioInput, BLOCK_FRAMES, SAMPLE_RATE};
use super::capture::FrameSlot;
use platform::media::{Reader, VideoFile};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Margen de decodificación. Ambas pistas conservan su hora de presentación.
const VIDEO_LEAD: Duration = Duration::from_millis(45);
const AUDIO_LEAD: Duration = Duration::from_millis(110);
/// Margen de audio entregado por debajo del cual se vuelve a rellenar.
const AUDIO_REFILL: Duration = Duration::from_millis(80);
/// Espera máxima entre vueltas del bucle (para atender a la cancelación).
const MAX_WAIT: Duration = Duration::from_millis(20);
/// Más que esto (unos 115 días) sólo lo declara un archivo dañado.
const MAX_DURATION_SECS: f64 = 1.0e7;
const CHANNELS: usize = 2;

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
        let cancelled = Arc::new(AtomicBool::new(false));
        let (path, stop, ctl) = (path.to_string(), cancelled.clone(), control.clone());
        let spawned = std::thread::Builder::new().name("onda-video".into()).spawn(move || {
            platform::process::set_thread_qos(platform::process::ThreadQos::UserInitiated);
            play(&path, &slot, &ctl, &stop, &active, fps)
        });
        if let Err(e) = spawned {
            log::warn!("No se pudo arrancar el hilo de vídeo: {e}");
        }
        Self { cancelled, control }
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.control.audio.clear();
    }
}

/// Cómo acabó (un tramo de) una pasada.
enum PassEnd {
    /// Llegó al final del archivo. `produced`: salió imagen o audio.
    Finished { produced: bool },
    /// Cambió si se usan los frames: la pasada sigue en `at` (posición en el
    /// archivo) con o sin imagen. `audio_at`: hasta dónde ya se entregó el audio.
    Switch { at: Duration, audio_at: Duration },
}

/// Espera `wait` atendiendo a la cancelación; `false` si se canceló.
fn sleep_unless_cancelled(wait: Duration, cancelled: &AtomicBool) -> bool {
    let until = Instant::now() + wait;
    while Instant::now() < until {
        if cancelled.load(Ordering::Relaxed) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50).min(wait));
    }
    !cancelled.load(Ordering::Relaxed)
}

/// Abre el archivo; si no se puede (aún no existe, disco externo dormido), lo
/// reintenta cada vez más espaciado (hasta 30 s) en vez de dejar la fuente vacía
/// para siempre. `None` sólo si se cancela.
fn open_file(path: &str, cancelled: &AtomicBool) -> Option<VideoFile> {
    let mut failures = 0u32;
    loop {
        match VideoFile::open(Path::new(path)) {
            Ok(file) => {
                if failures > 0 {
                    log::info!("Vídeo {path}: ya se puede abrir");
                }
                return Some(file);
            }
            Err(e) => {
                if failures == 0 {
                    log::warn!("No se pudo abrir el vídeo {path}: {e:#}; se seguirá reintentando");
                }
                failures += 1;
                let wait = Duration::from_secs((1u64 << failures.min(5)).min(30));
                if !sleep_unless_cancelled(wait, cancelled) {
                    return None;
                }
            }
        }
    }
}

/// Lo que se sabe del archivo; se vuelve a leer si cambia o deja de leerse.
struct Media {
    file: VideoFile,
    duration: Duration,
    has_audio: bool,
    modified: Option<std::time::SystemTime>,
}

fn modified_at(path: &str) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn load(path: &str, cancelled: &AtomicBool) -> Option<Media> {
    let modified = modified_at(path);
    let file = open_file(path, cancelled)?;
    let duration = file.duration().as_secs_f64();
    // Una duración absurda (archivo dañado) desbordaría `origin + duration`: se
    // trata como desconocida.
    let known = duration.is_finite() && duration > 0.0 && duration < MAX_DURATION_SECS;
    let duration = Duration::from_secs_f64(if known { duration } else { 0.0 });
    Some(Media { has_audio: file.has_audio(), file, duration, modified })
}

fn play(path: &str, slot: &FrameSlot, control: &VideoControl, cancelled: &AtomicBool, active: &AtomicBool, fps: u32) {
    if path.is_empty() {
        return;
    }
    let Some(mut media) = load(path, cancelled) else { return };
    // Con duración desconocida no se puede retomar a mitad: siempre con imagen,
    // y la pasada no se corta aunque nadie use los frames.
    let always = AtomicBool::new(true);
    let mut origin = super::sys::video_ticks(Instant::now(), fps).2;
    let mut failures = 0u32;
    // Dónde sigue la pasada en curso tras un cambio (posición y audio entregado).
    let mut resume: Option<(Duration, Duration)> = None;
    while !cancelled.load(Ordering::Relaxed) {
        if let Some(ahead) = origin.checked_duration_since(Instant::now())
            && ahead > VIDEO_LEAD
        {
            std::thread::sleep((ahead - VIDEO_LEAD).min(MAX_WAIT));
            continue;
        }
        let duration = media.duration;
        let active = if duration.is_zero() { &always } else { active };
        let with_video = active.load(Ordering::Relaxed);
        let (start, audio_from) = resume.take().unwrap_or_default();
        let end = if !start.is_zero() && start >= duration {
            PassEnd::Finished { produced: true }
        } else if !with_video && !media.has_audio {
            wait_inactive(origin, duration, active, cancelled)
        } else {
            match media.file.reader(start, with_video) {
                Ok(mut pass) => run_pass(&mut pass, origin, audio_from, slot, control, cancelled, active, with_video),
                Err(e) => {
                    log::warn!("Vídeo {path}: {e:#}");
                    PassEnd::Finished { produced: false }
                }
            }
        };
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        match end {
            PassEnd::Switch { at, audio_at } => {
                let now = if active.load(Ordering::Relaxed) { "se retoma" } else { "deja de decodificarse" };
                log::info!("Vídeo: la imagen {now} en {:.2} s", at.as_secs_f64());
                resume = Some((at, audio_at));
                continue;
            }
            // Retomada a mitad, puede no quedar nada que leer: no es un fallo.
            PassEnd::Finished { produced: false } if start.is_zero() => {
                // El archivo dejó de poderse leer (borrado, disco dormido): se
                // reintenta cada vez más espaciado (1 s, 2 s… hasta 30 s), sin
                // esperar a que pase lo que duraba, y con sus datos leídos de nuevo.
                failures += 1;
                if failures == 1 {
                    log::warn!("No se pudo reproducir el vídeo {path}; se seguirá reintentando");
                }
                let wait = Duration::from_secs((1u64 << (failures - 1).min(5)).min(30));
                if !sleep_unless_cancelled(wait, cancelled) {
                    return;
                }
                let Some(reloaded) = load(path, cancelled) else { return };
                media = reloaded;
                origin = super::sys::video_ticks(Instant::now(), fps).2;
                continue;
            }
            PassEnd::Finished { produced: true } if failures > 0 => {
                log::info!("Vídeo {path}: reproducción recuperada");
                failures = 0;
            }
            PassEnd::Finished { .. } => failures = 0,
        }
        // Sin bucle: se queda el último fotograma hasta que se active o se quite la fuente.
        let paused = !control.looping.load(Ordering::Relaxed);
        while !control.looping.load(Ordering::Relaxed) {
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // Si el archivo cambió (otro con el mismo nombre), vale lo nuevo: su
        // duración y sus pistas.
        let mut reloaded = false;
        if modified_at(path) != media.modified {
            log::info!("Vídeo {path}: el archivo cambió, se vuelve a leer");
            let Some(fresh) = load(path, cancelled) else { return };
            media = fresh;
            reloaded = true;
        }
        // La vuelta empieza justo donde acaba la anterior; si ya vamos tarde, desde ahora.
        let next = origin + duration;
        let now = Instant::now();
        origin = if reloaded
            || paused
            || duration.is_zero()
            || now.saturating_duration_since(next) > Duration::from_millis(250)
        {
            super::sys::video_ticks(now, fps).2
        } else {
            next
        };
    }
}

/// Sin imagen que decodificar ni audio: sólo corre el reloj hasta el final de
/// la pasada o hasta que vuelvan a usarse los frames.
fn wait_inactive(origin: Instant, duration: Duration, active: &AtomicBool, cancelled: &AtomicBool) -> PassEnd {
    while !cancelled.load(Ordering::Relaxed) {
        let elapsed = origin.elapsed();
        if active.load(Ordering::Relaxed) {
            return PassEnd::Switch { at: elapsed, audio_at: elapsed };
        }
        if elapsed >= duration {
            break;
        }
        std::thread::sleep(MAX_WAIT);
    }
    PassEnd::Finished { produced: true }
}

/// Un tiempo del archivo, acotado (0 si está dañado).
fn valid(time: Duration) -> Duration {
    if time.as_secs_f64() < MAX_DURATION_SECS { time } else { Duration::ZERO }
}

/// Reproduce (lo que queda de) una pasada con el reloj empezando en `origin`.
/// El audio anterior a `audio_from` ya se entregó y se salta. Si cambia si se
/// usan los frames (`active` distinto de `with_video`), se para para seguir en
/// otro lector (ver `PassEnd::Switch`).
#[allow(clippy::too_many_arguments)]
fn run_pass(
    pass: &mut Reader,
    origin: Instant,
    audio_from: Duration,
    slot: &FrameSlot,
    control: &VideoControl,
    cancelled: &AtomicBool,
    active: &AtomicBool,
    with_video: bool,
) -> PassEnd {
    let mut next_frame = if with_video { pass.next_video() } else { None };
    let mut audio: Vec<f32> = Vec::new();
    let mut audio_pos = 0usize; // muestras (no fotogramas) ya entregadas de `audio`
    let mut audio_at = audio_from; // instante del primer fotograma pendiente de `audio`
    let mut audio_done = false;
    let mut produced = false;
    let frame_secs = 1.0 / SAMPLE_RATE as f64;
    while !cancelled.load(Ordering::Relaxed) {
        if active.load(Ordering::Relaxed) != with_video {
            let at = origin.elapsed();
            return PassEnd::Switch { at, audio_at: audio_at.max(at) };
        }
        let elapsed = origin.elapsed();
        // Audio: se entrega lo que cae antes de `elapsed + AUDIO_LEAD`.
        let horizon = elapsed + AUDIO_LEAD;
        while !audio_done {
            if audio_pos >= audio.len() {
                match pass.next_audio() {
                    Some((block, at)) => {
                        audio_at = valid(at);
                        let keep_from =
                            elapsed.saturating_sub(Duration::from_secs_f64(BLOCK_FRAMES as f64 * frame_secs)).max(audio_from);
                        let length = ((block.len() / CHANNELS) as f64 * frame_secs).min(MAX_DURATION_SECS);
                        if audio_at.saturating_add(Duration::from_secs_f64(length)) <= keep_from {
                            continue;
                        }
                        audio = block;
                        audio_pos = 0;
                        if audio_at < keep_from {
                            let frames = ((keep_from - audio_at).as_secs_f64() / frame_secs) as usize;
                            audio_pos = (frames * CHANNELS).min(audio.len()) & !1;
                            audio_at += Duration::from_secs_f64((audio_pos / CHANNELS) as f64 * frame_secs);
                        }
                        continue;
                    }
                    None => {
                        audio_done = true;
                        break;
                    }
                }
            }
            if audio_at >= horizon {
                break;
            }
            let frames_due = ((horizon - audio_at).as_secs_f64() / frame_secs).ceil() as usize;
            let take = (frames_due * CHANNELS).min(audio.len() - audio_pos) & !1;
            if take == 0 {
                break;
            }
            control.audio.push_interleaved(&audio[audio_pos..audio_pos + take], CHANNELS, origin.checked_add(audio_at));
            audio_pos += take;
            audio_at = audio_at.saturating_add(Duration::from_secs_f64((take / CHANNELS) as f64 * frame_secs));
            produced = true;
        }
        // Si el lector se atasca, sirve primero el PCM y salta imágenes ya
        // sustituidas. Acota el trabajo de vídeo entre dos entregas de audio.
        let video_budget = Instant::now() + Duration::from_millis(5);
        while let Some((image, time)) = next_frame.take() {
            let time = valid(time);
            if time > origin.elapsed() + VIDEO_LEAD {
                next_frame = Some((image, time));
                break;
            }
            next_frame = pass.next_video();
            if next_frame.as_ref().is_none_or(|(_, next)| valid(*next) > origin.elapsed())
                && let Some(when) = origin.checked_add(time)
            {
                slot.schedule(when, image);
                produced = true;
            }
            if Instant::now() >= video_budget {
                break;
            }
        }
        if next_frame.is_none() && audio_done {
            break;
        }
        // Duerme hasta lo siguiente que toque (fotograma o bloque de audio).
        let mut wake = MAX_WAIT;
        if let Some((_, time)) = &next_frame {
            wake = wake.min(valid(*time).saturating_sub(origin.elapsed() + VIDEO_LEAD));
        }
        if !audio_done {
            // Se rellena cuando el audio entregado baja de `AUDIO_REFILL` por
            // delante (se entrega hasta `AUDIO_LEAD`): unos 30 ms de sueño en
            // vez de despertar cada 10 ms con el mismo margen de seguridad.
            wake = wake.min(audio_at.saturating_sub(origin.elapsed() + AUDIO_REFILL));
        }
        std::thread::sleep(wake.max(Duration::from_millis(1)));
    }
    PassEnd::Finished { produced }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn pattern() -> String {
        concat!(env!("CARGO_MANIFEST_DIR"), "/crates/platform/tests/data/patron-2s.mp4").to_string()
    }

    /// Hace de compositor durante `secs`: presenta lo programado y cuenta las
    /// generaciones nuevas.
    fn watch(slot: &FrameSlot, secs: f32) -> u64 {
        let start = slot.generation();
        let until = Instant::now() + Duration::from_secs_f32(secs);
        while Instant::now() < until {
            slot.present_through(Instant::now());
            std::thread::sleep(Duration::from_millis(10));
        }
        slot.generation() - start
    }

    fn player(path: &str, active: bool) -> (VideoPlayer, Arc<FrameSlot>, Arc<VideoControl>, Arc<AtomicBool>) {
        let (slot, control) = (Arc::new(FrameSlot::default()), Arc::new(VideoControl::default()));
        let active = Arc::new(AtomicBool::new(active));
        let player = VideoPlayer::start(path, slot.clone(), control.clone(), active.clone(), 30);
        (player, slot, control, active)
    }

    #[test]
    fn player_publishes_frames_and_audio() {
        let (_player, slot, control, _) = player(&pattern(), true);
        let frames = watch(&slot, 1.0);
        assert!(frames >= 20, "{frames} frames en 1 s");
        // El pico lo mide el mezclador al sacar el audio; aquí basta con que llegue.
        assert!(control.audio.is_live(), "no llegó audio al mezclador");
    }

    #[test]
    fn player_loops() {
        let (_player, slot, _, _) = player(&pattern(), true);
        watch(&slot, 2.5);
        assert!(watch(&slot, 0.5) >= 8, "no repite al acabar");
    }

    #[test]
    fn player_stops_decoding_while_nobody_watches() {
        let (_player, slot, _, active) = player(&pattern(), false);
        assert_eq!(watch(&slot, 0.5), 0, "decodifica sin que nadie mire");
        active.store(true, Ordering::Relaxed);
        assert!(watch(&slot, 0.6) >= 5, "no retoma al volver a mirar");
    }

    fn data(name: &str) -> String {
        concat!(env!("CARGO_MANIFEST_DIR"), "/crates/platform/tests/data/").to_string() + name
    }

    #[test]
    fn player_follows_a_replaced_file() {
        // Sin bucle, tras la primera pasada no hay ningún lector abierto: se
        // puede cambiar el archivo y, al reanudar, debe valer lo nuevo (aquí,
        // que ahora tiene audio).
        let dir = std::env::temp_dir().join(format!("onda-video-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cambia.mp4");
        std::fs::copy(data("patron-impar.mp4"), &path).unwrap();
        let (slot, control) = (Arc::new(FrameSlot::default()), Arc::new(VideoControl::default()));
        control.looping.store(false, Ordering::Relaxed);
        let player =
            VideoPlayer::start(path.to_str().unwrap(), slot.clone(), control.clone(), Arc::new(AtomicBool::new(true)), 30);
        watch(&slot, 1.5);
        assert!(!control.audio.is_live(), "el primero no tiene audio");
        std::fs::copy(pattern(), &path).unwrap();
        control.looping.store(true, Ordering::Relaxed);
        watch(&slot, 0.8);
        assert!(control.audio.is_live(), "sigue con los datos del archivo anterior");
        drop(player);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn player_waits_for_a_missing_file() {
        let (player, slot, _, _) = player("C:/no/existe/video.mp4", true);
        assert_eq!(watch(&slot, 0.3), 0);
        let dropped = Instant::now();
        drop(player);
        assert!(dropped.elapsed() < Duration::from_secs(1));
    }
}
