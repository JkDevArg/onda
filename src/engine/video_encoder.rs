// SPDX-License-Identifier: GPL-3.0-only
//! Codificador de vídeo H.264 sobre Media Foundation (`platform::mf`): el chip
//! de la GPU lee los frames NV12 que deja el compositor sin pasar por la CPU.
//! Encima, lo de siempre: el reloj de keyframes compartido por las calidades,
//! la detección de sesiones colgadas y su reconstrucción en otro hilo.

use super::avc;
use super::compositor::FrameScaler;
use super::flv::{self, MediaPacket};
use super::sys::PixelBuffer;
use crate::config::{EncoderKind, H264Profile, RateControl};
use anyhow::Result;
use parking_lot::Mutex;
use platform::mf::{EncodedFrame, H264Config, H264Encoder, H264ProfileLevel, H264Rate};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct VideoEncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub keyframe_sec: u32,
    pub kind: EncoderKind,
    pub profile: H264Profile,
    pub rate_control: RateControl,
    /// `true` en directo (baja latencia); `false` en grabación local (más margen de calidad).
    pub real_time: bool,
    /// Calidad constante (0.0..=1.0) en VideoToolbox: cuando se indica, reemplaza
    /// CBR/ABR para mantener un QP bajo constante incluso en pantallas estáticas.
    pub quality: Option<f32>,
}

pub type PacketSink = Box<dyn Fn(MediaPacket) + Send + Sync>;

/// Para qué hace falta un keyframe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyframeNeed {
    /// Un destino o una grabación empieza (o se resincroniza): en el siguiente frame.
    Now,
    /// Un destino descartó frames por congestión. Basta el siguiente GOP: un
    /// keyframe forzado lo pagarían en calidad todos los destinos del codificador.
    Recovery,
}

/// Pide un keyframe en la pista indicada (`None`: todas).
pub type KeyframeRequester = Arc<dyn Fn(Option<u8>, KeyframeNeed) + Send + Sync>;

/// Momento del lienzo de un frame. Los GOP se cuentan en ticks del lienzo,
/// así todas las calidades de un lienzo ponen el keyframe en el mismo frame
/// (Twitch Enhanced las corta a la vez para cambiar de calidad).
#[derive(Clone, Copy, Debug)]
pub struct FrameTick {
    /// Tick del lienzo desde que empezó la codificación.
    pub index: u64,
    /// Ticks por segundo del lienzo.
    pub fps: u32,
    /// Un GOP sólo empieza en ticks múltiplos de este valor: los que reciben
    /// todos los codificadores del lienzo (mcm de sus divisores).
    pub align: u64,
}

/// Una petición de recuperación sólo adelanta el keyframe si el siguiente GOP
/// tardaría más que esto (intervalos de keyframe largos).
const RECOVERY_MAX_WAIT_SEC: u64 = 3;
/// Sin GOP previo.
const NO_GOP: u64 = u64::MAX;

/// Cuándo va cada keyframe. Las calidades de Twitch Enhanced comparten uno: el
/// primer codificador que pasa por un tick decide por todos. Si no, una
/// petición que llega mientras se codifica un tick (desde el hilo de un
/// destino) caería en ese tick en unas calidades y en el siguiente en otras.
pub struct KeyframeClock(Mutex<ClockState>);

struct ClockState {
    now: bool,
    recovery: bool,
    /// GOP (tick / ticks por GOP) del último keyframe programado.
    last_gop: u64,
    last_key_tick: u64,
    /// Último tick decidido y si llevaba keyframe.
    decided: Option<(u64, bool)>,
}

impl KeyframeClock {
    pub fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(ClockState {
            now: true,
            recovery: false,
            last_gop: NO_GOP,
            last_key_tick: NO_GOP,
            decided: None,
        })))
    }

    fn request(&self, need: KeyframeNeed) {
        let mut state = self.0.lock();
        match need {
            KeyframeNeed::Now => state.now = true,
            KeyframeNeed::Recovery => state.recovery = true,
        }
    }

    /// ¿Va un keyframe en este tick? Al empezar cada GOP, cuando se pidió uno
    /// para ya o cuando una recuperación esperaría demasiado al siguiente GOP.
    fn decide(&self, tick: FrameTick, keyframe_sec: u32) -> bool {
        let mut state = self.0.lock();
        if let Some((index, keyframe)) = state.decided
            && index == tick.index
        {
            return keyframe;
        }
        if !tick.index.is_multiple_of(tick.align.max(1)) {
            return false;
        }
        let fps = u64::from(tick.fps.max(1));
        let gop_ticks = (fps * u64::from(keyframe_sec.clamp(1, 10))).max(1);
        let gop = tick.index / gop_ticks;
        let scheduled = std::mem::replace(&mut state.last_gop, gop) != gop;
        let now = std::mem::take(&mut state.now);
        let recovery = state.recovery && {
            let max_wait = RECOVERY_MAX_WAIT_SEC * fps;
            let until_next = gop_ticks - tick.index % gop_ticks;
            let last = state.last_key_tick;
            until_next > max_wait && (last == NO_GOP || tick.index.saturating_sub(last) >= max_wait)
        };
        let keyframe = scheduled || now || recovery;
        if keyframe {
            state.recovery = false;
            state.last_key_tick = tick.index;
        }
        state.decided = Some((tick.index, keyframe));
        keyframe
    }
}


/// Lo que necesita el hilo que publica los frames codificados.
struct OutputCtx {
    sink: PacketSink,
    track: u8,
    /// AVCDecoderConfigurationRecord enviado por última vez.
    last_config: Mutex<Vec<u8>>,
    encoded: AtomicU64,
    failed: AtomicU64,
    /// Última vez (`sys::now_ns`) que salió un frame del codificador vigente.
    last_output_ns: AtomicU64,
}

/// Lo que comparte el codificador con sus hilos (salida y reconstrucción).
struct Shared {
    live: Mutex<Arc<H264Encoder>>,
    /// Codificador sustituido cuyos últimos frames aún hay que publicar.
    retired: Mutex<Option<Arc<H264Encoder>>>,
    keyframes: Arc<KeyframeClock>,
    /// Envíos seguidos que el codificador ha rechazado.
    rejected: AtomicU32,
    rebuilding: AtomicBool,
    last_rebuild: Mutex<Option<Instant>>,
    /// Cuándo se perdió por última vez un codificador por hardware: si el
    /// recreado se pierde antes de `SOFTWARE_AFTER`, se pasa al de software.
    last_hardware_loss: Mutex<Option<Instant>>,
    rebuilds: AtomicU64,
    /// 1 software, 2 hardware (ver `hardware_code`).
    hardware: AtomicU8,
    last_submit_ns: AtomicU64,
    stall_from_ns: AtomicU64,
    stop: AtomicBool,
}

pub struct VideoEncoder {
    shared: Arc<Shared>,
    cfg: VideoEncoderConfig,
    ctx: Arc<OutputCtx>,
    bitrate_kbps: AtomicU32,
    /// Para frames de otro tamaño (calidades de Twitch Enhanced).
    scaler: Mutex<Option<FrameScaler>>,
    output: Option<JoinHandle<()>>,
}

/// Entre dos intentos de recrear el codificador.
const REBUILD_COOLDOWN: Duration = Duration::from_secs(2);
/// Dos pérdidas del codificador por hardware en este tiempo: el driver no es de
/// fiar y se sigue con el de software (el panel de GPU lo marca).
const SOFTWARE_AFTER: Duration = Duration::from_secs(60);

fn hardware_code(encoder: &H264Encoder) -> u8 {
    if encoder.is_hardware() { 2 } else { 1 }
}

/// Parámetros de Media Foundation para `cfg` a `kbps`.
fn h264_config(cfg: &VideoEncoderConfig, kbps: u32) -> H264Config {
    let fps = cfg.fps.max(1);
    let rate = match (cfg.quality, cfg.rate_control, cfg.real_time) {
        (Some(quality), _, _) => H264Rate::Quality((quality.clamp(0.0, 1.0) * 100.0).round() as u32),
        (None, RateControl::Cbr, _) => H264Rate::Cbr,
        (None, RateControl::Abr, real_time) => {
            let factor = if real_time { 1.5 } else { 2.0 };
            H264Rate::Vbr { peak_kbps: (f64::from(kbps) * factor) as u32 }
        }
    };
    H264Config {
        width: cfg.width,
        height: cfg.height,
        fps,
        bitrate_kbps: kbps,
        // El reloj de keyframes fuerza cada uno; éste es el respaldo del propio chip.
        gop_frames: fps * cfg.keyframe_sec.clamp(1, 10),
        profile: match cfg.profile {
            H264Profile::Baseline => H264ProfileLevel::Baseline,
            H264Profile::Main => H264ProfileLevel::Main,
            H264Profile::High => H264ProfileLevel::High,
        },
        rate,
    }
}

fn open_encoder(cfg: &VideoEncoderConfig, kbps: u32) -> Result<H264Encoder> {
    open_encoder_with(cfg, kbps, false)
}

fn open_encoder_with(cfg: &VideoEncoderConfig, kbps: u32, software: bool) -> Result<H264Encoder> {
    let software = software || cfg.kind == EncoderKind::H264Software;
    let force = std::env::var("ONDA_FORCE_SW_ENCODER").is_ok_and(|v| v == "1");
    H264Encoder::open(&h264_config(cfg, kbps), software || force)
}

impl VideoEncoder {
    pub fn new(cfg: &VideoEncoderConfig, sink: PacketSink) -> Result<Self> {
        Self::new_track(cfg, 0, (cfg.width, cfg.height), sink)
    }

    /// Codificador cuyos paquetes van a la pista `track` de una conexión
    /// multipista. Acepta frames de cualquier tamaño: los escala en la GPU al
    /// suyo (así cada calidad sale del mismo frame compuesto).
    pub fn new_track(cfg: &VideoEncoderConfig, track: u8, input_size: (u32, u32), sink: PacketSink) -> Result<Self> {
        Self::new_in_group(cfg, track, input_size, sink, KeyframeClock::new())
    }

    /// Como [`Self::new_track`], con los keyframes de `keyframes` (compartido por
    /// las calidades de una misma conexión).
    pub fn new_in_group(
        cfg: &VideoEncoderConfig,
        track: u8,
        _input_size: (u32, u32),
        sink: PacketSink,
        keyframes: Arc<KeyframeClock>,
    ) -> Result<Self> {
        let kbps = cfg.bitrate_kbps.max(100);
        let encoder = open_encoder(cfg, kbps)?;
        let ctx = Arc::new(OutputCtx {
            sink,
            track,
            last_config: Mutex::new(Vec::new()),
            encoded: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            last_output_ns: AtomicU64::new(0),
        });
        let shared = Arc::new(Shared {
            hardware: AtomicU8::new(hardware_code(&encoder)),
            live: Mutex::new(Arc::new(encoder)),
            retired: Mutex::new(None),
            keyframes,
            rejected: AtomicU32::new(0),
            rebuilding: AtomicBool::new(false),
            last_rebuild: Mutex::new(None),
            last_hardware_loss: Mutex::new(None),
            rebuilds: AtomicU64::new(0),
            last_submit_ns: AtomicU64::new(0),
            stall_from_ns: AtomicU64::new(super::sys::now_ns()),
            stop: AtomicBool::new(false),
        });
        let output = {
            let (shared, ctx) = (shared.clone(), ctx.clone());
            std::thread::Builder::new().name("onda-enc-out".into()).spawn(move || output_loop(&shared, &ctx))?
        };
        Ok(Self {
            shared,
            cfg: cfg.clone(),
            ctx,
            bitrate_kbps: AtomicU32::new(kbps),
            scaler: Mutex::new(None),
            output: Some(output),
        })
    }

    /// ¿Codifica el chip?
    pub fn hardware(&self) -> Option<bool> {
        match self.shared.hardware.load(Ordering::Relaxed) {
            0 => None,
            code => Some(code == 2),
        }
    }

    /// Bitrate de vídeo actual (kbps).
    pub fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps.load(Ordering::Relaxed)
    }

    /// Cambia el bitrate sin reiniciar el codificador (bitrate dinámico).
    pub fn set_bitrate(&self, kbps: u32) -> bool {
        let kbps = kbps.clamp(100, 500_000);
        let encoder = self.shared.live.lock().clone();
        let ok = encoder.set_bitrate(kbps);
        if ok {
            self.bitrate_kbps.store(kbps, Ordering::Relaxed);
        }
        ok
    }

    /// Pide un keyframe (a todo su grupo, si comparte reloj).
    pub fn request(&self, need: KeyframeNeed) {
        self.shared.keyframes.request(need);
    }

    fn keyframe_at(&self, tick: FrameTick) -> bool {
        self.shared.keyframes.decide(tick, self.cfg.keyframe_sec)
    }

    /// Codifica un frame con su tiempo de medios como reloj del GOP (sin lienzo).
    #[cfg(test)]
    pub fn encode(&self, frame: &PixelBuffer, pts_ms: u64, duration_ms: u64) -> bool {
        let fps = self.cfg.fps.max(1);
        let tick = FrameTick { index: pts_ms * u64::from(fps) / 1000, fps, align: 1 };
        self.encode_at(frame, pts_ms, duration_ms, tick)
    }

    pub fn encode_at(&self, frame: &PixelBuffer, pts_ms: u64, _duration_ms: u64, tick: FrameTick) -> bool {
        let shared = &self.shared;
        let keyframe = self.keyframe_at(tick);
        let scaled;
        let frame = if (frame.width(), frame.height()) == (self.cfg.width as usize, self.cfg.height as usize) {
            frame
        } else {
            let mut scaler = self.scaler.lock();
            if scaler.is_none() {
                *scaler = FrameScaler::new(self.cfg.width, self.cfg.height);
            }
            scaled = scaler.as_mut().and_then(|s| s.scale(frame));
            match &scaled {
                Some(frame) => frame,
                None => {
                    if keyframe {
                        shared.keyframes.request(KeyframeNeed::Now);
                    }
                    self.ctx.failed.fetch_add(1, Ordering::Relaxed);
                    return false;
                }
            }
        };
        let encoder = shared.live.lock().clone();
        let result = encoder.encode(frame, pts_ms as i64 * 10_000, keyframe);
        let ok = result.is_ok();
        // También si falló: un MFT colgado rechaza los envíos (sin hueco) y
        // lleva tiempo sin devolver nada.
        let stalled = self.output_stalled();
        let rejected = if ok {
            shared.rejected.store(0, Ordering::Relaxed);
            0
        } else {
            if keyframe {
                shared.keyframes.request(KeyframeNeed::Now);
            }
            self.ctx.failed.fetch_add(1, Ordering::Relaxed);
            shared.rejected.fetch_add(1, Ordering::Relaxed) + 1
        };
        if let Some(reason) = self.lost(&encoder, result.err(), rejected, stalled) {
            self.recover(reason);
        }
        ok
    }

    /// ¿Lleva el codificador `OUTPUT_STALL_NS` aceptando frames sin devolver
    /// ninguno? Un hueco de envíos vuelve a empezar la cuenta.
    fn output_stalled(&self) -> bool {
        let shared = &self.shared;
        let now = super::sys::now_ns();
        let previous = shared.last_submit_ns.swap(now, Ordering::Relaxed);
        let from = stall_reference(now, previous, shared.stall_from_ns.load(Ordering::Relaxed));
        shared.stall_from_ns.store(from, Ordering::Relaxed);
        now.saturating_sub(from.max(self.ctx.last_output_ns.load(Ordering::Relaxed))) > OUTPUT_STALL_NS
    }

    /// Si el codificador ya no codifica, por qué.
    fn lost(&self, encoder: &H264Encoder, error: Option<anyhow::Error>, rejected: u32, stalled: bool) -> Option<String> {
        if encoder.is_dead() {
            return Some(format!("se detuvo ({})", error.map_or_else(|| "sin error".into(), |e| format!("{e:#}"))));
        }
        if stalled {
            return Some(format!("sin salida en {} s", OUTPUT_STALL_NS / 1_000_000_000));
        }
        // Un segundo de frames (mínimo 10) seguidos con error. Un chip sólo
        // saturado responde tarde, pero responde: no es motivo para recrearlo.
        let limit = self.cfg.fps.max(10);
        (rejected >= limit).then(|| {
            format!("{rejected} envíos rechazados ({})", error.map_or_else(String::new, |e| format!("{e:#}")))
        })
    }

    /// Sustituye el codificador por otro igual, creado en otro hilo: crearlo no
    /// debe parar el hilo de composición. Quien usa este codificador no nota el cambio.
    fn recover(&self, reason: String) {
        let shared = &self.shared;
        {
            let mut last = shared.last_rebuild.lock();
            let now = Instant::now();
            if last.is_some_and(|t| now.saturating_duration_since(t) < REBUILD_COOLDOWN) {
                return;
            }
            if shared.rebuilding.swap(true, Ordering::AcqRel) {
                return;
            }
            *last = Some(now);
        }
        let (w, h) = (self.cfg.width, self.cfg.height);
        let software = self.hardware() == Some(true) && {
            let mut last = shared.last_hardware_loss.lock();
            let now = Instant::now();
            let again = last.is_some_and(|t| now.saturating_duration_since(t) < SOFTWARE_AFTER);
            *last = Some(now);
            again
        };
        if software {
            log::warn!("Codificador {} {w}×{h} perdido otra vez ({reason}): se sigue por software", self.cfg.kind.label());
        } else {
            log::warn!("Codificador {} {w}×{h} sin respuesta ({reason}): se recrea", self.cfg.kind.label());
        }
        let (shared, cfg, kbps) = (self.shared.clone(), self.cfg.clone(), self.bitrate_kbps());
        let rebuild = move || {
            match open_encoder_with(&cfg, kbps, software) {
                Ok(encoder) => {
                    shared.hardware.store(hardware_code(&encoder), Ordering::Relaxed);
                    let old = std::mem::replace(&mut *shared.live.lock(), Arc::new(encoder));
                    old.shutdown();
                    *shared.retired.lock() = Some(old);
                    shared.stall_from_ns.store(super::sys::now_ns(), Ordering::Relaxed);
                    shared.rejected.store(0, Ordering::Relaxed);
                    // El nuevo empieza en keyframe (y, en un grupo, todas las calidades con él).
                    shared.keyframes.request(KeyframeNeed::Now);
                    shared.rebuilds.fetch_add(1, Ordering::Relaxed);
                    log::info!("Codificador {w}×{h} recreado");
                }
                Err(e) => log::error!("No se pudo recrear el codificador {w}×{h}: {e:#}"),
            }
            *shared.last_rebuild.lock() = Some(Instant::now());
            shared.rebuilding.store(false, Ordering::Release);
        };
        if let Err(e) = std::thread::Builder::new().name("onda-enc-rebuild".into()).spawn(rebuild) {
            log::error!("No se pudo lanzar la recreación del codificador: {e}");
            self.shared.rebuilding.store(false, Ordering::Release);
        }
    }

    pub fn frames_encoded(&self) -> u64 {
        self.ctx.encoded.load(Ordering::Relaxed)
    }

    pub fn frames_failed(&self) -> u64 {
        self.ctx.failed.load(Ordering::Relaxed)
    }

    /// Veces que se ha recreado el codificador.
    #[cfg(test)]
    fn rebuilds(&self) -> u64 {
        self.shared.rebuilds.load(Ordering::Relaxed)
    }

    /// Deja el MFT actual sin contestar (como un driver colgado).
    #[cfg(test)]
    fn hang_session(&self) {
        self.shared.live.lock().clone().hang_for_tests();
    }

    /// Simula que el sistema pierde el codificador (tras entregar lo que tenía).
    #[cfg(test)]
    fn invalidate_session(&self) {
        let encoder = self.shared.live.lock().clone();
        encoder.flush();
        encoder.shutdown();
    }
}

impl Drop for VideoEncoder {
    /// Vacía el codificador y publica sus últimos frames antes de soltarlo.
    fn drop(&mut self) {
        let encoder = self.shared.live.lock().clone();
        encoder.flush();
        drop(encoder);
        self.shared.stop.store(true, Ordering::Release);
        if let Some(output) = self.output.take() {
            let _ = output.join();
        }
    }
}

/// Hilo `onda-enc-out`: publica cada frame que sale del codificador vigente.
fn output_loop(shared: &Shared, ctx: &OutputCtx) {
    loop {
        let stopping = shared.stop.load(Ordering::Acquire);
        if let Some(old) = shared.retired.lock().take() {
            for frame in old.poll() {
                publish(ctx, &frame);
            }
        }
        let encoder = shared.live.lock().clone();
        let frames = if stopping { encoder.poll() } else { encoder.wait(Duration::from_millis(20)) };
        if frames.is_empty() && !stopping && encoder.is_dead() {
            // Esperando a que se recree.
            std::thread::sleep(Duration::from_millis(5));
        }
        for frame in &frames {
            publish(ctx, frame);
        }
        if stopping {
            break;
        }
    }
}

/// Convierte un frame codificado (Annex B) en paquetes FLV: la cabecera de
/// secuencia cuando cambian la SPS/PPS y luego el frame en AVCC.
fn publish(ctx: &OutputCtx, frame: &EncodedFrame) {
    ctx.last_output_ns.store(super::sys::now_ns(), Ordering::Relaxed);
    let nalus = avc::split_annexb(&frame.annexb);
    let ts_ms = (frame.dts_100ns.max(0) / 10_000).min(i64::from(u32::MAX)) as u32;
    let cts = ((frame.pts_100ns - frame.dts_100ns) / 10_000).clamp(0, 10_000) as i32;
    if frame.keyframe {
        let find = |kind| nalus.iter().find(|n| avc::nal_type(n) == kind);
        if let (Some(sps), Some(pps)) = (find(7), find(8)) {
            let config = avc::avc_decoder_config(sps, pps);
            let mut last = ctx.last_config.lock();
            if *last != config {
                let mut header = flv::video_sequence_header_track(&config, false, ctx.track);
                header.ts_ms = ts_ms;
                (ctx.sink)(header);
                *last = config;
            }
        }
    }
    let len: usize = nalus.iter().filter(|n| !matches!(avc::nal_type(n), 7..=9)).map(|n| 4 + n.len()).sum();
    if len == 0 {
        return;
    }
    let packet = flv::video_frame_track(len, frame.keyframe, ts_ms, cts, false, ctx.track, |body| {
        avc::to_avcc(&nalus, body);
        true
    });
    if let Some(packet) = packet {
        ctx.encoded.fetch_add(1, Ordering::Relaxed);
        (ctx.sink)(packet);
    }
}

/// Una sesión que acepta frames pero no entrega nada durante este tiempo está
/// colgada. Si dejan de enviarse frames más de la mitad, la cuenta vuelve a
/// empezar (ver `stall_reference`).
const OUTPUT_STALL_NS: u64 = 3_000_000_000;

/// Desde cuándo se cuenta el silencio del callback al enviar en `now` (el
/// envío anterior fue en `previous`): tras un hueco de envíos, desde ahora.
fn stall_reference(now: u64, previous: u64, from: u64) -> u64 {
    if now.saturating_sub(previous) > OUTPUT_STALL_NS / 2 { now } else { from }
}


/// Las pruebas abren de una en una las sesiones del chip: el driver de AMD
/// deja de contestar a alguna si se abren ocho a la vez, y Onda nunca lo hace.
#[cfg(test)]
fn hardware_turn() -> parking_lot::MutexGuard<'static, ()> {
    static TURN: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    TURN.lock()
}

#[cfg(test)]
fn test_config(width: u32, height: u32, fps: u32, kbps: u32, keyframe_sec: u32, kind: EncoderKind) -> VideoEncoderConfig {
    VideoEncoderConfig {
        width, height, fps, bitrate_kbps: kbps, keyframe_sec,
        kind, profile: H264Profile::High, rate_control: RateControl::Cbr,
        real_time: true, quality: None,
    }
}

#[cfg(test)]
fn nv12_pool(width: u32, height: u32) -> super::sys::BufferPool {
    super::sys::BufferPool::new(width, height, super::sys::PixelFormat::Nv12Video, super::sys::ColorMatrix::Bt709).unwrap()
}

#[cfg(test)]
#[test]
fn the_first_frame_publishes_its_sequence_header_and_then_a_keyframe() {
    let _turn = hardware_turn();
    let cfg = test_config(640, 360, 60, 2500, 2, EncoderKind::H264Hardware);
    let (tx, rx) = std::sync::mpsc::channel();
    let encoder = VideoEncoder::new(&cfg, Box::new(move |pkt| tx.send(pkt).unwrap())).unwrap();
    assert_eq!((encoder.frames_encoded(), encoder.frames_failed()), (0, 0));
    assert!(rx.try_recv().is_err());

    let pool = nv12_pool(640, 360);
    assert!(encoder.encode(&pool.next().unwrap(), 123, 17));
    drop(encoder); // vacía y publica lo pendiente
    let packets: Vec<_> = rx.into_iter().collect();
    assert_eq!(packets.len(), 2);
    assert!(packets[0].header && packets[0].keyframe);
    // AVCDecoderConfigurationRecord versión 1, perfil High.
    assert_eq!(&packets[0].data[5..7], &[1, 100]);
    assert!(packets[1].keyframe && !packets[1].header);
    assert_eq!(packets[1].ts_ms, 123);
}

#[cfg(test)]
#[test]
fn encoders_emit_periodic_keyframes_in_media_time() {
    let _turn = hardware_turn();
    let pool = nv12_pool(320, 180);
    let frame = pool.next().unwrap();
    for kind in [EncoderKind::H264Hardware, EncoderKind::H264Software] {
        let cfg = test_config(320, 180, 4, 400, 1, kind);
        let (tx, rx) = std::sync::mpsc::channel();
        let encoder = VideoEncoder::new(&cfg, Box::new(move |pkt| tx.send(pkt).unwrap())).unwrap();
        assert_eq!(encoder.hardware(), Some(kind == EncoderKind::H264Hardware));
        for pts in [0, 250, 500, 750, 1000] {
            assert!(encoder.encode(&frame, pts, 250));
        }
        drop(encoder);
        let keyframes: Vec<_> = rx.into_iter().filter(|p| !p.header && p.keyframe).map(|p| p.ts_ms).collect();
        assert_eq!(keyframes, [0, 1000], "{kind:?}");
    }
}

#[cfg(test)]
#[test]
fn a_lost_session_is_recreated_and_resumes_with_a_keyframe() {
    let _turn = hardware_turn();
    let cfg = test_config(320, 180, 30, 800, 2, EncoderKind::H264Hardware);
    let (tx, rx) = std::sync::mpsc::channel();
    let encoder = VideoEncoder::new(&cfg, Box::new(move |pkt| tx.send(pkt).unwrap())).unwrap();
    let pool = nv12_pool(320, 180);
    let frame = pool.next().unwrap();
    for i in 0..5 {
        assert!(encoder.encode(&frame, i * 33, 33));
    }
    encoder.invalidate_session();
    // El primer envío tras perder el codificador falla y lo recrea en otro hilo.
    assert!(!encoder.encode(&frame, 5 * 33, 33));
    let deadline = Instant::now() + Duration::from_secs(5);
    while encoder.rebuilds() == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(encoder.rebuilds(), 1);
    for i in 6..12 {
        assert!(encoder.encode(&frame, i * 33, 33));
    }
    drop(encoder);
    let frames: Vec<_> = rx.into_iter().filter(|p| !p.header).collect();
    let times: Vec<_> = frames.iter().map(|p| p.ts_ms).collect();
    assert!(times.windows(2).all(|w| w[0] < w[1]), "{times:?}");
    let resumed = frames.iter().position(|p| p.ts_ms >= 6 * 33).unwrap();
    assert!(frames[resumed].keyframe, "{times:?}");
    assert_eq!(frames.len(), 11);
}

/// Un MFT de hardware que acepta frames y deja de contestar (driver colgado):
/// el compositor no se bloquea, el codificador se recrea en segundos y, si el
/// recreado también se cuelga enseguida, pasa al de software.
#[cfg(test)]
#[test]
fn a_hung_hardware_session_recovers_and_then_falls_back_to_software() {
    let _turn = hardware_turn();
    let cfg = test_config(320, 180, 30, 800, 2, EncoderKind::H264Hardware);
    let (tx, rx) = std::sync::mpsc::channel();
    let encoder = VideoEncoder::new(&cfg, Box::new(move |pkt| tx.send(pkt).unwrap())).unwrap();
    assert_eq!(encoder.hardware(), Some(true), "esta prueba necesita el codificador por hardware");
    let pool = nv12_pool(320, 180);
    let mut pts = 0u64;
    // Envía frames a 30 fps hasta que `done` o se acabe el plazo; devuelve la
    // llamada más larga a `encode`.
    let mut run = |done: &dyn Fn(&VideoEncoder) -> bool, secs: u64| {
        let deadline = Instant::now() + Duration::from_secs(secs);
        let mut longest = Duration::ZERO;
        while !done(&encoder) {
            assert!(Instant::now() < deadline, "sin recuperarse en {secs} s");
            let start = Instant::now();
            encoder.encode(&pool.next().unwrap(), pts, 33);
            longest = longest.max(start.elapsed());
            pts += 33;
            std::thread::sleep(Duration::from_millis(33).saturating_sub(start.elapsed()));
        }
        longest
    };
    run(&|e| e.frames_encoded() >= 5, 5);
    encoder.hang_session();
    let longest = run(&|e| e.rebuilds() >= 1, 8);
    assert!(longest < Duration::from_millis(400), "encode bloqueó {longest:?}");
    assert_eq!(encoder.hardware(), Some(true), "el primer cuelgue se recrea por hardware");
    let resumed = encoder.frames_encoded();
    run(&|e| e.frames_encoded() >= resumed + 5, 5);
    // Se vuelve a colgar al poco: el driver no es de fiar, se pasa a software.
    encoder.hang_session();
    let longest = run(&|e| e.rebuilds() >= 2, 8);
    assert!(longest < Duration::from_millis(400), "encode bloqueó {longest:?}");
    assert_eq!(encoder.hardware(), Some(false));
    let resumed = encoder.frames_encoded();
    run(&|e| e.frames_encoded() >= resumed + 5, 5);
    drop(encoder);
    assert!(rx.into_iter().any(|p| !p.header));
}

#[cfg(test)]
#[test]
fn frames_of_another_size_are_scaled_to_the_encoder() {
    let _turn = hardware_turn();
    // Una calidad de 640×360 de un lienzo de 1280×720 (Twitch Enhanced).
    let cfg = test_config(640, 360, 30, 1000, 2, EncoderKind::H264Hardware);
    let (tx, rx) = std::sync::mpsc::channel();
    let encoder = VideoEncoder::new_track(&cfg, 1, (1280, 720), Box::new(move |pkt| tx.send(pkt).unwrap())).unwrap();
    let pool = nv12_pool(1280, 720);
    for i in 0..3 {
        assert!(encoder.encode(&pool.next().unwrap(), i * 33, 33));
    }
    drop(encoder);
    let frames: Vec<_> = rx.into_iter().filter(|p| !p.header).collect();
    assert_eq!(frames.len(), 3);
    assert!(frames.iter().all(|p| p.track == 1));
}

#[cfg(test)]
#[test]
fn hevc_requests_are_encoded_as_h264() {
    let _turn = hardware_turn();
    let cfg = test_config(320, 180, 30, 800, 2, EncoderKind::HevcHardware);
    let (tx, rx) = std::sync::mpsc::channel();
    let encoder = VideoEncoder::new(&cfg, Box::new(move |pkt| tx.send(pkt).unwrap())).unwrap();
    assert!(encoder.encode(&nv12_pool(320, 180).next().unwrap(), 0, 33));
    drop(encoder);
    let header = rx.into_iter().find(|p| p.header).unwrap();
    // Cabecera de secuencia AVC clásica (no la extendida «hvc1»).
    assert_eq!(&header.data[..2], &[0x17, 0x00]);
}

#[cfg(test)]
#[test]
fn a_session_that_accepts_frames_but_never_answers_is_lost() {
    let _turn = hardware_turn();
    const S: u64 = 1_000_000_000;
    let stalled = |now: u64, previous: u64, from: u64, output: u64| {
        let from = stall_reference(now, previous, from);
        now.saturating_sub(from.max(output)) > OUTPUT_STALL_NS
    };
    // Envíos cada 33 ms y el callback calla desde hace más de 3 s.
    assert!(stalled(100 * S, 100 * S - S / 30, 90 * S, 96 * S));
    // Responde (aunque sea descartando frames): sigue viva.
    assert!(!stalled(100 * S, 100 * S - S / 30, 90 * S, 99 * S));
    // Tras un hueco de envíos (la composición falló un rato) la cuenta vuelve a empezar.
    assert!(!stalled(100 * S, 98 * S, 90 * S, 50 * S));
    // Recién creada, antes de su primera respuesta.
    assert!(!stalled(100 * S, 0, 0, 0));
}

#[cfg(test)]
#[test]
fn keyframes_align_across_tracks_and_recovery_waits_for_the_next_gop() {
    let _turn = hardware_turn();
    let open = |fps, keyframe_sec, clock: &Arc<KeyframeClock>| {
        let cfg = VideoEncoderConfig {
            width: 320, height: 180, fps, bitrate_kbps: 400, keyframe_sec,
            kind: EncoderKind::H264Hardware, profile: H264Profile::High, rate_control: RateControl::Cbr,
            real_time: true, quality: None,
        };
        VideoEncoder::new_in_group(&cfg, 0, (320, 180), Box::new(|_| {}), clock.clone()).unwrap()
    };
    // Lienzo a 60 fps: una calidad a 60 y otra a 30 (divisor 2), GOP de 2 s.
    // Empiezan en un tick impar y se salta el tick del GOP: las dos lo ponen en el mismo.
    let clock = KeyframeClock::new();
    let (full, half) = (open(60, 2, &clock), open(30, 2, &clock));
    let mut keys: [Vec<u64>; 2] = [vec![], vec![]];
    for index in (1001..1500).filter(|&i| i != 1080) {
        let tick = FrameTick { index, fps: 60, align: 2 };
        if full.keyframe_at(tick) { keys[0].push(index); }
        if index == 1300 {
            full.request(KeyframeNeed::Recovery);
        }
        // Una petición urgente llega (desde otro hilo) entre la primera calidad y la
        // segunda del mismo tick: las dos la atienden en el siguiente, no cada una en uno.
        if index == 1402 {
            half.request(KeyframeNeed::Now);
        }
        if index % 2 == 0 && half.keyframe_at(tick) { keys[1].push(index); }
    }
    // La recuperación de 1300 espera al GOP de 1320; la petición urgente, al tick 1404.
    assert_eq!(keys[0], [1002, 1082, 1200, 1320, 1404, 1440]);
    assert_eq!(keys[0], keys[1]);

    // Con un GOP de 10 s, una recuperación no espera al siguiente: va en cuanto
    // han pasado 3 s desde el último keyframe.
    let long = open(30, 10, &KeyframeClock::new());
    let mut keys = vec![];
    for index in 0..400 {
        if index == 30 { long.request(KeyframeNeed::Recovery); }
        if long.keyframe_at(FrameTick { index, fps: 30, align: 1 }) { keys.push(index); }
    }
    assert_eq!(keys, [0, 90, 300]);
}
