//! Captura de audio con WASAPI: micrófonos y lo que suena en el equipo (loopback).
//!
//! Modo compartido y por eventos. Cada paquete llega a `on_block` como muestras
//! f32 intercaladas, con el instante en que se capturó su primera muestra.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// Un dispositivo de entrada (micrófono).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// Qué se captura.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioTarget {
    /// Un micrófono; `None` = el predeterminado (y se sigue si cambia).
    Input(Option<String>),
    /// Lo que suena en el equipo, sin el audio de Onda cuando el sistema lo permite.
    Loopback,
}

/// Un paquete capturado.
pub struct AudioBlock<'a> {
    /// Muestras intercaladas.
    pub samples: &'a [f32],
    pub channels: u16,
    pub rate: u32,
    /// Cuándo se capturó la primera muestra.
    pub time: Instant,
}

/// Formato de las muestras que entrega el dispositivo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleFormat {
    I16,
    /// 24 bits útiles en contenedores de 32 (alineados a la izquierda).
    I24In32,
    F32,
}

pub type BlockSink = Arc<dyn Fn(&AudioBlock) + Send + Sync>;

/// Convierte muestras crudas (little endian) a f32 intercaladas en `out`.
pub fn to_f32_interleaved(raw: &[u8], format: &SampleFormat, out: &mut Vec<f32>) {
    out.clear();
    match format {
        SampleFormat::I16 => {
            out.extend(raw.chunks_exact(2).map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32_768.0));
        }
        SampleFormat::I24In32 => {
            out.extend(
                raw.chunks_exact(4).map(|b| (i32::from_le_bytes([b[0], b[1], b[2], b[3]]) >> 8) as f32 / 8_388_608.0),
            );
        }
        SampleFormat::F32 => {
            out.extend(raw.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])));
        }
    }
}

/// Micrófonos conectados.
pub fn list_inputs() -> Vec<AudioDevice> {
    com::list_inputs().unwrap_or_else(|e| {
        log::warn!("No se pudieron listar los micrófonos: {e:#}");
        Vec::new()
    })
}

/// El micrófono predeterminado.
pub fn default_input() -> Option<AudioDevice> {
    com::default_input().ok()
}

/// Una captura en marcha. Se detiene con [`AudioStream::stop`] o al soltarla.
pub struct AudioStream {
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    device_id: String,
}

impl AudioStream {
    pub fn start(target: AudioTarget, on_block: BlockSink) -> anyhow::Result<AudioStream> {
        let stop = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let (opened_tx, opened_rx) = std::sync::mpsc::sync_channel(1);
        let (stop2, failed2) = (stop.clone(), failed.clone());
        let thread = std::thread::Builder::new().name("onda-wasapi".into()).spawn(move || {
            crate::process::set_thread_qos(crate::process::ThreadQos::Audio);
            let session = match com::Session::open(&target) {
                Ok(session) => session,
                Err(e) => {
                    let _ = opened_tx.send(Err(e));
                    return;
                }
            };
            let _ = opened_tx.send(Ok(session.device_id.clone()));
            if let Err(e) = session.run(&stop2, &on_block) {
                log::warn!("La captura de audio {target:?} se detuvo: {e:#}");
                failed2.store(true, Ordering::Relaxed);
            }
        })?;
        match opened_rx.recv() {
            Ok(Ok(device_id)) => Ok(AudioStream { stop, failed, thread: Some(thread), device_id }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => anyhow::bail!("el hilo de audio terminó sin abrir el dispositivo"),
        }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    /// El dispositivo desapareció o la captura falló: hay que abrirla de nuevo.
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed) || self.thread.as_ref().is_some_and(|t| t.is_finished())
    }

    /// Id del dispositivo abierto (vacío en el loopback por proceso).
    pub fn device_id(&self) -> &str {
        &self.device_id
    }
}

impl Drop for AudioStream {
    fn drop(&mut self) {
        self.stop();
    }
}

mod com {
    use super::*;
    use anyhow::Context;
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::Media::Audio::*;
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::Win32::System::Com::{
        BLOB, CLSCTX_ALL, CoCreateInstance, CoIncrementMTAUsage, CoTaskMemFree, STGM_READ,
    };
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    use windows::Win32::System::Variant::VT_BLOB;
    use windows::core::{HSTRING, Interface, PWSTR, implement};

    /// El MTA del proceso, una vez: los hilos de captura viven en él.
    fn mta() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            // SAFETY: sin argumentos; se deja el MTA vivo hasta el final del proceso.
            if let Err(e) = unsafe { CoIncrementMTAUsage() } {
                log::warn!("CoIncrementMTAUsage: {e}");
            }
        });
    }

    fn enumerator() -> anyhow::Result<IMMDeviceEnumerator> {
        mta();
        // SAFETY: CLSID e interfaz de MMDevice.
        Ok(unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? })
    }

    /// Copia y libera una cadena que reservó COM.
    unsafe fn take_string(text: PWSTR) -> String {
        // SAFETY: cadena terminada en NUL que se libera una vez leída.
        unsafe {
            let out = text.to_string().unwrap_or_default();
            CoTaskMemFree(Some(text.0 as *const _));
            out
        }
    }

    fn device_id(device: &IMMDevice) -> anyhow::Result<String> {
        // SAFETY: el id lo reserva el dispositivo y lo libera `take_string`.
        Ok(unsafe { take_string(device.GetId()?) })
    }

    fn friendly_name(device: &IMMDevice) -> Option<String> {
        // SAFETY: la propiedad es una cadena (VT_LPWSTR); el Drop de PROPVARIANT
        // la suelta con PropVariantClear.
        unsafe {
            let store = device.OpenPropertyStore(STGM_READ).ok()?;
            let value = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
            value.Anonymous.Anonymous.Anonymous.pwszVal.to_string().ok()
        }
    }

    fn default_device(flow: EDataFlow) -> anyhow::Result<IMMDevice> {
        // SAFETY: llamada COM sobre un enumerador válido.
        Ok(unsafe { enumerator()?.GetDefaultAudioEndpoint(flow, eConsole)? })
    }

    pub fn default_input() -> anyhow::Result<AudioDevice> {
        let device = default_device(eCapture)?;
        let id = device_id(&device)?;
        Ok(AudioDevice { name: friendly_name(&device).unwrap_or_else(|| id.clone()), id, is_default: true })
    }

    pub fn list_inputs() -> anyhow::Result<Vec<AudioDevice>> {
        let default = default_input().ok().map(|d| d.id);
        // SAFETY: llamadas COM sobre objetos válidos; índices dentro de GetCount.
        unsafe {
            let devices = enumerator()?.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
            let mut out = Vec::new();
            for i in 0..devices.GetCount()? {
                let device = devices.Item(i)?;
                let id = device_id(&device)?;
                let name = friendly_name(&device).unwrap_or_else(|| id.clone());
                out.push(AudioDevice { is_default: default.as_deref() == Some(id.as_str()), id, name });
            }
            Ok(out)
        }
    }

    /// Formato de captura: cuántos canales, a qué frecuencia y cómo vienen las muestras.
    struct Format {
        channels: u16,
        rate: u32,
        sample: SampleFormat,
        block_align: usize,
    }

    /// Lee un WAVEFORMATEX(TENSIBLE).
    unsafe fn read_format(format: *const WAVEFORMATEX) -> anyhow::Result<Format> {
        // SAFETY: `format` apunta a un WAVEFORMATEX válido; si es EXTENSIBLE, a uno extendido.
        unsafe {
            let wf = std::ptr::read_unaligned(format);
            let float = match u32::from(wf.wFormatTag) {
                FORMAT_IEEE_FLOAT => true,
                FORMAT_PCM => false,
                FORMAT_EXTENSIBLE => {
                    let ext = std::ptr::read_unaligned(format as *const WAVEFORMATEXTENSIBLE);
                    // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT = 3, PCM = 1 (mismo resto de GUID).
                    ext.SubFormat.data1 == 3
                }
                tag => anyhow::bail!("formato de audio {tag:#x} no soportado"),
            };
            let sample = match (float, wf.wBitsPerSample) {
                (true, 32) => SampleFormat::F32,
                (false, 16) => SampleFormat::I16,
                (false, 32) => SampleFormat::I24In32,
                (f, bits) => anyhow::bail!("muestras de {bits} bits (float: {f}) no soportadas"),
            };
            Ok(Format { channels: wf.nChannels, rate: wf.nSamplesPerSec, sample, block_align: usize::from(wf.nBlockAlign) })
        }
    }

    // Etiquetas de WAVEFORMATEX (mmreg.h).
    const FORMAT_PCM: u32 = 1;
    const FORMAT_IEEE_FLOAT: u32 = 3;
    const FORMAT_EXTENSIBLE: u32 = 0xFFFE;

    /// Un cliente WASAPI abierto y en marcha.
    pub struct Session {
        pub device_id: String,
        client: IAudioClient,
        capture: IAudioCaptureClient,
        event: HANDLE,
        format: Format,
    }

    // SAFETY: se crea y se usa en el mismo hilo de captura (MTA).
    unsafe impl Send for Session {}

    impl Drop for Session {
        fn drop(&mut self) {
            // SAFETY: cliente válido; el evento lo creó `open` y sólo se cierra aquí.
            unsafe {
                let _ = self.client.Stop();
                let _ = CloseHandle(self.event);
            }
        }
    }

    impl Session {
        pub fn open(target: &AudioTarget) -> anyhow::Result<Session> {
            mta();
            match target {
                AudioTarget::Input(id) => {
                    let device = match id {
                        // SAFETY: id de endpoint como cadena.
                        Some(id) => unsafe { enumerator()?.GetDevice(&HSTRING::from(id.as_str()))? },
                        None => default_device(eCapture)?,
                    };
                    Self::open_device(&device, 0)
                }
                AudioTarget::Loopback => match process_loopback_client() {
                    Ok(client) => {
                        log::info!("Audio del sistema sin el de Onda (loopback por proceso)");
                        Self::start(client, String::new(), Some(stereo_f32()), AUDCLNT_STREAMFLAGS_LOOPBACK)
                    }
                    Err(e) => {
                        log::info!("Loopback por proceso no disponible ({e:#}); se captura la salida entera");
                        Self::open_device(&default_device(eRender)?, AUDCLNT_STREAMFLAGS_LOOPBACK)
                    }
                },
            }
        }

        fn open_device(device: &IMMDevice, flags: u32) -> anyhow::Result<Session> {
            let id = device_id(device)?;
            // SAFETY: activación estándar de IAudioClient.
            let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None)? };
            Self::start(client, id, None, flags)
        }

        /// Inicializa `client` (con su formato de mezcla si `format` es `None`) y arranca.
        fn start(client: IAudioClient, device_id: String, format: Option<WAVEFORMATEX>, flags: u32) -> anyhow::Result<Session> {
            // SAFETY: el formato de mezcla lo reserva el cliente y se libera tras leerlo;
            // el evento y el cliente de captura viven lo que la sesión.
            unsafe {
                let mix = match format {
                    Some(_) => None,
                    None => Some(client.GetMixFormat().context("GetMixFormat")?),
                };
                let pformat: *const WAVEFORMATEX = match (&format, mix) {
                    (Some(f), _) => f,
                    (None, Some(m)) => m,
                    (None, None) => unreachable!(),
                };
                let parsed = read_format(pformat);
                let stream_flags = flags
                    | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
                // 20 ms de búfer: el evento llega cada periodo del motor de audio (~10 ms).
                let init = client.Initialize(AUDCLNT_SHAREMODE_SHARED, stream_flags, 200_000, 0, pformat, None);
                if let Some(m) = mix {
                    CoTaskMemFree(Some(m as *const _));
                }
                let format = parsed?;
                init.context("IAudioClient::Initialize")?;
                let event = CreateEventW(None, false, false, None)?;
                let session = Session { device_id, capture: client.GetService()?, client, event, format };
                session.client.SetEventHandle(session.event)?;
                session.client.Start()?;
                Ok(session)
            }
        }

        /// Entrega paquetes hasta que `stop` se active o el dispositivo falle.
        pub fn run(&self, stop: &AtomicBool, on_block: &BlockSink) -> anyhow::Result<()> {
            let mut samples = Vec::new();
            let mut frequency = 0i64;
            // SAFETY: puntero a un entero local.
            unsafe { QueryPerformanceFrequency(&mut frequency)? };
            while !stop.load(Ordering::Relaxed) {
                // SAFETY: evento válido mientras viva la sesión.
                if unsafe { WaitForSingleObject(self.event, 100) } != WAIT_OBJECT_0 {
                    continue;
                }
                loop {
                    // SAFETY: el búfer que entrega GetBuffer se lee dentro de su tamaño
                    // (frames × block_align) y se devuelve con ReleaseBuffer.
                    let (frames, time) = unsafe {
                        if self.capture.GetNextPacketSize()? == 0 {
                            break;
                        }
                        let mut data = std::ptr::null_mut();
                        let (mut frames, mut flags, mut qpc) = (0u32, 0u32, 0u64);
                        self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
                        let len = frames as usize * self.format.block_align;
                        if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                            samples.clear();
                            samples.resize(frames as usize * usize::from(self.format.channels), 0.0);
                        } else {
                            to_f32_interleaved(std::slice::from_raw_parts(data, len), &self.format.sample, &mut samples);
                        }
                        self.capture.ReleaseBuffer(frames)?;
                        (frames, captured_at(qpc, frequency))
                    };
                    if frames > 0 {
                        on_block(&AudioBlock { samples: &samples, channels: self.format.channels, rate: self.format.rate, time });
                    }
                }
            }
            Ok(())
        }
    }

    /// Instante de una posición QPC de WASAPI (en unidades de 100 ns).
    fn captured_at(qpc_100ns: u64, frequency: i64) -> Instant {
        let now = Instant::now();
        let mut counter = 0i64;
        // SAFETY: puntero a un entero local.
        if qpc_100ns == 0 || frequency <= 0 || unsafe { QueryPerformanceCounter(&mut counter) }.is_err() {
            return now;
        }
        let now_100ns = (counter as i128 * 10_000_000 / frequency as i128) as i64;
        let age = now_100ns - qpc_100ns as i64;
        if !(0..10_000_000).contains(&age) {
            return now;
        }
        now.checked_sub(std::time::Duration::from_nanos(age as u64 * 100)).unwrap_or(now)
    }

    /// 48 kHz estéreo float: el loopback por proceso no tiene formato de mezcla propio.
    fn stereo_f32() -> WAVEFORMATEX {
        WAVEFORMATEX {
            wFormatTag: FORMAT_IEEE_FLOAT as u16,
            nChannels: 2,
            nSamplesPerSec: 48_000,
            nAvgBytesPerSec: 48_000 * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        }
    }

    /// Recibe el resultado de ActivateAudioInterfaceAsync.
    #[implement(IActivateAudioInterfaceCompletionHandler)]
    struct Activated(std::sync::mpsc::SyncSender<()>);

    impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
        fn ActivateCompleted(&self, _operation: windows_core::Ref<IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
            let _ = self.0.send(());
            Ok(())
        }
    }

    /// Cliente de loopback de todo el sistema salvo el árbol de procesos de Onda
    /// (Windows 10 2004 o posterior).
    fn process_loopback_client() -> anyhow::Result<IAudioClient> {
        let params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: std::process::id(),
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
                },
            },
        };
        // El Drop de PROPVARIANT llama a PropVariantClear, que liberaría el blob con
        // CoTaskMemFree, y el blob es `params`, en la pila: no se suelta nunca.
        let mut variant = std::mem::ManuallyDrop::new(PROPVARIANT::default());
        // SAFETY: PROPVARIANT VT_BLOB que apunta a `params`, vivo durante la activación.
        unsafe {
            let inner = &mut variant.Anonymous.Anonymous;
            inner.vt = VT_BLOB;
            inner.Anonymous.blob = BLOB {
                cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                pBlobData: &params as *const _ as *mut u8,
            };
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            let handler: IActivateAudioInterfaceCompletionHandler = Activated(tx).into();
            let operation = ActivateAudioInterfaceAsync(
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                &IAudioClient::IID,
                Some(&*variant),
                &handler,
            )?;
            rx.recv_timeout(std::time::Duration::from_secs(5)).context("la activación no terminó")?;
            let mut result = windows::core::HRESULT(0);
            let mut activated = None;
            operation.GetActivateResult(&mut result, &mut activated)?;
            result.ok()?;
            Ok(activated.context("sin interfaz activada")?.cast()?)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;

    #[test]
    fn wasapi_block_conversion_i16_mono() {
        let mut out = Vec::new();
        to_f32_interleaved(&[0x00, 0x40, 0x00, 0xC0], &SampleFormat::I16, &mut out);
        assert_eq!(out, [0.5, -0.5]);
    }

    #[test]
    fn wasapi_block_conversion_i24() {
        let mut out = Vec::new();
        to_f32_interleaved(&0x0040_0000_i32.wrapping_shl(8).to_le_bytes(), &SampleFormat::I24In32, &mut out);
        assert_eq!(out.len(), 1);
        assert!((out[0] - 0.5).abs() < 1e-6, "{out:?}");
    }

    #[test]
    fn wasapi_block_conversion_f32() {
        let mut out = vec![9.0];
        let raw: Vec<u8> = [0.25f32, -1.0].iter().flat_map(|v| v.to_le_bytes()).collect();
        to_f32_interleaved(&raw, &SampleFormat::F32, &mut out);
        assert_eq!(out, [0.25, -1.0]);
    }

    #[test]
    #[ignore = "hw: abre el micrófono predeterminado (no guarda nada)"]
    fn default_input_delivers_audio() {
        let default = default_input().expect("hay un micrófono predeterminado");
        assert!(list_inputs().iter().any(|d| d.id == default.id && d.is_default));
        let seen: Arc<Mutex<Option<(u16, u32, usize)>>> = Arc::default();
        let sink_seen = seen.clone();
        let sink: BlockSink = Arc::new(move |block| {
            assert_eq!(block.samples.len() % usize::from(block.channels), 0);
            *sink_seen.lock().unwrap() = Some((block.channels, block.rate, block.samples.len()));
        });
        let mut stream = AudioStream::start(AudioTarget::Input(None), sink).unwrap();
        let start = Instant::now();
        while seen.lock().unwrap().is_none() && start.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(stream.device_id(), default.id);
        stream.stop();
        let (channels, rate, _) = seen.lock().unwrap().expect("llegan bloques en 1 s");
        assert!(channels >= 1 && rate >= 8000, "{channels} canales a {rate} Hz");
    }

    #[test]
    #[ignore = "hw: abre la captura de lo que suena en el equipo (no guarda nada)"]
    fn loopback_opens_and_keeps_running() {
        // Sin nada sonando el loopback puede no entregar paquetes: sólo se
        // comprueba que abre y no falla.
        let sink: BlockSink = Arc::new(|block| assert_eq!(block.samples.len() % usize::from(block.channels), 0));
        let mut stream = AudioStream::start(AudioTarget::Loopback, sink).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert!(!stream.failed());
        stream.stop();
    }
}
