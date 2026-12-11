// SPDX-License-Identifier: GPL-3.0-only
//! Lector de archivos de vídeo con Media Foundation (`IMFSourceReader`).
//!
//! Con imagen, el lector usa el gestor DXGI del dispositivo compartido: el
//! decodificador entrega NV12 en la GPU y cada frame se copia a un pool de
//! texturas propio, como la cámara; el vídeo no pasa por la CPU. Si la GPU no
//! decodifica el archivo, Media Foundation entrega NV12 en memoria y la copia
//! lo sube (respaldo). El audio sale en float, 48 kHz y estéreo.

use crate::camera::{copy_sample, device_manager, output_pool, reader_attributes};
use crate::cv::{BufferPool, PixelBuffer};
use crate::rotate::Rotator;
use anyhow::Context;
use std::path::{Path, PathBuf};
use std::time::Duration;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::core::{GUID, HSTRING};

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const AUDIO: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
const SOURCE: u32 = MF_SOURCE_READER_MEDIASOURCE.0 as u32;
/// Formato de audio que se entrega al mezclador.
pub const AUDIO_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u32 = 2;

/// Un archivo de vídeo abierto para conocer su duración y sus pistas.
#[derive(Clone, Debug)]
pub struct VideoFile {
    path: PathBuf,
    duration: Duration,
    has_video: bool,
    has_audio: bool,
    /// Giro (grados, horario) con que hay que mostrar la imagen.
    rotation: u32,
    /// Tamaño de la imagen tal como se ve (con la rotación del archivo aplicada),
    /// aunque no se pueda decodificar.
    size: Option<(u32, u32)>,
}

fn open_reader(path: &Path, manager: Option<&IMFDXGIDeviceManager>) -> anyhow::Result<IMFSourceReader> {
    crate::mf::startup()?;
    anyhow::ensure!(path.is_file(), "no existe {}", path.display());
    // SAFETY: llamadas COM con argumentos válidos; el lector vive en el hilo que lo pide (MTA).
    unsafe { Ok(MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &reader_attributes(manager)?)?) }
}

fn from_100ns(units: i64) -> Duration {
    Duration::from_nanos(units.max(0) as u64 * 100)
}

/// Pide al lector la imagen en NV12: falla si no hay decodificador para el formato.
fn nv12_output(reader: &IMFSourceReader) -> windows::core::Result<()> {
    // SAFETY: llamadas COM sobre un lector válido; el tipo se crea aquí.
    unsafe {
        let output = MFCreateMediaType()?;
        output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        reader.SetCurrentMediaType(VIDEO, None, &output)
    }
}

fn decodes_to_nv12(reader: &IMFSourceReader) -> bool {
    nv12_output(reader).is_ok()
}

/// Código de cuatro letras de un subtipo de Media Foundation (p. ej. «HEVC»).
fn fourcc(code: u32) -> String {
    code.to_le_bytes().iter().map(|&b| if b.is_ascii_graphic() { b as char } else { '?' }).collect()
}

impl VideoFile {
    pub fn open(path: &Path) -> anyhow::Result<VideoFile> {
        let reader = open_reader(path, None).with_context(|| format!("no se pudo abrir {}", path.display()))?;
        // SAFETY: llamadas COM sobre un lector válido; el PROPVARIANT es un entero (VT_UI8).
        unsafe {
            let duration = reader
                .GetPresentationAttribute(SOURCE, &MF_PD_DURATION)
                .map(|d| d.Anonymous.Anonymous.Anonymous.uhVal)
                .unwrap_or(0);
            let native = reader.GetNativeMediaType(VIDEO, 0).ok();
            let rotation = native.as_ref().and_then(|kind| kind.GetUINT32(&MF_MT_VIDEO_ROTATION).ok()).unwrap_or(0);
            let size = native.as_ref().and_then(|kind| {
                let packed = kind.GetUINT64(&MF_MT_FRAME_SIZE).ok()?;
                let (w, h) = ((packed >> 32) as u32, packed as u32);
                let turned = matches!(rotation, 90 | 270);
                (w > 0 && h > 0).then_some(if turned { (h, w) } else { (w, h) })
            });
            // Sin decodificador para la imagen (HEVC sin su extensión, ProRes…) se
            // reproduce sólo el audio, y se avisa una vez con el formato.
            let decodable = native.as_ref().is_some_and(|kind| {
                let ok = decodes_to_nv12(&reader);
                if !ok {
                    let codec = kind.GetGUID(&MF_MT_SUBTYPE).map(|g| fourcc(g.data1)).unwrap_or_default();
                    log::warn!(
                        "{}: Windows no puede decodificar la imagen ({codec}); se reproduce sólo el audio",
                        path.display()
                    );
                }
                ok
            });
            Ok(VideoFile {
                path: path.to_path_buf(),
                duration: from_100ns(duration as i64),
                rotation,
                size,
                has_video: decodable,
                has_audio: reader.GetNativeMediaType(AUDIO, 0).is_ok(),
            })
        }
    }

    pub fn duration(&self) -> Duration {
        self.duration
    }

    /// Tiene imagen que Windows sabe decodificar.
    pub fn has_video(&self) -> bool {
        self.has_video
    }

    pub fn has_audio(&self) -> bool {
        self.has_audio
    }

    /// Ancho y alto de la imagen, si tiene.
    pub fn size(&self) -> Option<(u32, u32)> {
        self.size
    }

    /// Un lector desde `start`; sin `with_video` sólo se decodifica el audio.
    pub fn reader(&self, start: Duration, with_video: bool) -> anyhow::Result<Reader> {
        let with_video = with_video && self.has_video;
        let manager = if with_video { Some(device_manager()?) } else { None };
        let reader = open_reader(&self.path, manager.as_ref())?;
        // SAFETY: llamadas COM sobre un lector válido; los tipos se crean aquí.
        unsafe {
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            let mut pool = None;
            if with_video {
                nv12_output(&reader).context("el vídeo no se puede decodificar a NV12")?;
                reader.SetStreamSelection(VIDEO, true)?;
                pool = Some(output_pool(&reader)?);
            }
            let rotator = pool.as_ref().and_then(|pool| rotator(self.rotation, pool));
            let mut audio = false;
            if self.has_audio {
                let output = MFCreateMediaType()?;
                output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                output.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)?;
                output.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_RATE)?;
                output.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS)?;
                output.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 32)?;
                output.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4 * AUDIO_CHANNELS)?;
                output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 4 * AUDIO_CHANNELS * AUDIO_RATE)?;
                match reader.SetCurrentMediaType(AUDIO, None, &output) {
                    Ok(()) => {
                        reader.SetStreamSelection(AUDIO, true)?;
                        audio = true;
                    }
                    Err(e) => log::warn!("{}: el audio no se puede convertir a 48 kHz estéreo: {e}", self.path.display()),
                }
            }
            if !start.is_zero() {
                let position = PROPVARIANT::from((start.as_nanos() / 100) as i64);
                reader.SetCurrentPosition(&GUID::zeroed(), &position)?;
            }
            Ok(Reader {
                reader,
                pool,
                rotation: self.rotation,
                rotator,
                _manager: manager,
                start,
                video_done: !with_video,
                audio_done: !audio,
            })
        }
    }
}

/// Rotador para los frames de `pool` si el archivo pide giro. Si la GPU no
/// sabe girar, el vídeo se ve sin girar (con aviso).
fn rotator(rotation: u32, pool: &BufferPool) -> Option<Rotator> {
    Rotator::new(rotation, (pool.width, pool.height), pool.format(), pool.matrix())
        .map_err(|e| log::warn!("Vídeo girado {rotation}°: se muestra sin girar ({e:#})"))
        .ok()
        .flatten()
}

/// Una pasada por el archivo.
pub struct Reader {
    reader: IMFSourceReader,
    pool: Option<BufferPool>,
    rotation: u32,
    /// Endereza los frames de los vídeos marcados con giro (móviles).
    rotator: Option<Rotator>,
    /// El gestor DXGI tiene que vivir lo mismo que el lector.
    _manager: Option<IMFDXGIDeviceManager>,
    /// Media Foundation salta al fotograma clave anterior: lo de antes se descarta.
    start: Duration,
    video_done: bool,
    audio_done: bool,
}

/// Una muestra de `stream` o `None` al final (o ante un error, que se registra).
fn read(reader: &IMFSourceReader, stream: u32, done: &mut bool) -> Option<(IMFSample, Duration, bool)> {
    while !*done {
        let (mut flags, mut at, mut sample) = (0u32, 0i64, None);
        // SAFETY: punteros de salida locales; lector válido.
        if let Err(e) = unsafe { reader.ReadSample(stream, 0, None, Some(&mut flags), Some(&mut at), Some(&mut sample)) } {
            log::warn!("Vídeo: error al leer: {e}");
            *done = true;
            break;
        }
        let changed = flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0;
        if flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 | MF_SOURCE_READERF_ERROR.0) as u32 != 0 {
            *done = true;
        }
        if let Some(sample) = sample {
            return Some((sample, from_100ns(at), changed));
        }
    }
    None
}

impl Reader {
    /// El siguiente frame (NV12 en la GPU) con su tiempo en el archivo.
    pub fn next_video(&mut self) -> Option<(PixelBuffer, Duration)> {
        loop {
            let (sample, at, changed) = read(&self.reader, VIDEO, &mut self.video_done)?;
            if changed || self.pool.is_none() {
                self.pool = output_pool(&self.reader).map_err(|e| log::warn!("Vídeo: {e}")).ok();
                self.rotator = self.pool.as_ref().and_then(|pool| rotator(self.rotation, pool));
            }
            if at + Duration::from_millis(1) < self.start {
                continue;
            }
            if let Some(turn) = &self.rotator {
                match turn.rotate(&sample) {
                    Ok(frame) => return Some((frame, at)),
                    Err(e) => {
                        log::warn!("Vídeo: no se pudo girar ({e:#}); se muestra sin girar");
                        self.rotator = None;
                    }
                }
            }
            let pool = self.pool.as_ref()?;
            match copy_sample(&sample, pool) {
                Ok(frame) => return Some((frame, at)),
                Err(e) => log::warn!("Vídeo: frame descartado: {e}"),
            }
        }
    }

    /// El siguiente bloque de audio (float intercalado, 48 kHz estéreo) con su tiempo.
    pub fn next_audio(&mut self) -> Option<(Vec<f32>, Duration)> {
        loop {
            let (mut samples, at) = self.next_audio_block()?;
            let frames = samples.len() / AUDIO_CHANNELS as usize;
            let end = at + Duration::from_secs_f64(frames as f64 / f64::from(AUDIO_RATE));
            if end <= self.start {
                continue;
            }
            if at < self.start {
                // El bloque empieza antes: se recorta hasta `start`.
                let skip = ((self.start - at).as_secs_f64() * f64::from(AUDIO_RATE)) as usize * AUDIO_CHANNELS as usize;
                samples.drain(..skip.min(samples.len()));
                return Some((samples, self.start));
            }
            return Some((samples, at));
        }
    }

    fn next_audio_block(&mut self) -> Option<(Vec<f32>, Duration)> {
        let (sample, at, _) = read(&self.reader, AUDIO, &mut self.audio_done)?;
        // SAFETY: el búfer se lee dentro de la longitud que da Lock y se suelta
        // antes de salir; float alineado a 4 bytes (bloques de 8).
        unsafe {
            let buffer = sample.ConvertToContiguousBuffer().ok()?;
            let (mut data, mut len) = (std::ptr::null_mut(), 0u32);
            buffer.Lock(&mut data, None, Some(&mut len)).ok()?;
            let bytes = std::slice::from_raw_parts(data, len as usize);
            let samples = bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
            let _ = buffer.Unlock();
            Some((samples, at))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cv::PixelFormat;
    use std::path::PathBuf;
    use std::time::Duration;

    fn data(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests").join("data").join(name)
    }

    #[test]
    fn opens_the_pattern() {
        let file = VideoFile::open(&data("patron-2s.mp4")).unwrap();
        assert!((file.duration().as_secs_f64() - 2.0).abs() < 0.1, "{:?}", file.duration());
        assert!(file.has_video() && file.has_audio());
        assert_eq!(file.size(), Some((320, 240)));
        assert_eq!(VideoFile::open(&data("patron-impar.mp4")).unwrap().size(), Some((854, 480)));
    }

    #[test]
    fn reads_frames_in_order_on_the_gpu() {
        let file = VideoFile::open(&data("patron-2s.mp4")).unwrap();
        let mut reader = file.reader(Duration::ZERO, true).unwrap();
        let mut times = Vec::new();
        while let Some((frame, at)) = reader.next_video() {
            assert_eq!((frame.width(), frame.height()), (320, 240));
            assert!(matches!(frame.format(), PixelFormat::Nv12Video | PixelFormat::Nv12Full), "{:?}", frame.format());
            times.push(at);
        }
        assert!((58..=62).contains(&times.len()), "{} frames", times.len());
        assert!(times.windows(2).all(|t| t[0] < t[1]), "{times:?}");
    }

    #[test]
    fn reads_two_seconds_of_stereo_audio() {
        let file = VideoFile::open(&data("patron-2s.mp4")).unwrap();
        let mut reader = file.reader(Duration::ZERO, false).unwrap();
        assert!(reader.next_video().is_none(), "sin vídeo pedido no hay frames");
        let mut samples = 0usize;
        let mut peak = 0f32;
        while let Some((block, _)) = reader.next_audio() {
            samples += block.len();
            peak = block.iter().fold(peak, |p, s| p.max(s.abs()));
        }
        let secs = samples as f64 / 2.0 / 48_000.0;
        assert!((secs - 2.0).abs() < 0.1, "{secs} s");
        // `sine` de ffmpeg tiene amplitud 1/8; al pasar a estéreo queda a -3 dB (≈ 0,088).
        assert!(peak > 0.05, "audio en silencio: {peak}");
    }

    #[test]
    fn starts_where_asked() {
        let file = VideoFile::open(&data("patron-2s.mp4")).unwrap();
        let mut reader = file.reader(Duration::from_secs(1), true).unwrap();
        let (_, at) = reader.next_video().unwrap();
        assert!(at >= Duration::from_millis(900), "{at:?}");
    }

    #[test]
    fn odd_sizes_are_cropped_to_even() {
        let file = VideoFile::open(&data("patron-impar.mp4")).unwrap();
        assert!(file.has_video() && !file.has_audio());
        let mut reader = file.reader(Duration::ZERO, true).unwrap();
        let (frame, _) = reader.next_video().unwrap();
        assert!(frame.width() % 2 == 0 && frame.height() % 2 == 0, "{}×{}", frame.width(), frame.height());
        assert!(frame.width() >= 852 && frame.height() == 480, "{}×{}", frame.width(), frame.height());
        assert!(reader.next_audio().is_none());
    }

    #[test]
    fn frames_have_the_display_size_not_the_decoder_padding() {
        // H.264 codifica en macrobloques de 16: 360 filas viajan como 368 y el
        // decodificador marca la imagen útil con la apertura.
        let file = VideoFile::open(&data("patron-360p.mp4")).unwrap();
        assert_eq!(file.size(), Some((640, 360)));
        let mut reader = file.reader(Duration::ZERO, true).unwrap();
        let (frame, _) = reader.next_video().unwrap();
        assert_eq!((frame.width(), frame.height()), (640, 360));
    }

    #[test]
    fn audio_plays_when_the_video_cannot_be_decoded() {
        // Windows no trae decodificador de ProRes (como el HEVC sin su extensión).
        let file = VideoFile::open(&data("prores-con-audio.mov")).unwrap();
        assert!(!file.has_video() && file.has_audio());
        assert_eq!(file.size(), Some((160, 120)));
        let mut reader = file.reader(Duration::ZERO, true).expect("abre aunque la imagen no se pueda decodificar");
        assert!(reader.next_video().is_none());
        let mut peak = 0f32;
        while let Some((block, _)) = reader.next_audio() {
            peak = block.iter().fold(peak, |p, s| p.max(s.abs()));
        }
        assert!(peak > 0.05, "audio en silencio: {peak}");
    }

    #[test]
    fn rotated_videos_come_upright() {
        // Grabado en horizontal (320×240, marca roja arriba a la izquierda) y
        // marcado para verse girado, como los vídeos verticales de un móvil.
        // ffmpeg lo muestra a 240×320 con la marca abajo a la izquierda.
        let file = VideoFile::open(&data("patron-girado.mp4")).unwrap();
        assert_eq!(file.size(), Some((240, 320)));
        let mut reader = file.reader(Duration::ZERO, true).unwrap();
        let (frame, _) = reader.next_video().unwrap();
        assert_eq!((frame.width(), frame.height()), (240, 320));
        let (luma, _) = frame.read_nv12().unwrap();
        let y = |x: usize, row: usize| luma[row * 240 + x];
        assert!(y(20, 300) > 60, "falta la marca abajo a la izquierda: {}", y(20, 300));
        assert!(y(20, 20) < 30 && y(200, 300) < 30, "marca fuera de sitio: {} {}", y(20, 20), y(200, 300));
    }

    #[test]
    fn missing_file_is_an_error() {
        assert!(VideoFile::open(&data("no-existe.mp4")).is_err());
    }
}
