// SPDX-License-Identifier: GPL-3.0-only
//! Codificador H.264 de Media Foundation: el MFT de hardware de la GPU (AMD,
//! NVIDIA, Intel) leyendo los frames NV12 directamente de la memoria de vídeo,
//! o, si no hay ninguno que funcione, el MFT de software de Microsoft.

use crate::cv::PixelBuffer;
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{VARIANT_FALSE, VARIANT_TRUE};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoIncrementMTAUsage, CoTaskMemFree};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_UI4};
use windows::core::{GUID, Interface, PWSTR};

/// Parámetros del codificador.
#[derive(Clone, Debug, Default)]
pub struct H264Config {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Frames entre keyframes que pone el propio codificador.
    pub gop_frames: u32,
    pub profile: H264ProfileLevel,
    pub rate: H264Rate,
}

/// Perfil H.264 (`eAVEncH264VProfile`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum H264ProfileLevel {
    Baseline,
    Main,
    #[default]
    High,
}

/// Control de bitrate.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum H264Rate {
    /// Bitrate constante (directo).
    #[default]
    Cbr,
    /// Bitrate medio con picos de hasta `peak_kbps`.
    Vbr { peak_kbps: u32 },
    /// Calidad constante (0..=100), para grabación local; `bitrate_kbps` es el respaldo.
    Quality(u32),
}

/// Un frame codificado (Annex B, con start codes).
#[derive(Clone, Debug)]
pub struct EncodedFrame {
    pub annexb: Vec<u8>,
    pub keyframe: bool,
    pub pts_100ns: i64,
    pub dts_100ns: i64,
}

/// Desde dónde llegan los frames al MFT.
enum Input {
    /// MFT de hardware: lee la textura NV12 de la GPU compartida.
    Gpu,
    /// MFT de software: copia del NV12 a la CPU.
    Cpu,
}

struct State {
    /// Peticiones de entrada (`METransformNeedInput`) sin atender.
    credits: u32,
    /// Frames esperando una petición de entrada (y si llevan keyframe forzado).
    pending: VecDeque<(IMFSample, bool)>,
    /// Frames que el MFT todavía puede estar leyendo: el pool no debe reutilizar
    /// su textura hasta que salga un frame con ese tiempo o posterior.
    in_flight: VecDeque<(i64, PixelBuffer)>,
    out: Vec<EncodedFrame>,
    /// Frames entregados al MFT y frames que ha devuelto.
    fed: u64,
    produced: u64,
    drained: bool,
    /// El hilo de eventos terminó (MFT apagado o con error).
    dead: bool,
}

struct Shared {
    transform: IMFTransform,
    codec: Option<ICodecAPI>,
    output_id: u32,
    input_id: u32,
    /// El MFT entrega sus propias muestras de salida.
    provides_samples: bool,
    output_size: u32,
    /// SPS y PPS (Annex B) del tipo de salida, para keyframes que no las llevan.
    sequence_header: Mutex<Vec<u8>>,
    /// Serializa las llamadas al MFT (ProcessInput/ProcessOutput/drenado). Va
    /// aparte de `state` para que nadie espere al chip con el estado tomado:
    /// `ProcessOutput` de algunos drivers bloquea más de un frame.
    /// Orden: `mft` antes que `state`; con `state` tomado sólo `try_lock`.
    mft: Mutex<()>,
    state: Mutex<State>,
    ready: Condvar,
    /// Pruebas: el hilo de eventos ignora al MFT (como un driver colgado).
    hung: std::sync::atomic::AtomicBool,
    /// Pruebas: el apagado del MFT tarda como un driver que no contesta.
    stall_shutdown: std::sync::atomic::AtomicBool,
    /// Ya se pidió el apagado.
    shut: std::sync::atomic::AtomicBool,
}

/// Lo que devuelve una llamada a `ProcessOutput`.
enum Fetched {
    NeedMoreInput,
    /// Cambio de tipo de salida o muestra vacía: puede haber más.
    Nothing,
    Frame(EncodedFrame),
}

// SAFETY: las interfaces COM del MFT son de un objeto de apartamento libre (MTA,
// ver `startup`); las llamadas que no se pueden solapar van bajo `state`.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

/// Codificador H.264 sobre un MFT de Media Foundation.
pub struct H264Encoder {
    shared: Arc<Shared>,
    activate: IMFActivate,
    input: Input,
    hardware: bool,
    name: String,
    cfg: H264Config,
    /// Buffer de NV12 en CPU reutilizado (MFT de software).
    events: Option<std::thread::JoinHandle<()>>,
    _manager: Option<IMFDXGIDeviceManager>,
}

// SAFETY: ver `Shared`.
unsafe impl Send for H264Encoder {}
unsafe impl Sync for H264Encoder {}

/// Lo que tarda como mucho un vaciado (`flush`).
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
/// Frames que pueden estar dentro del MFT a la vez (o esperando a entrar).
const MAX_IN_FLIGHT: usize = 16;
/// Lo que espera `encode` a que haya hueco; después descarta ese frame. Corto:
/// el que espera es el hilo de composición (el atasco lo detecta quien llama,
/// por el tiempo sin salida).
const FULL_WAIT: Duration = Duration::from_millis(250);

/// Inicia Media Foundation (una vez por proceso) en el apartamento MTA.
pub(crate) fn startup() -> anyhow::Result<()> {
    static STARTED: OnceLock<Result<(), String>> = OnceLock::new();
    STARTED
        .get_or_init(|| {
            // SAFETY: inicialización global sin punteros; se queda activa hasta salir.
            unsafe {
                if let Err(e) = CoIncrementMTAUsage() {
                    log::warn!("CoIncrementMTAUsage: {e}");
                }
                MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(|e| format!("MFStartup: {e}"))
            }
        })
        .clone()
        .map_err(anyhow::Error::msg)
}

fn variant_u32(value: u32) -> VARIANT {
    let mut v = VARIANT::default();
    // SAFETY: se escribe el discriminante y el campo que le corresponde.
    unsafe {
        let inner = &mut *v.Anonymous.Anonymous;
        inner.vt = VT_UI4;
        inner.Anonymous.ulVal = value;
    }
    v
}

fn variant_bool(value: bool) -> VARIANT {
    let mut v = VARIANT::default();
    // SAFETY: como en `variant_u32`.
    unsafe {
        let inner = &mut *v.Anonymous.Anonymous;
        inner.vt = VT_BOOL;
        inner.Anonymous.boolVal = if value { VARIANT_TRUE } else { VARIANT_FALSE };
    }
    v
}

/// Los MFT codificadores NV12 → H.264 que hay, en el orden de preferencia del sistema.
fn enumerate(flags: MFT_ENUM_FLAG) -> Vec<IMFActivate> {
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
    let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: punteros de salida locales; la lista la reserva MF con CoTaskMemAlloc
    // y se libera aquí tras sacar (y quedarse con) cada referencia.
    unsafe {
        if MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, Some(&input), Some(&output), &mut list, &mut count).is_err()
            || list.is_null()
        {
            return Vec::new();
        }
        let found = std::slice::from_raw_parts_mut(list, count as usize).iter_mut().filter_map(Option::take).collect();
        CoTaskMemFree(Some(list as *const _));
        found
    }
}

fn friendly_name(activate: &IMFActivate) -> String {
    let mut text = PWSTR::null();
    let mut len = 0u32;
    // SAFETY: MF reserva la cadena con CoTaskMemAlloc; se copia y se libera.
    unsafe {
        if activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut text, &mut len).is_err() || text.is_null() {
            return "MFT H.264".into();
        }
        let name = text.to_string().unwrap_or_default();
        CoTaskMemFree(Some(text.0 as *const _));
        name
    }
}

/// LUID del adaptador de un MFT de hardware (`None` si no lo indica).
fn adapter_luid(activate: &IMFActivate) -> Option<i64> {
    // SAFETY: lectura de atributos con búferes locales.
    unsafe {
        if let Ok(value) = activate.GetUINT64(&MFT_ENUM_ADAPTER_LUID) {
            return Some(value as i64);
        }
        let mut blob = [0u8; 8];
        activate.GetBlob(&MFT_ENUM_ADAPTER_LUID, &mut blob, None).ok()?;
        let low = u32::from_le_bytes(blob[..4].try_into().ok()?);
        let high = i32::from_le_bytes(blob[4..].try_into().ok()?);
        Some((i64::from(high) << 32) | i64::from(low))
    }
}

fn video_type(subtype: &GUID, cfg: &H264Config) -> windows::core::Result<IMFMediaType> {
    // SAFETY: atributos de un tipo recién creado.
    unsafe {
        let mt = MFCreateMediaType()?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, (u64::from(cfg.width) << 32) | u64::from(cfg.height))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(cfg.fps.max(1)) << 32) | 1)?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        // Lo que produce el compositor: BT.709 en rango de vídeo.
        mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(mt)
    }
}

/// Bitrate, GOP y latencia por `ICodecAPI`. Antes de los tipos: el MFT de
/// software sólo acepta el modo de bitrate entonces.
fn configure(codec: &ICodecAPI, cfg: &H264Config) {
    let mode = match cfg.rate {
        H264Rate::Cbr => eAVEncCommonRateControlMode_CBR,
        H264Rate::Vbr { .. } => eAVEncCommonRateControlMode_PeakConstrainedVBR,
        H264Rate::Quality(_) => eAVEncCommonRateControlMode_Quality,
    };
    let mut settings: Vec<(&GUID, VARIANT, &str)> = vec![
        (&CODECAPI_AVEncCommonRateControlMode, variant_u32(mode.0 as u32), "modo de bitrate"),
        (&CODECAPI_AVEncCommonMeanBitRate, variant_u32(cfg.bitrate_kbps.max(100) * 1000), "bitrate"),
        (&CODECAPI_AVEncMPVGOPSize, variant_u32(cfg.gop_frames.max(1)), "GOP"),
        (&CODECAPI_AVEncMPVDefaultBPictureCount, variant_u32(0), "frames B"),
        (&CODECAPI_AVLowLatencyMode, variant_bool(true), "baja latencia"),
    ];
    match cfg.rate {
        H264Rate::Cbr => {}
        H264Rate::Vbr { peak_kbps } => {
            settings.push((&CODECAPI_AVEncCommonMaxBitRate, variant_u32(peak_kbps.max(100) * 1000), "bitrate máximo"));
        }
        H264Rate::Quality(quality) => {
            settings.push((&CODECAPI_AVEncCommonQuality, variant_u32(quality.min(100)), "calidad"));
        }
    }
    for (api, value, what) in settings {
        // SAFETY: GUID y VARIANT válidos durante la llamada.
        if let Err(e) = unsafe { codec.SetValue(api, &value) } {
            log::debug!("El codificador no acepta {what}: {e}");
        }
    }
}

impl H264Encoder {
    /// Abre el MFT de hardware de la GPU de Onda o, si falla (o con
    /// `ONDA_FORCE_SW_ENCODER=1`), el de software.
    pub fn new(cfg: &H264Config) -> anyhow::Result<H264Encoder> {
        let force_software = std::env::var("ONDA_FORCE_SW_ENCODER").is_ok_and(|v| v == "1");
        Self::open(cfg, force_software)
    }

    /// Como [`Self::new`]; con `force_software`, directamente el de software.
    pub fn open(cfg: &H264Config, force_software: bool) -> anyhow::Result<H264Encoder> {
        if cfg.width == 0 || cfg.height == 0 || cfg.width % 2 != 0 || cfg.height % 2 != 0 {
            anyhow::bail!("tamaño de vídeo no válido: {}×{}", cfg.width, cfg.height);
        }
        startup()?;
        if !force_software {
            let gpu = crate::d3d::try_gpu().ok_or_else(|| anyhow::anyhow!("sin Direct3D 11"))?;
            let mut candidates = enumerate(MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0));
            // Primero los de la GPU que compone: los frames ya están en su memoria.
            candidates.sort_by_key(|a| adapter_luid(a).is_some_and(|l| l != gpu.luid));
            for activate in candidates {
                let name = friendly_name(&activate);
                if adapter_luid(&activate).is_some_and(|l| l != gpu.luid) {
                    log::debug!("Se omite {name}: es de otra GPU");
                    continue;
                }
                match Self::open_hardware(cfg, activate, name.clone()) {
                    Ok(encoder) => return Ok(encoder),
                    Err(e) => log::warn!("El codificador de hardware {name} no se pudo abrir: {e:#}"),
                }
            }
            log::warn!("Sin codificador H.264 de hardware utilizable: se usa el de software");
        }
        let activate = enumerate(MFT_ENUM_FLAG(MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0))
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("no hay codificador H.264 de Media Foundation"))?;
        let name = friendly_name(&activate);
        Self::open_software(cfg, activate, name)
    }

    fn open_hardware(cfg: &H264Config, activate: IMFActivate, name: String) -> anyhow::Result<H264Encoder> {
        let gpu = crate::d3d::gpu();
        // SAFETY: llamadas COM sobre objetos recién creados; los punteros de salida son locales.
        unsafe {
            let transform: IMFTransform = activate.ActivateObject()?;
            let attributes = transform.GetAttributes()?;
            if attributes.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) == 0 {
                anyhow::bail!("{name} no es asíncrono");
            }
            attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            let mut token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or_else(|| anyhow::anyhow!("sin IMFDXGIDeviceManager"))?;
            manager.ResetDevice(&gpu.device, token)?;
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
            let generator: IMFMediaEventGenerator = transform.cast()?;
            let shared = Self::setup(transform, cfg)?;
            let events = {
                let shared = shared.clone();
                let generator = SendGenerator(generator);
                std::thread::Builder::new()
                    .name("onda-mft-events".into())
                    .spawn(move || {
                        // Todo el envoltorio: capturar sólo `.0` no sería `Send`.
                        let generator = generator;
                        event_loop(&shared, &generator.0)
                    })?
            };
            let encoder = H264Encoder {
                shared,
                activate,
                input: Input::Gpu,
                hardware: true,
                name,
                cfg: cfg.clone(),
                events: Some(events),
                _manager: Some(manager),
            };
            encoder.start()?;
            log::info!("Codificador H.264 de hardware: {} ({}×{} a {} kbps)", encoder.name, cfg.width, cfg.height, cfg.bitrate_kbps);
            Ok(encoder)
        }
    }

    fn open_software(cfg: &H264Config, activate: IMFActivate, name: String) -> anyhow::Result<H264Encoder> {
        // SAFETY: como en `open_hardware`.
        let transform: IMFTransform = unsafe { activate.ActivateObject()? };
        let shared = Self::setup(transform, cfg)?;
        let encoder = H264Encoder {
            shared,
            activate,
            input: Input::Cpu,
            hardware: false,
            name,
            cfg: cfg.clone(),
            events: None,
            _manager: None,
        };
        encoder.start()?;
        log::info!("Codificador H.264 de software: {} ({}×{} a {} kbps)", encoder.name, cfg.width, cfg.height, cfg.bitrate_kbps);
        Ok(encoder)
    }

    /// Tipos de entrada y salida, y ajustes del códec.
    fn setup(transform: IMFTransform, cfg: &H264Config) -> anyhow::Result<Arc<Shared>> {
        // SAFETY: llamadas COM sobre el MFT recién activado.
        unsafe {
            let (mut input_id, mut output_id) = ([0u32], [0u32]);
            if transform.GetStreamIDs(&mut input_id, &mut output_id).is_err() {
                (input_id, output_id) = ([0], [0]);
            }
            let codec: Option<ICodecAPI> = transform.cast().ok();
            if let Some(codec) = &codec {
                configure(codec, cfg);
            }
            let output = video_type(&MFVideoFormat_H264, cfg)?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, cfg.bitrate_kbps.max(100) * 1000)?;
            let profile = match cfg.profile {
                H264ProfileLevel::Baseline => eAVEncH264VProfile_Base,
                H264ProfileLevel::Main => eAVEncH264VProfile_Main,
                H264ProfileLevel::High => eAVEncH264VProfile_High,
            };
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile.0 as u32)?;
            transform.SetOutputType(output_id[0], &output, 0)?;
            let input = video_type(&MFVideoFormat_NV12, cfg)?;
            transform.SetInputType(input_id[0], &input, 0)?;
            // Algunos MFT sólo respetan estos ajustes con los tipos ya puestos.
            if let Some(codec) = &codec {
                configure(codec, cfg);
            }
            let info = transform.GetOutputStreamInfo(output_id[0])?;
            let provides = MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32;
            let shared = Arc::new(Shared {
                transform,
                codec,
                output_id: output_id[0],
                input_id: input_id[0],
                provides_samples: info.dwFlags & provides != 0,
                output_size: info.cbSize.max(cfg.width * cfg.height * 3 / 2),
                sequence_header: Mutex::new(Vec::new()),
                mft: Mutex::new(()),
                state: Mutex::new(State {
                    credits: 0,
                    pending: VecDeque::new(),
                    in_flight: VecDeque::new(),
                    out: Vec::new(),
                    fed: 0,
                    produced: 0,
                    drained: false,
                    dead: false,
                }),
                ready: Condvar::new(),
                hung: std::sync::atomic::AtomicBool::new(false),
                stall_shutdown: std::sync::atomic::AtomicBool::new(false),
                shut: std::sync::atomic::AtomicBool::new(false),
            });
            shared.read_sequence_header();
            Ok(shared)
        }
    }

    fn start(&self) -> anyhow::Result<()> {
        let t = &self.shared.transform;
        // SAFETY: mensajes sin punteros.
        unsafe {
            t.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            t.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        Ok(())
    }

    /// Envía un frame NV12 del tamaño del codificador. `force_key` pide un keyframe en él.
    pub fn encode(&self, frame: &PixelBuffer, pts_100ns: i64, force_key: bool) -> anyhow::Result<()> {
        if (frame.width(), frame.height()) != (self.cfg.width as usize, self.cfg.height as usize) || !frame.is_planar() {
            anyhow::bail!("frame {}×{} {:?} para un codificador {}×{}", frame.width(), frame.height(), frame.format(), self.cfg.width, self.cfg.height);
        }
        let duration = 10_000_000 / i64::from(self.cfg.fps.max(1));
        // SAFETY: muestra nueva con un búfer que referencia la textura (o una copia en CPU).
        let sample = unsafe {
            let buffer = match self.input {
                Input::Gpu => MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, frame.texture(), 0, false)?,
                Input::Cpu => cpu_buffer(frame)?,
            };
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts_100ns)?;
            sample.SetSampleDuration(duration)?;
            sample
        };
        let shared = &self.shared;
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.dead {
            anyhow::bail!("el codificador {} se ha detenido", self.name);
        }
        match self.input {
            Input::Gpu => {
                // Si el chip va por detrás, se espera a que devuelva alguno (como
                // VideoToolbox); si no devuelve nada en un rato, está colgado.
                let deadline = Instant::now() + FULL_WAIT;
                while state.in_flight.len() >= MAX_IN_FLIGHT && !state.dead {
                    let now = Instant::now();
                    if now >= deadline {
                        anyhow::bail!("el codificador {} no devuelve frames ({} dentro)", self.name, state.in_flight.len());
                    }
                    state = shared.ready.wait_timeout(state, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
                }
                if state.dead {
                    anyhow::bail!("el codificador {} se ha detenido", self.name);
                }
                state.in_flight.push_back((pts_100ns, frame.clone()));
                state.pending.push_back((sample, force_key));
                // Si el hilo de eventos está dentro del MFT, entregará él los
                // pendientes al salir: el compositor no espera al chip.
                match shared.mft.try_lock() {
                    Ok(_mft) => shared.feed(&mut state),
                    Err(std::sync::TryLockError::Poisoned(e)) => {
                        let _mft = e.into_inner();
                        shared.feed(&mut state)
                    }
                    Err(std::sync::TryLockError::WouldBlock) => Ok(()),
                }
            }
            Input::Cpu => {
                shared.process_input(&mut state, &sample, force_key)?;
                shared.collect_sync(&mut state)
            }
        }
    }

    /// Los frames codificados desde la última llamada (sin esperar).
    pub fn poll(&self) -> Vec<EncodedFrame> {
        std::mem::take(&mut self.shared.state.lock().unwrap_or_else(|e| e.into_inner()).out)
    }

    /// Como [`Self::poll`], esperando hasta `timeout` a que haya alguno.
    pub fn wait(&self, timeout: Duration) -> Vec<EncodedFrame> {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let (mut state, _) = self
            .shared
            .ready
            .wait_timeout_while(state, timeout, |s| s.out.is_empty() && !s.dead)
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut state.out)
    }

    /// Codifica lo que queda dentro del MFT (al cerrar o antes de una prueba).
    pub fn flush(&self) {
        let shared = &self.shared;
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        match self.input {
            Input::Gpu => {
                // Los pendientes entran conforme el MFT los pide; después se vacía.
                let deadline = Instant::now() + DRAIN_TIMEOUT;
                while !state.pending.is_empty() && !state.dead && Instant::now() < deadline {
                    state = shared.ready.wait_timeout(state, Duration::from_millis(5)).unwrap_or_else(|e| e.into_inner()).0;
                }
                state.drained = false;
                drop(state);
                let drain = {
                    let _mft = shared.mft.lock().unwrap_or_else(|e| e.into_inner());
                    // SAFETY: mensaje sin punteros.
                    unsafe { shared.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }
                };
                if drain.is_err() {
                    return;
                }
                let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                let (mut state, timeout) = shared
                    .ready
                    .wait_timeout_while(state, DRAIN_TIMEOUT, |s| !s.drained && !s.dead)
                    .unwrap_or_else(|e| e.into_inner());
                if timeout.timed_out() {
                    log::warn!("El codificador {} no terminó de vaciarse", self.name);
                }
                state.in_flight.clear();
            }
            Input::Cpu => {
                // SAFETY: mensaje sin punteros.
                if unsafe { shared.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }.is_ok() {
                    let _ = shared.collect_sync(&mut state);
                }
            }
        }
    }

    /// Cambia el bitrate sin reiniciar el codificador.
    pub fn set_bitrate(&self, kbps: u32) -> bool {
        let Some(codec) = &self.shared.codec else { return false };
        // SAFETY: GUID y VARIANT válidos durante la llamada.
        unsafe { codec.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &variant_u32(kbps.max(100) * 1000)) }.is_ok()
    }

    pub fn is_hardware(&self) -> bool {
        self.hardware
    }

    /// Nombre del MFT (p. ej. "AMDh264Encoder").
    pub fn name(&self) -> String {
        self.name.clone()
    }

    /// Frames entregados al MFT que todavía no han salido.
    pub fn in_flight(&self) -> u64 {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.fed.saturating_sub(state.produced)
    }

    /// Pruebas: deja de atender al MFT, que se queda sin pedir ni devolver frames.
    #[cfg(feature = "test-hooks")]
    pub fn hang_for_tests(&self) {
        self.shared.hung.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Pruebas: el apagado del MFT no vuelve en 10 s (driver trabado).
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn stall_shutdown_for_tests(&self) {
        self.shared.stall_shutdown.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// ¿Se ha detenido el MFT (apagado, dispositivo perdido)? Ya no codificará más.
    pub fn is_dead(&self) -> bool {
        self.shared.state.lock().unwrap_or_else(|e| e.into_inner()).dead
    }

    /// Apaga el MFT: los envíos siguientes fallan. Una sola vez, y sin esperar
    /// más de `SHUTDOWN_TIMEOUT`: un driver trabado no contesta al apagado y
    /// dejaría colgado a quien lo pide (la recuperación, el cierre del directo).
    pub fn shutdown(&self) {
        use std::sync::atomic::Ordering;
        if !self.shared.shut.swap(true, Ordering::AcqRel) {
            let work = ShutdownWork { shared: self.shared.clone(), activate: self.activate.clone() };
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let spawned = std::thread::Builder::new().name("onda-mft-shutdown".into()).spawn(move || {
                work.run();
                let _ = done_tx.send(());
            });
            match spawned {
                Ok(_) => {
                    if done_rx.recv_timeout(SHUTDOWN_TIMEOUT).is_err() {
                        log::warn!("El codificador {} no se apagó a tiempo: se abandona", self.name);
                    }
                }
                Err(e) => log::warn!("No se pudo apagar el codificador {}: {e}", self.name),
            }
        }
        self.shared.state.lock().unwrap_or_else(|e| e.into_inner()).dead = true;
        self.shared.ready.notify_all();
    }
}

/// Lo que tarda como mucho `shutdown` en volver; el apagado sigue después solo.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

/// El apagado del MFT, para su hilo.
struct ShutdownWork {
    shared: Arc<Shared>,
    activate: IMFActivate,
}
// SAFETY: objetos MTA de apartamento libre (ver `Shared`).
unsafe impl Send for ShutdownWork {}

impl ShutdownWork {
    fn run(self) {
        if self.shared.stall_shutdown.load(std::sync::atomic::Ordering::Relaxed) {
            std::thread::sleep(Duration::from_secs(10));
        }
        let t = &self.shared.transform;
        // SAFETY: mensajes sin punteros; tras apagar el MFT, `GetEvent` devuelve
        // error y el hilo de eventos termina.
        unsafe {
            let _ = t.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = t.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(shutdown) = t.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
            let _ = self.activate.ShutdownObject();
        }
    }
}

impl Drop for H264Encoder {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(events) = self.events.take() {
            let deadline = Instant::now() + Duration::from_millis(500);
            while !events.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            if events.is_finished() {
                let _ = events.join();
            } else {
                log::warn!("El hilo de eventos de {} no terminó: se abandona", self.name);
            }
        }
    }
}

/// Copia el NV12 de la GPU a un búfer de memoria (MFT de software).
fn cpu_buffer(frame: &PixelBuffer) -> anyhow::Result<IMFMediaBuffer> {
    let (y, uv) = frame.read_nv12().ok_or_else(|| anyhow::anyhow!("no se pudo leer el frame"))?;
    let len = (y.len() + uv.len()) as u32;
    // SAFETY: el búfer tiene `len` bytes reservados; se escriben dentro de Lock/Unlock.
    unsafe {
        let buffer = MFCreateMemoryBuffer(len)?;
        let mut data = std::ptr::null_mut();
        buffer.Lock(&mut data, None, None)?;
        std::ptr::copy_nonoverlapping(y.as_ptr(), data, y.len());
        std::ptr::copy_nonoverlapping(uv.as_ptr(), data.add(y.len()), uv.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(len)?;
        Ok(buffer)
    }
}

/// El generador de eventos del MFT, para su hilo.
struct SendGenerator(IMFMediaEventGenerator);
// SAFETY: objeto MTA de apartamento libre (ver `Shared`).
unsafe impl Send for SendGenerator {}

/// Atiende los eventos de un MFT asíncrono hasta que se apaga.
fn event_loop(shared: &Shared, generator: &IMFMediaEventGenerator) {
    loop {
        // SAFETY: espera bloqueante del siguiente evento del MFT.
        let event = match unsafe { generator.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) } {
            Ok(event) => event,
            Err(e) => {
                log::debug!("Fin de los eventos del codificador: {e}");
                break;
            }
        };
        // SAFETY: lectura del tipo de un evento válido.
        let Ok(kind) = (unsafe { event.GetType() }) else { continue };
        if shared.hung.load(std::sync::atomic::Ordering::Relaxed) {
            continue;
        }
        let mft = shared.mft.lock().unwrap_or_else(|e| e.into_inner());
        #[allow(non_upper_case_globals)]
        let fetched = match MF_EVENT_TYPE(kind as i32) {
            // Sin el estado tomado: puede tardar y `encode` no debe esperarla.
            METransformHaveOutput => Some(shared.fetch_output()),
            _ => None,
        };
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        #[allow(non_upper_case_globals)]
        let result = match MF_EVENT_TYPE(kind as i32) {
            METransformNeedInput => {
                state.credits += 1;
                Ok(())
            }
            METransformDrainComplete => {
                state.drained = true;
                Ok(())
            }
            _ => match fetched {
                Some(Ok(Fetched::Frame(frame))) => {
                    shared.apply_output(&mut state, frame);
                    Ok(())
                }
                Some(Err(e)) => Err(e),
                _ => Ok(()),
            },
        };
        // Los que `encode` dejó pendientes mientras el MFT estaba ocupado.
        let result = result.and_then(|()| shared.feed(&mut state));
        if let Err(e) = result {
            log::warn!("Error del codificador: {e:#}");
        }
        drop(state);
        drop(mft);
        shared.ready.notify_all();
    }
    shared.state.lock().unwrap_or_else(|e| e.into_inner()).dead = true;
    shared.ready.notify_all();
}

impl Shared {
    /// Entrega frames pendientes mientras el MFT los pida.
    fn feed(&self, state: &mut State) -> anyhow::Result<()> {
        while state.credits > 0 {
            let Some((sample, force_key)) = state.pending.pop_front() else { break };
            state.credits -= 1;
            self.process_input(state, &sample, force_key)?;
        }
        Ok(())
    }

    fn process_input(&self, state: &mut State, sample: &IMFSample, force_key: bool) -> anyhow::Result<()> {
        if force_key && let Some(codec) = &self.codec {
            // SAFETY: GUID y VARIANT válidos durante la llamada.
            if let Err(e) = unsafe { codec.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &variant_u32(1)) } {
                log::debug!("El codificador no acepta keyframes forzados: {e}");
            }
        }
        // SAFETY: muestra válida.
        unsafe { self.transform.ProcessInput(self.input_id, sample, 0)? };
        state.fed += 1;
        Ok(())
    }

    /// Saca las salidas de un MFT síncrono hasta que pide más entrada.
    fn collect_sync(&self, state: &mut State) -> anyhow::Result<()> {
        while self.process_output(state)? {}
        self.ready.notify_all();
        Ok(())
    }

    /// Una llamada a `ProcessOutput` (MFT síncrono, con el estado tomado).
    /// `false` si no había salida.
    fn process_output(&self, state: &mut State) -> anyhow::Result<bool> {
        Ok(match self.fetch_output()? {
            Fetched::NeedMoreInput => false,
            Fetched::Nothing => true,
            Fetched::Frame(frame) => {
                self.apply_output(state, frame);
                true
            }
        })
    }

    /// Anota un frame que ha salido del MFT.
    fn apply_output(&self, state: &mut State, frame: EncodedFrame) {
        state.produced += 1;
        // Las texturas de los frames anteriores a este ya no las lee nadie.
        while state.in_flight.front().is_some_and(|(pts, _)| *pts <= frame.pts_100ns) {
            state.in_flight.pop_front();
        }
        state.out.push(frame);
    }

    /// Una llamada a `ProcessOutput`, sin tocar el estado.
    fn fetch_output(&self) -> anyhow::Result<Fetched> {
        // SAFETY: el búfer de salida es local; la muestra que deja el MFT se toma
        // (ManuallyDrop) y se libera al salir.
        unsafe {
            let sample = if self.provides_samples {
                None
            } else {
                let sample = MFCreateSample()?;
                sample.AddBuffer(&MFCreateMemoryBuffer(self.output_size)?)?;
                Some(sample)
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: self.output_id,
                pSample: ManuallyDrop::new(sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let result = self.transform.ProcessOutput(0, &mut buffers, &mut status);
            let sample = ManuallyDrop::take(&mut buffers[0].pSample);
            drop(ManuallyDrop::take(&mut buffers[0].pEvents));
            match result {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(Fetched::NeedMoreInput),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // El MFT propone un tipo de salida nuevo: se acepta tal cual.
                    let output = self.transform.GetOutputAvailableType(self.output_id, 0)?;
                    self.transform.SetOutputType(self.output_id, &output, 0)?;
                    self.read_sequence_header();
                    return Ok(Fetched::Nothing);
                }
                Err(e) => return Err(e.into()),
            }
            let Some(sample) = sample else { return Ok(Fetched::Nothing) };
            Ok(Fetched::Frame(self.encoded(&sample)?))
        }
    }

    fn encoded(&self, sample: &IMFSample) -> anyhow::Result<EncodedFrame> {
        // SAFETY: lectura de una muestra de salida válida dentro de Lock/Unlock.
        unsafe {
            let buffer = sample.ConvertToContiguousBuffer()?;
            let mut data = std::ptr::null_mut();
            let mut len = 0u32;
            buffer.Lock(&mut data, None, Some(&mut len))?;
            let mut annexb = std::slice::from_raw_parts(data, len as usize).to_vec();
            buffer.Unlock()?;
            let pts_100ns = sample.GetSampleTime().unwrap_or(0);
            let dts_100ns = sample.GetUINT64(&MFSampleExtension_DecodeTimestamp).map_or(pts_100ns, |d| d as i64);
            let keyframe = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            if keyframe && !has_parameter_sets(&annexb) {
                let header = self.sequence_header.lock().unwrap_or_else(|e| e.into_inner());
                if !header.is_empty() {
                    annexb.splice(0..0, header.iter().copied());
                }
            }
            Ok(EncodedFrame { annexb, keyframe, pts_100ns, dts_100ns })
        }
    }

    /// Guarda la SPS/PPS que publica el tipo de salida.
    fn read_sequence_header(&self) {
        // SAFETY: lectura de un blob con un búfer del tamaño que indica el MFT.
        let header = unsafe {
            self.transform.GetOutputCurrentType(self.output_id).ok().and_then(|mt| {
                let size = mt.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).ok()?;
                let mut blob = vec![0u8; size as usize];
                mt.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None).ok()?;
                Some(blob)
            })
        };
        if let Some(header) = header {
            *self.sequence_header.lock().unwrap_or_else(|e| e.into_inner()) = header;
        }
    }
}

/// ¿Lleva SPS (7) y PPS (8)?
fn has_parameter_sets(annexb: &[u8]) -> bool {
    let (mut sps, mut pps) = (false, false);
    for w in annexb.windows(4) {
        if w[0] == 0 && w[1] == 0 && w[2] == 1 {
            match w[3] & 0x1F {
                7 => sps = true,
                8 => pps = true,
                _ => {}
            }
        }
    }
    sps && pps
}

/// Lo que Media Foundation ve en un MP4 (para verificar grabaciones).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mp4Probe {
    pub duration_ms: u64,
    pub video_frames: u64,
    pub width: u32,
    pub height: u32,
    pub has_audio: bool,
}

/// Abre `path` con el lector de fuentes de Media Foundation y cuenta sus frames de vídeo.
pub fn probe_mp4(path: &std::path::Path) -> anyhow::Result<Mp4Probe> {
    use anyhow::Context;
    startup()?;
    let probe = || -> anyhow::Result<Mp4Probe> {
        let url = windows::core::HSTRING::from(path.as_os_str());
        // SAFETY: llamadas COM con argumentos válidos; el lector vive en este hilo (MTA).
        unsafe {
            let reader = MFCreateSourceReaderFromURL(&url, None)?;
            let source = MF_SOURCE_READER_MEDIASOURCE.0 as u32;
            let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            let audio = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
            let duration = reader.GetPresentationAttribute(source, &MF_PD_DURATION)?;
            let duration_100ns = duration.Anonymous.Anonymous.Anonymous.uhVal;
            let has_audio = reader.GetCurrentMediaType(audio).is_ok();
            let kind = reader.GetCurrentMediaType(video).context("sin pista de vídeo")?;
            let size = kind.GetUINT64(&MF_MT_FRAME_SIZE)?;
            // Solo el vídeo, comprimido: contar muestras no necesita decodificar.
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            reader.SetStreamSelection(video, true)?;
            let mut video_frames = 0u64;
            loop {
                let mut flags = 0u32;
                let mut sample = None;
                reader.ReadSample(video, 0, None, Some(&mut flags), None, Some(&mut sample))?;
                if sample.is_some() {
                    video_frames += 1;
                }
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                    break;
                }
            }
            Ok(Mp4Probe {
                duration_ms: duration_100ns / 10_000,
                video_frames,
                width: (size >> 32) as u32,
                height: size as u32,
                has_audio,
            })
        }
    };
    probe().with_context(|| format!("no se pudo leer {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cv::{BufferPool, ColorMatrix, PixelFormat};

    /// Tipos de NAL de un flujo Annex B.
    fn nal_types(annexb: &[u8]) -> Vec<u8> {
        let mut types = Vec::new();
        let mut i = 0;
        while i + 3 < annexb.len() {
            if annexb[i] == 0 && annexb[i + 1] == 0 && annexb[i + 2] == 1 {
                types.push(annexb[i + 3] & 0x1F);
                i += 3;
            } else {
                i += 1;
            }
        }
        types
    }

    /// Codifica `count` frames NV12 (con algo de movimiento) y devuelve la salida completa.
    fn encode_frames(encoder: &H264Encoder, cfg: &H264Config, count: i64) -> Vec<EncodedFrame> {
        let pool = BufferPool::new(cfg.width, cfg.height, PixelFormat::Nv12Video, ColorMatrix::Bt709).unwrap();
        let composer = crate::compose::composer().unwrap();
        let mut out = Vec::new();
        for i in 0..count {
            let frame = pool.next().unwrap();
            let shade = (i as f32 / count as f32).clamp(0.0, 1.0);
            assert!(composer.draw(&frame, [shade, 0.5, 1.0 - shade], &[]));
            let pts = i * 10_000_000 / i64::from(cfg.fps);
            encoder.encode(&frame, pts, false).unwrap();
            // Al ritmo del directo: el siguiente frame llega cuando ha salido éste.
            out.extend(encoder.wait(Duration::from_millis(200)));
        }
        encoder.flush();
        out.extend(encoder.poll());
        out
    }

    #[test]
    #[ignore = "hw"]
    fn hardware_encoder_keeps_up_with_1080p60() {
        let cfg = H264Config { width: 1920, height: 1080, fps: 60, bitrate_kbps: 29000, gop_frames: 120, profile: H264ProfileLevel::High, rate: H264Rate::Quality(84) };
        let encoder = H264Encoder::new(&cfg).unwrap();
        assert!(encoder.is_hardware(), "{}", encoder.name());
        let pool = BufferPool::new(cfg.width, cfg.height, PixelFormat::Nv12Video, ColorMatrix::Bt709).unwrap();
        let composer = crate::compose::composer().unwrap();
        let start = Instant::now();
        let mut calls = Vec::new();
        let mut out = 0usize;
        for i in 0..300i64 {
            let due = start + Duration::from_nanos(i as u64 * 1_000_000_000 / 60);
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
            let frame = pool.next().unwrap();
            assert!(composer.draw(&frame, [(i % 60) as f32 / 60.0, 0.5, 0.5], &[]));
            let called = Instant::now();
            encoder.encode(&frame, i * 10_000_000 / 60, false).unwrap();
            calls.push(called.elapsed());
            out += encoder.poll().len();
        }
        encoder.flush();
        out += encoder.poll().len();
        calls.sort();
        let p95 = calls[calls.len() * 95 / 100];
        println!("{}: p95 encode {:?}, máx {:?}, salida {out}, {:?}", encoder.name(), p95, calls.last().unwrap(), start.elapsed());
        assert_eq!(out, 300);
        assert!(p95 < Duration::from_millis(4), "p95 de encode() {p95:?}");
    }

    #[test]
    fn dropping_an_encoder_whose_driver_never_shuts_down_does_not_hang() {
        let cfg = H264Config { width: 320, height: 180, fps: 30, bitrate_kbps: 400, gop_frames: 30, ..Default::default() };
        let encoder = H264Encoder::open(&cfg, true).unwrap();
        encoder.stall_shutdown_for_tests();
        let start = Instant::now();
        encoder.shutdown();
        assert!(encoder.is_dead());
        drop(encoder);
        assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
    }

    #[test]
    #[ignore = "hw"]
    fn encodes_720p_hardware() {
        let cfg = H264Config { width: 1280, height: 720, fps: 30, bitrate_kbps: 3000, gop_frames: 30, ..Default::default() };
        let encoder = H264Encoder::new(&cfg).unwrap();
        assert!(encoder.is_hardware(), "{}", encoder.name());
        let frames = encode_frames(&encoder, &cfg, 60);
        assert_eq!(frames.len(), 60, "{}", encoder.name());
        assert!(frames[0].keyframe);
        let types = nal_types(&frames[0].annexb);
        assert!(types.contains(&7) && types.contains(&8), "{types:?}");
        let keys = frames.iter().filter(|f| f.keyframe).count();
        assert_eq!(keys, 2, "{}", encoder.name());
        assert!(frames.windows(2).all(|w| w[0].dts_100ns < w[1].dts_100ns));
    }

    #[test]
    #[ignore = "hw"]
    fn encoder_falls_back_to_software() {
        // `ONDA_FORCE_SW_ENCODER=1` llega a `open(.., true)`; cambiar la variable de
        // entorno aquí afectaría a las pruebas que corren en paralelo.
        let cfg = H264Config { width: 640, height: 360, fps: 30, bitrate_kbps: 1000, gop_frames: 30, ..Default::default() };
        let encoder = H264Encoder::open(&cfg, true).unwrap();
        assert!(!encoder.is_hardware());
        let frames = encode_frames(&encoder, &cfg, 30);
        assert!(!frames.is_empty() && frames[0].keyframe, "{}", encoder.name());
        let types = nal_types(&frames[0].annexb);
        assert!(types.contains(&7) && types.contains(&8), "{types:?}");
    }

    #[test]
    #[ignore = "hw"]
    fn forced_keyframe_lands_on_the_requested_frame() {
        let cfg = H264Config { width: 640, height: 360, fps: 30, bitrate_kbps: 1000, gop_frames: 300, ..Default::default() };
        let encoder = H264Encoder::new(&cfg).unwrap();
        let pool = BufferPool::new(cfg.width, cfg.height, PixelFormat::Nv12Video, ColorMatrix::Bt709).unwrap();
        let mut out = Vec::new();
        for i in 0..20i64 {
            let frame = pool.next().unwrap();
            encoder.encode(&frame, i * 333_333, i == 10).unwrap();
            out.extend(encoder.wait(Duration::from_millis(200)));
        }
        encoder.flush();
        out.extend(encoder.poll());
        let keys: Vec<i64> = out.iter().filter(|f| f.keyframe).map(|f| f.pts_100ns / 333_333).collect();
        assert_eq!(keys, [0, 10], "{}", encoder.name());
    }

    #[test]
    fn probe_mp4_fails_on_a_missing_file() {
        let missing = std::env::temp_dir().join("onda-no-existe-7f3a.mp4");
        let err = probe_mp4(&missing).unwrap_err();
        assert!(format!("{err:#}").contains("onda-no-existe-7f3a.mp4"), "{err:#}");
    }
}
