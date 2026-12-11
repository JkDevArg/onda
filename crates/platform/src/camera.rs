// SPDX-License-Identifier: GPL-3.0-only
//! Cámaras con Media Foundation.
//!
//! Un hilo por cámara lee del `IMFSourceReader` (con el gestor de dispositivo
//! de la GPU compartida, para que la conversión y la decodificación de MJPG se
//! hagan en la GPU) pidiendo NV12, y copia cada frame a una textura de un
//! [`BufferPool`] propio: los frames del lector se reciclan en cuanto se sueltan.
//! Si el frame llega en memoria de sistema, se sube a la textura.

use crate::capture::FrameSink;
use crate::cv::{BufferPool, ColorMatrix, PixelBuffer, PixelFormat};
use crate::d3d::gpu;
use anyhow::Context;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use windows::Win32::Graphics::Direct3D11::{D3D11_BOX, D3D11_TEXTURE2D_DESC, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{GUID, HSTRING, Interface, PWSTR};

/// Una cámara conectada.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraDevice {
    /// Enlace simbólico del dispositivo (estable entre reconexiones en el mismo puerto).
    pub id: String,
    pub name: String,
}

/// Formato de un modo nativo de la cámara.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModeFormat {
    Nv12,
    Yuy2,
    Mjpg,
    /// Cualquier otro: no se elige.
    Other,
}

/// Un modo nativo: índice en la lista del lector, tamaño, fps y formato.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Mode {
    index: u32,
    width: u32,
    height: u32,
    fps: f64,
    format: ModeFormat,
}

/// El modo más cercano a `want` (ancho, alto, fps): primero que llegue a los
/// fps pedidos (o lo más cerca posible), luego el tamaño más parecido y, a
/// igualdad, NV12, YUY2 y MJPG por ese orden (menos conversión).
fn pick_mode(modes: &[Mode], want: (u32, u32, u32)) -> Option<Mode> {
    let (ww, wh, wfps) = (i64::from(want.0), i64::from(want.1), f64::from(want.2));
    let rank = |f: ModeFormat| match f {
        ModeFormat::Nv12 => 0,
        ModeFormat::Yuy2 => 1,
        ModeFormat::Mjpg => 2,
        ModeFormat::Other => 3,
    };
    modes.iter().copied().filter(|m| m.format != ModeFormat::Other).min_by_key(|m| {
        let short_fps = (wfps - m.fps).max(0.0).round() as i64;
        let area = (i64::from(m.width) * i64::from(m.height) - ww * wh).abs();
        (short_fps, area, rank(m.format))
    })
}

fn mode_format(subtype: &GUID) -> ModeFormat {
    match *subtype {
        s if s == MFVideoFormat_NV12 => ModeFormat::Nv12,
        s if s == MFVideoFormat_YUY2 => ModeFormat::Yuy2,
        s if s == MFVideoFormat_MJPG => ModeFormat::Mjpg,
        _ => ModeFormat::Other,
    }
}

fn attributes(size: u32) -> anyhow::Result<IMFAttributes> {
    let mut attrs = None;
    // SAFETY: puntero de salida local.
    unsafe { MFCreateAttributes(&mut attrs, size)? };
    attrs.context("sin IMFAttributes")
}

/// Atributos para buscar o abrir cámaras.
fn video_capture_attributes() -> anyhow::Result<IMFAttributes> {
    let attrs = attributes(2)?;
    // SAFETY: GUIDs constantes.
    unsafe { attrs.SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID)? };
    Ok(attrs)
}

/// Una cadena reservada por Media Foundation (se libera aquí).
fn take_string(activate: &IMFActivate, key: &GUID) -> Option<String> {
    let mut value = PWSTR::null();
    let mut len = 0u32;
    // SAFETY: la cadena la reserva MF con CoTaskMemAlloc y se libera tras copiarla.
    unsafe {
        activate.GetAllocatedString(key, &mut value, &mut len).ok()?;
        let text = value.to_string().ok();
        CoTaskMemFree(Some(value.0 as *const _));
        text
    }
}

/// Cámaras conectadas.
pub fn list_cameras() -> Vec<CameraDevice> {
    let list = || -> anyhow::Result<Vec<CameraDevice>> {
        crate::mf::startup()?;
        let attrs = video_capture_attributes()?;
        let mut array: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        // SAFETY: MF reserva un array de `count` IMFActivate; se toma cada uno
        // (se sueltan al salir) y se libera el array.
        unsafe {
            MFEnumDeviceSources(&attrs, &mut array, &mut count)?;
            let mut cameras = Vec::new();
            for i in 0..count as usize {
                let Some(activate) = std::ptr::read(array.add(i)) else { continue };
                let id = take_string(&activate, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK);
                let name = take_string(&activate, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME);
                if let Some(id) = id {
                    cameras.push(CameraDevice { name: name.unwrap_or_else(|| "Cámara".into()), id });
                }
            }
            CoTaskMemFree(Some(array as *const _));
            Ok(cameras)
        }
    };
    list().unwrap_or_else(|e| {
        log::warn!("No se pudieron listar las cámaras: {e:#}");
        Vec::new()
    })
}

/// La cámara `id` está conectada.
pub fn connected(id: &str) -> bool {
    list_cameras().iter().any(|c| c.id.eq_ignore_ascii_case(id))
}

/// Gestor de dispositivo de MF sobre la GPU compartida.
pub(crate) fn device_manager() -> anyhow::Result<IMFDXGIDeviceManager> {
    let mut token = 0u32;
    let mut manager = None;
    // SAFETY: punteros de salida locales; el dispositivo es el compartido.
    unsafe {
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager = manager.context("sin IMFDXGIDeviceManager")?;
        manager.ResetDevice(&gpu().device, token)?;
        Ok(manager)
    }
}

/// Atributos del lector: con `manager`, todo en la GPU.
pub(crate) fn reader_attributes(manager: Option<&IMFDXGIDeviceManager>) -> anyhow::Result<IMFAttributes> {
    let attrs = attributes(3)?;
    // SAFETY: valores simples y un puntero COM válido.
    unsafe {
        if let Some(manager) = manager {
            attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, manager)?;
            attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        }
        attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
    }
    Ok(attrs)
}

/// Lector de la cámara `id`.
fn camera_reader(id: &str, manager: &IMFDXGIDeviceManager) -> anyhow::Result<IMFSourceReader> {
    let attrs = video_capture_attributes()?;
    // SAFETY: llamadas COM con atributos válidos.
    unsafe {
        attrs.SetString(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, &HSTRING::from(id))?;
        let source = MFCreateDeviceSource(&attrs).context("la cámara no se puede abrir")?;
        Ok(MFCreateSourceReaderFromMediaSource(&source, &reader_attributes(Some(manager))?)?)
    }
}

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// Elige el modo nativo más cercano a `want` y pide NV12 a la salida.
fn configure(reader: &IMFSourceReader, want: (u32, u32, u32)) -> anyhow::Result<()> {
    // SAFETY: llamadas COM sobre un lector válido.
    unsafe {
        let mut natives = Vec::new();
        let mut modes = Vec::new();
        while let Ok(kind) = reader.GetNativeMediaType(VIDEO, natives.len() as u32) {
            let size = kind.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            let rate = kind.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0);
            let (num, den) = ((rate >> 32) as u32, rate as u32);
            let format = kind.GetGUID(&MF_MT_SUBTYPE).map_or(ModeFormat::Other, |s| mode_format(&s));
            modes.push(Mode {
                index: natives.len() as u32,
                width: (size >> 32) as u32,
                height: size as u32,
                fps: if den == 0 { 0.0 } else { f64::from(num) / f64::from(den) },
                format,
            });
            natives.push(kind);
        }
        if let Some(mode) = pick_mode(&modes, want) {
            log::info!("Cámara: modo {}×{} a {:.0} fps ({:?})", mode.width, mode.height, mode.fps, mode.format);
            reader.SetCurrentMediaType(VIDEO, None, &natives[mode.index as usize])?;
        }
        let output = MFCreateMediaType()?;
        output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        reader.SetCurrentMediaType(VIDEO, None, &output).context("la cámara no entrega NV12")?;
        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        reader.SetStreamSelection(VIDEO, true)?;
    }
    Ok(())
}

/// Parte visible del frame: los decodificadores entregan el tamaño codificado
/// (en H.264, múltiplo de 16: 1080 filas viajan como 1088) y marcan la imagen
/// útil con la apertura. Sólo se recorta por abajo y a la derecha, que es como
/// la marcan los codificadores; un desplazamiento se ignora (con aviso).
fn visible_size(kind: &IMFMediaType, frame: (u32, u32)) -> (u32, u32) {
    for key in [&MF_MT_MINIMUM_DISPLAY_APERTURE, &MF_MT_GEOMETRIC_APERTURE] {
        let mut area = MFVideoArea::default();
        let mut len = 0u32;
        // SAFETY: el blob se copia en una MFVideoArea local de su mismo tamaño.
        let read = unsafe {
            let bytes = std::slice::from_raw_parts_mut(
                (&mut area as *mut MFVideoArea).cast::<u8>(),
                std::mem::size_of::<MFVideoArea>(),
            );
            kind.GetBlob(key, bytes, Some(&mut len))
        };
        if read.is_err() || len as usize != std::mem::size_of::<MFVideoArea>() {
            continue;
        }
        let (w, h) = (area.Area.cx, area.Area.cy);
        if w <= 0 || h <= 0 || w as u32 > frame.0 || h as u32 > frame.1 {
            continue;
        }
        if area.OffsetX.value != 0 || area.OffsetY.value != 0 {
            log::warn!("Vídeo: apertura desplazada ({}, {}): se usa desde la esquina", area.OffsetX.value, area.OffsetY.value);
        }
        return (w as u32, h as u32);
    }
    frame
}

/// Pool para el formato de salida actual del lector: NV12 del tamaño visible,
/// BT.601 hasta 720 de ancho (SD) y BT.709 por encima; rango completo si lo dice.
pub(crate) fn output_pool(reader: &IMFSourceReader) -> anyhow::Result<BufferPool> {
    // SAFETY: llamadas COM sobre un lector válido.
    unsafe {
        let kind = reader.GetCurrentMediaType(VIDEO)?;
        let size = kind.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let (width, height) = visible_size(&kind, ((size >> 32) as u32, size as u32));
        let (width, height) = (width & !1, height & !1);
        let full = kind.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).is_ok_and(|r| r == MFNominalRange_0_255.0 as u32);
        let format = if full { PixelFormat::Nv12Full } else { PixelFormat::Nv12Video };
        let matrix = if width <= 720 { ColorMatrix::Bt601 } else { ColorMatrix::Bt709 };
        BufferPool::new(width, height, format, matrix).context("tamaño de frame no válido")
    }
}

/// Copia el frame de `sample` a una textura de `pool`.
pub(crate) fn copy_sample(sample: &IMFSample, pool: &BufferPool) -> anyhow::Result<PixelBuffer> {
    let out = pool.next().context("sin texturas libres")?;
    let (w, h) = (pool.width, pool.height);
    // SAFETY: el búfer del frame se lee dentro de su tamaño y se suelta
    // (Unlock) antes de salir; las texturas son del mismo dispositivo.
    unsafe {
        let buffer = sample.GetBufferByIndex(0)?;
        if let Ok(dxgi) = buffer.cast::<IMFDXGIBuffer>() {
            let mut texture: *mut std::ffi::c_void = std::ptr::null_mut();
            dxgi.GetResource(&ID3D11Texture2D::IID, &mut texture)?;
            let texture = ID3D11Texture2D::from_raw(texture);
            let index = dxgi.GetSubresourceIndex()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            let region = D3D11_BOX { left: 0, top: 0, front: 0, right: w.min(desc.Width), bottom: h.min(desc.Height), back: 1 };
            let gpu = gpu();
            let _sequence = gpu.lock();
            gpu.context.CopySubresourceRegion(out.texture(), 0, 0, 0, 0, &texture, index, Some(&region));
            return Ok(out);
        }
        // En memoria: planos Y y CbCr seguidos (con su paso de fila).
        let (mut data, mut pitch) = (std::ptr::null_mut(), 0i32);
        let two_d = buffer.cast::<IMF2DBuffer>().ok();
        let mut len = 0u32;
        match &two_d {
            Some(b) => {
                b.Lock2D(&mut data, &mut pitch)?;
                len = b.GetContiguousLength().unwrap_or(0);
            }
            None => buffer.Lock(&mut data, None, Some(&mut len))?,
        }
        let pitch = if pitch > 0 { pitch as usize } else { w as usize };
        let rows = len as usize / pitch;
        // Filas de Y reservadas (puede haber relleno bajo la imagen): 2/3 del total.
        let y_rows = rows * 2 / 3;
        let ok = y_rows >= h as usize && pitch >= w as usize && !data.is_null();
        if ok {
            let src = std::slice::from_raw_parts(data, len as usize);
            let (w, h) = (w as usize, h as usize);
            let mut packed = Vec::with_capacity(w * h * 3 / 2);
            for row in 0..h {
                packed.extend_from_slice(&src[row * pitch..row * pitch + w]);
            }
            for row in 0..h / 2 {
                let at = (y_rows + row) * pitch;
                packed.extend_from_slice(&src[at..at + w]);
            }
            let gpu = gpu();
            let _sequence = gpu.lock();
            gpu.context.UpdateSubresource(out.texture(), 0, None, packed.as_ptr().cast(), w as u32, 0);
        }
        match &two_d {
            Some(b) => b.Unlock2D()?,
            None => buffer.Unlock()?,
        }
        anyhow::ensure!(ok, "frame en memoria con un tamaño inesperado ({len} bytes, paso {pitch})");
        Ok(out)
    }
}

/// Una cámara abierta; entrega frames a `on_frame` desde su hilo.
pub struct CameraStream {
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Se cierra cuando termina el hilo de lectura.
    done: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    /// La fuente del lector: apagarla desbloquea un `ReadSample` que espera.
    source: Option<Source>,
}

/// Fuente de Media Foundation del lector, para apagarla desde otro hilo.
struct Source(IMFMediaSource);

// SAFETY: las fuentes de Media Foundation son de libre uso entre hilos (MTA);
// sólo se llama a `Shutdown`, que está pensado para cancelar desde fuera.
unsafe impl Send for Source {}
unsafe impl Sync for Source {}

/// Lo que espera `stop` al hilo de lectura antes de dejarlo terminar solo.
const STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// La fuente de medios que hay detrás de `reader`.
fn media_source(reader: &IMFSourceReader) -> Option<Source> {
    let mut raw = std::ptr::null_mut();
    // SAFETY: pide la interfaz IMFMediaSource del lector; si la da, `raw` es
    // un puntero COM con una referencia que pasa a ser nuestra.
    unsafe {
        reader
            .GetServiceForStream(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &GUID::zeroed(), &IMFMediaSource::IID, &mut raw)
            .ok()?;
        (!raw.is_null()).then(|| Source(IMFMediaSource::from_raw(raw)))
    }
}

impl CameraStream {
    /// Abre la cámara `id` en el modo más cercano a `want` (ancho, alto, fps).
    pub fn start(id: &str, want: (u32, u32, u32), on_frame: FrameSink) -> anyhow::Result<CameraStream> {
        let id = id.to_string();
        Self::start_with(want, on_frame, move |manager| camera_reader(&id, manager))
    }

    /// Como `start`, con el lector que dé `open` (las pruebas leen un archivo).
    fn start_with(
        want: (u32, u32, u32),
        on_frame: FrameSink,
        open: impl FnOnce(&IMFDXGIDeviceManager) -> anyhow::Result<IMFSourceReader> + Send + 'static,
    ) -> anyhow::Result<CameraStream> {
        crate::mf::startup()?;
        let stop = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let (opened_tx, opened_rx) = std::sync::mpsc::sync_channel(1);
        let (done_tx, done) = std::sync::mpsc::channel::<()>();
        let (stop2, failed2) = (stop.clone(), failed.clone());
        let thread = std::thread::Builder::new().name("onda-camera".into()).spawn(move || {
            let _done = done_tx;
            crate::process::set_thread_qos(crate::process::ThreadQos::UserInitiated);
            let opened = (|| {
                let manager = device_manager()?;
                let reader = open(&manager)?;
                configure(&reader, want)?;
                let pool = output_pool(&reader)?;
                anyhow::Ok((manager, reader, pool))
            })();
            let (_manager, reader, pool) = match opened {
                Ok(opened) => opened,
                Err(e) => {
                    let _ = opened_tx.send(Err(e));
                    return;
                }
            };
            let _ = opened_tx.send(Ok(media_source(&reader)));
            if let Err(e) = read_loop(&reader, pool, &stop2, &on_frame) {
                log::warn!("La cámara se detuvo: {e:#}");
            }
            failed2.store(true, Ordering::Relaxed);
        })?;
        match opened_rx.recv() {
            Ok(Ok(source)) => Ok(CameraStream { stop, failed, thread: Some(thread), done: std::sync::Mutex::new(done), source }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => anyhow::bail!("el hilo de la cámara terminó sin abrirla"),
        }
    }

    /// Para la lectura. Apaga la fuente (un `ReadSample` bloqueado vuelve con
    /// error) y espera al hilo como mucho `STOP_WAIT`: si sigue atascado, se le
    /// deja terminar solo para que reabrir la cámara no espere para siempre.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let Some(thread) = self.thread.take() else { return };
        if let Some(source) = self.source.take() {
            // SAFETY: ver `Source`; apagar una fuente ya apagada sólo devuelve error.
            let _ = unsafe { source.0.Shutdown() };
        }
        let done = self.done.lock().unwrap_or_else(|e| e.into_inner()).recv_timeout(STOP_WAIT);
        match done {
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                log::warn!("El hilo de la cámara no responde: se deja terminar solo");
            }
            _ => {
                let _ = thread.join();
            }
        }
    }

    /// La cámara se desconectó, falló o dejó de entregar: hay que abrirla de nuevo.
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }
}

impl Drop for CameraStream {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Lee frames hasta que `stop` se active, el lector falle o se acabe.
fn read_loop(reader: &IMFSourceReader, mut pool: BufferPool, stop: &AtomicBool, on_frame: &FrameSink) -> anyhow::Result<()> {
    while !stop.load(Ordering::Relaxed) {
        let mut flags = 0u32;
        let mut sample = None;
        // SAFETY: punteros de salida locales.
        unsafe { reader.ReadSample(VIDEO, 0, None, Some(&mut flags), None, Some(&mut sample))? };
        if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
            anyhow::bail!("error del lector");
        }
        if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
            pool = output_pool(reader)?;
        }
        if let Some(sample) = sample {
            match copy_sample(&sample, &pool) {
                Ok(frame) => on_frame(frame, Instant::now()),
                Err(e) => log::debug!("Frame de cámara descartado: {e:#}"),
            }
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            anyhow::bail!("fin del flujo");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;

    /// Lector de un archivo (en lugar de una cámara).
    fn file_reader(path: &std::path::Path, manager: Option<&IMFDXGIDeviceManager>) -> anyhow::Result<IMFSourceReader> {
        // SAFETY: llamadas COM con argumentos válidos.
        unsafe { Ok(MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &reader_attributes(manager)?)?) }
    }

    /// Escribe un MP4 H.264 de `frames` frames grises (luma `y`, croma neutro).
    fn write_gray_mp4(path: &std::path::Path, width: u32, height: u32, frames: u32, y: u8) -> anyhow::Result<()> {
        crate::mf::startup()?;
        let _ = std::fs::remove_file(path);
        let size = (u64::from(width) << 32) | u64::from(height);
        let rate = (30u64 << 32) | 1;
        // SAFETY: llamadas COM con argumentos válidos; los búferes se escriben dentro de su tamaño.
        unsafe {
            let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, None)?;
            let out = MFCreateMediaType()?;
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, 2_000_000)?;
            out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            out.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
            out.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
            let stream = writer.AddStream(&out)?;
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            input.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
            input.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
            writer.SetInputMediaType(stream, &input, None)?;
            writer.BeginWriting()?;
            let luma = (width * height) as usize;
            let len = luma * 3 / 2;
            for i in 0..frames {
                let buffer = MFCreateMemoryBuffer(len as u32)?;
                let mut data = std::ptr::null_mut();
                buffer.Lock(&mut data, None, None)?;
                let bytes = std::slice::from_raw_parts_mut(data, len);
                bytes[..luma].fill(y);
                bytes[luma..].fill(128);
                buffer.Unlock()?;
                buffer.SetCurrentLength(len as u32)?;
                let sample = MFCreateSample()?;
                sample.AddBuffer(&buffer)?;
                sample.SetSampleTime(i64::from(i) * 333_333)?;
                sample.SetSampleDuration(333_333)?;
                writer.WriteSample(stream, &sample)?;
            }
            writer.Finalize()?;
        }
        Ok(())
    }

    fn mode(index: u32, width: u32, height: u32, fps: f64, format: ModeFormat) -> Mode {
        Mode { index, width, height, fps, format }
    }

    #[test]
    fn pick_mode_prefers_nv12_closest() {
        let modes = [
            mode(0, 640, 480, 30.0, ModeFormat::Yuy2),
            mode(1, 1280, 720, 30.0, ModeFormat::Mjpg),
            mode(2, 1280, 720, 30.0, ModeFormat::Nv12),
            mode(3, 1920, 1080, 5.0, ModeFormat::Yuy2),
            mode(4, 1920, 1080, 30.0, ModeFormat::Mjpg),
        ];
        let pick = |modes: &[Mode], want| pick_mode(modes, want).map(|m| m.index);
        assert_eq!(pick(&modes, (1280, 720, 30)), Some(2), "mismo tamaño: NV12 antes que MJPG");
        assert_eq!(pick(&modes, (1920, 1080, 30)), Some(4), "1080p a 5 fps no sirve si hay 1080p30");
        assert_eq!(pick(&modes, (640, 360, 30)), Some(0), "el más cercano");
        assert_eq!(pick(&modes[..4], (1920, 1080, 30)), Some(2), "720p30 antes que 1080p5");
        assert_eq!(pick(&[mode(0, 1280, 720, 29.97, ModeFormat::Yuy2)], (1280, 720, 30)), Some(0));
        assert_eq!(pick(&[mode(0, 1280, 720, 30.0, ModeFormat::Other)], (1280, 720, 30)), None);
        assert_eq!(pick(&[], (1280, 720, 30)), None);
    }

    /// MP4 H.264 de 320×240 a 30 fps, gris uniforme (Y = 200, CbCr = 128).
    fn gray_mp4(name: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("onda-camera-test-{name}-{}.mp4", std::process::id()));
        write_gray_mp4(&path, 320, 240, 30, 200).unwrap();
        path
    }

    /// Lee `path` como si fuera una cámara y devuelve los frames que llegan.
    fn read_file(path: &std::path::Path, gpu: bool) -> Vec<PixelBuffer> {
        let frames: Arc<Mutex<Vec<PixelBuffer>>> = Arc::default();
        let sink_frames = frames.clone();
        let sink: FrameSink = Arc::new(move |frame, _| sink_frames.lock().unwrap().push(frame));
        let path = path.to_path_buf();
        let mut stream = CameraStream::start_with((320, 240, 30), sink, move |manager| {
            file_reader(&path, if gpu { Some(manager) } else { None })
        })
        .unwrap();
        let start = Instant::now();
        while !stream.failed() && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        stream.stop();
        std::mem::take(&mut *frames.lock().unwrap())
    }

    fn assert_gray(frames: &[PixelBuffer]) {
        assert!(frames.len() >= 25, "llegan {} frames de 30", frames.len());
        let last = frames.last().unwrap();
        assert_eq!((last.width(), last.height(), last.format()), (320, 240, PixelFormat::Nv12Video));
        assert_eq!(last.matrix(), ColorMatrix::Bt601, "≤ 720 de ancho: BT.601");
        let (y, uv) = last.read_nv12().unwrap();
        let mean = |p: &[u8]| p.iter().map(|&v| f64::from(v)).sum::<f64>() / p.len() as f64;
        assert!((mean(&y) - 200.0).abs() < 4.0, "Y medio {}", mean(&y));
        assert!((mean(&uv) - 128.0).abs() < 4.0, "CbCr medio {}", mean(&uv));
    }

    #[test]
    fn frames_decoded_on_the_gpu_reach_the_pool() {
        let path = gray_mp4("gpu");
        let frames = read_file(&path, true);
        let _ = std::fs::remove_file(&path);
        assert_gray(&frames);
    }

    #[test]
    fn frames_in_system_memory_are_uploaded() {
        let path = gray_mp4("cpu");
        let frames = read_file(&path, false);
        let _ = std::fs::remove_file(&path);
        assert_gray(&frames);
    }

    /// Si el hilo de lectura se atasca (una cámara que deja de entregar sin
    /// error deja `ReadSample` bloqueado), `stop` vuelve igual: si no, la
    /// reapertura de la captura esperaría para siempre.
    #[test]
    fn stop_returns_even_if_the_reading_thread_is_stuck() {
        let path = gray_mp4("stuck");
        let (stuck_tx, stuck_rx) = std::sync::mpsc::channel::<()>();
        let release = Arc::new(Mutex::new(Some(stuck_rx)));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let entered_tx = Mutex::new(entered_tx);
        let sink_release = release.clone();
        let sink: FrameSink = Arc::new(move |_, _| {
            let _ = entered_tx.lock().unwrap().send(());
            // Se queda aquí hasta que la prueba lo suelte.
            if let Some(rx) = sink_release.lock().unwrap().take() {
                let _ = rx.recv();
            }
        });
        let file = path.clone();
        let stream =
            CameraStream::start_with((320, 240, 30), sink, move |manager| file_reader(&file, Some(manager))).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(5)).expect("llega el primer frame");
        assert!(stream.source.is_some(), "el lector da su fuente (para apagarla al parar)");
        let (stopped_tx, stopped_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let start = Instant::now();
            let mut stream = stream;
            stream.stop();
            let _ = stopped_tx.send(start.elapsed());
        });
        let waited = stopped_rx.recv_timeout(Duration::from_secs(5));
        drop(stuck_tx);
        let waited = waited.expect("stop() no volvió con el hilo atascado");
        assert!(waited < Duration::from_secs(3), "stop tardó {waited:?}");
        std::thread::sleep(Duration::from_millis(200));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    #[ignore = "hw: abre la primera cámara (no guarda nada)"]
    fn first_camera_delivers_frames() {
        let camera = list_cameras().into_iter().next().expect("hay una cámara");
        assert!(connected(&camera.id));
        let count = Arc::new(Mutex::new(0usize));
        let sink_count = count.clone();
        let sink: FrameSink = Arc::new(move |_, _| *sink_count.lock().unwrap() += 1);
        let mut stream = CameraStream::start(&camera.id, (1280, 720, 30), sink).unwrap();
        std::thread::sleep(Duration::from_secs(2));
        stream.stop();
        assert!(*count.lock().unwrap() >= 10, "{} frames en 2 s", count.lock().unwrap());
    }

    #[test]
    #[ignore = "hw: abre la primera cámara dos veces (no guarda nada)"]
    fn camera_busy_does_not_panic() {
        let camera = list_cameras().into_iter().next().expect("hay una cámara");
        let sink: FrameSink = Arc::new(|_, _| {});
        let first = CameraStream::start(&camera.id, (1280, 720, 30), sink.clone()).unwrap();
        // Windows puede compartir la cámara: vale abrirla, fallar al abrir o fallar después.
        if let Ok(second) = CameraStream::start(&camera.id, (1280, 720, 30), sink) {
            std::thread::sleep(Duration::from_millis(500));
            let _ = second.failed();
        }
        assert!(!first.failed());
    }

    #[test]
    fn a_missing_camera_is_not_connected() {
        assert!(!connected(r"\\?\usb#vid_0000&pid_0000#nope"));
        assert!(CameraStream::start(r"\\?\usb#vid_0000&pid_0000#nope", (1280, 720, 30), Arc::new(|_, _| {})).is_err());
    }
}
