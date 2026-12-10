//! Codificador de vídeo. En Windows será Media Foundation (H.264 por hardware,
//! Task 6); de momento el reloj de keyframes es el de siempre y el codificador
//! es un stub que no se puede abrir: el motor corre, pero no emite vídeo.

use super::flv::MediaPacket;
use super::sys::PixelBuffer;
use crate::config::{EncoderKind, H264Profile, RateControl};
use anyhow::{Result, bail};
use parking_lot::Mutex;
use std::sync::Arc;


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


pub struct VideoEncoder {
    cfg: VideoEncoderConfig,
    keyframes: Arc<KeyframeClock>,
}

impl VideoEncoder {
    pub fn new(cfg: &VideoEncoderConfig, sink: PacketSink) -> Result<Self> {
        Self::new_track(cfg, 0, (cfg.width, cfg.height), sink)
    }

    /// Codificador cuyos paquetes van a la pista `track` de una conexión multipista.
    pub fn new_track(cfg: &VideoEncoderConfig, track: u8, input_size: (u32, u32), sink: PacketSink) -> Result<Self> {
        Self::new_in_group(cfg, track, input_size, sink, KeyframeClock::new())
    }

    /// Como [`Self::new_track`], con los keyframes de `keyframes`.
    pub fn new_in_group(
        cfg: &VideoEncoderConfig,
        _track: u8,
        _input_size: (u32, u32),
        _sink: PacketSink,
        keyframes: Arc<KeyframeClock>,
    ) -> Result<Self> {
        if cfg!(test) {
            return Ok(Self { cfg: cfg.clone(), keyframes });
        }
        super::not_yet_on_windows("codificador de vídeo", &format!("{:?}", cfg.kind));
        bail!("El codificador de vídeo aún no está disponible en Windows")
    }

    /// ¿Codifica el chip? (`None`: no se sabe).
    pub fn hardware(&self) -> Option<bool> {
        None
    }

    pub fn bitrate_kbps(&self) -> u32 {
        self.cfg.bitrate_kbps
    }

    pub fn set_bitrate(&self, _kbps: u32) -> bool {
        false
    }

    /// Pide un keyframe (a todo su grupo, si comparte reloj).
    pub fn request(&self, need: KeyframeNeed) {
        self.keyframes.request(need);
    }

    #[cfg(test)]
    fn keyframe_at(&self, tick: FrameTick) -> bool {
        self.keyframes.decide(tick, self.cfg.keyframe_sec)
    }

    /// Codifica un frame con su tiempo de medios como reloj del GOP (sin lienzo).
    #[cfg(test)]
    pub fn encode(&self, frame: &PixelBuffer, pts_ms: u64, duration_ms: u64) -> bool {
        let fps = self.cfg.fps.max(1);
        let tick = FrameTick { index: pts_ms * u64::from(fps) / 1000, fps, align: 1 };
        self.encode_at(frame, pts_ms, duration_ms, tick)
    }

    pub fn encode_at(&self, _frame: &PixelBuffer, _pts_ms: u64, _duration_ms: u64, _tick: FrameTick) -> bool {
        false
    }

    pub fn frames_encoded(&self) -> u64 {
        0
    }

    pub fn frames_failed(&self) -> u64 {
        0
    }
}

#[allow(dead_code)]
/// Una sesión que acepta frames pero no entrega nada durante este tiempo está
/// colgada. Si dejan de enviarse frames más de la mitad, la cuenta vuelve a
/// empezar (ver `stall_reference`).
const OUTPUT_STALL_NS: u64 = 3_000_000_000;

/// Desde cuándo se cuenta el silencio del callback al enviar en `now` (el
/// envío anterior fue en `previous`): tras un hueco de envíos, desde ahora.
fn stall_reference(now: u64, previous: u64, from: u64) -> u64 {
    if now.saturating_sub(previous) > OUTPUT_STALL_NS / 2 { now } else { from }
}


#[cfg(test)]
#[test]
fn a_session_that_accepts_frames_but_never_answers_is_lost() {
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
