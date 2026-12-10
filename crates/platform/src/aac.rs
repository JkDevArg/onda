// SPDX-License-Identifier: GPL-3.0-only
//! Codificador AAC-LC sobre el MFT AAC de Media Foundation (el de Microsoft,
//! incluido en Windows). Misma API que el de AudioToolbox del original.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;

/// Codificador AAC-LC que entrega frames crudos (sin ADTS).
pub struct AacEncoder {
    transform: IMFTransform,
    channels: u32,
    frames_per_packet: u32,
    in_rate: u32,
    out_rate: u32,
    output_size: u32,
    /// Conversión de frecuencia (lineal) cuando `in_rate != out_rate`.
    resampler: Resampler,
    pcm16: Vec<u8>,
    /// Frames entregados al MFT (su reloj de entrada).
    fed_frames: u64,
    /// Paquetes que el MFT ya entregó y aún no se han devuelto (uno por llamada).
    ready: VecDeque<Vec<u8>>,
    out: Vec<u8>,
}

// SAFETY: el MFT AAC es un objeto de apartamento libre (MTA); el codificador
// sólo se usa desde un hilo a la vez (`&mut self`).
unsafe impl Send for AacEncoder {}

/// Código de error de parámetros (como `paramErr` de AudioToolbox).
pub const PARAM_ERROR: i32 = -50;

/// Bitrates que acepta el MFT AAC de Microsoft (bytes por segundo).
const AAC_BYTE_RATES: [u32; 4] = [12_000, 16_000, 20_000, 24_000];

fn hr(e: windows::core::Error) -> i32 {
    e.code().0
}

/// El bitrate admitido más cercano a `bitrate_bps`.
fn byte_rate(bitrate_bps: u32) -> u32 {
    let wanted = bitrate_bps / 8;
    *AAC_BYTE_RATES.iter().min_by_key(|r| r.abs_diff(wanted)).unwrap_or(&20_000)
}

#[derive(Default)]
struct Resampler {
    /// Posición de la siguiente muestra de salida, en muestras de entrada.
    pos: f64,
    /// Último frame del bloque anterior (para interpolar en el borde).
    previous: Vec<f32>,
}

impl Resampler {
    /// Interpolación lineal de `input` (intercalado) de `from` a `to` Hz.
    fn process(&mut self, input: &[f32], channels: usize, from: u32, to: u32, out: &mut Vec<f32>) {
        out.clear();
        let frames = input.len() / channels;
        if self.previous.len() != channels {
            self.previous = input[..channels].to_vec();
        }
        let step = f64::from(from) / f64::from(to);
        // `pos` es relativa al primer frame de `input`; -1 es `previous`.
        while self.pos < frames as f64 - 1.0 + 1e-9 {
            let i = self.pos.floor();
            let t = (self.pos - i) as f32;
            let i = i as isize;
            for c in 0..channels {
                let a = if i < 0 { self.previous[c] } else { input[i as usize * channels + c] };
                let b = if i + 1 < frames as isize { input[(i + 1) as usize * channels + c] } else { a };
                out.push(a + (b - a) * t);
            }
            self.pos += step;
        }
        self.pos -= frames as f64;
        self.previous.copy_from_slice(&input[(frames - 1) * channels..]);
    }
}

fn find_encoder() -> windows::core::Result<IMFActivate> {
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Audio, guidSubtype: MFAudioFormat_PCM };
    let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Audio, guidSubtype: MFAudioFormat_AAC };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: punteros de salida locales; la lista se libera tras tomar sus referencias.
    unsafe {
        let flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
        MFTEnumEx(MFT_CATEGORY_AUDIO_ENCODER, flags, Some(&input), Some(&output), &mut list, &mut count)?;
        if list.is_null() {
            return Err(MF_E_TOPO_CODEC_NOT_FOUND.into());
        }
        let mut found: Vec<IMFActivate> =
            std::slice::from_raw_parts_mut(list, count as usize).iter_mut().filter_map(Option::take).collect();
        CoTaskMemFree(Some(list as *const _));
        if found.is_empty() { Err(MF_E_TOPO_CODEC_NOT_FOUND.into()) } else { Ok(found.remove(0)) }
    }
}

fn audio_type(subtype: &windows::core::GUID, rate: u32, channels: u32) -> windows::core::Result<IMFMediaType> {
    // SAFETY: atributos de un tipo recién creado.
    unsafe {
        let mt = MFCreateMediaType()?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        mt.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
        mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
        Ok(mt)
    }
}

impl AacEncoder {
    /// `frames_per_packet` es el tamaño de bloque de `encode` (1024 en AAC-LC).
    /// Si `output_rate` no es `sample_rate`, se convierte la frecuencia antes de codificar.
    pub fn new(
        sample_rate: u32,
        output_rate: u32,
        channels: u32,
        frames_per_packet: u32,
        bitrate_bps: u32,
    ) -> Result<Self, i32> {
        if !(8_000..=384_000).contains(&sample_rate)
            || ![44_100, 48_000].contains(&output_rate)
            || !matches!(channels, 1 | 2 | 6)
            || !(1..=4096).contains(&frames_per_packet)
        {
            return Err(PARAM_ERROR);
        }
        crate::mf::startup().map_err(|e| {
            log::error!("AAC: {e:#}");
            PARAM_ERROR
        })?;
        let rate = byte_rate(bitrate_bps);
        if rate * 8 != bitrate_bps {
            log::info!("AAC: {} kbps no es un bitrate del codificador de Windows; se usa {} kbps", bitrate_bps / 1000, rate * 8 / 1000);
        }
        // SAFETY: llamadas COM sobre objetos recién creados.
        unsafe {
            let transform: IMFTransform = find_encoder().map_err(hr)?.ActivateObject().map_err(hr)?;
            let output = audio_type(&MFAudioFormat_AAC, output_rate, channels).map_err(hr)?;
            output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, rate).map_err(hr)?;
            // Frames crudos (sin ADTS) y AAC-LC.
            output.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0).map_err(hr)?;
            output.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29).map_err(hr)?;
            let input = audio_type(&MFAudioFormat_PCM, output_rate, channels).map_err(hr)?;
            input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, channels * 2).map_err(hr)?;
            input.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, output_rate * channels * 2).map_err(hr)?;
            transform.SetInputType(0, &input, 0).map_err(hr)?;
            transform.SetOutputType(0, &output, 0).map_err(hr)?;
            let info = transform.GetOutputStreamInfo(0).map_err(hr)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(hr)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(hr)?;
            Ok(Self {
                transform,
                channels,
                frames_per_packet,
                in_rate: sample_rate,
                out_rate: output_rate,
                output_size: info.cbSize.max(8192),
                resampler: Resampler::default(),
                pcm16: Vec::new(),
                fed_frames: 0,
                ready: VecDeque::new(),
                out: Vec::new(),
            })
        }
    }

    /// Frames de retardo del codificador. El MFT de Windows fecha el paquete k en
    /// k·1024 muestras desde la primera que recibe (medido: retiene dos bloques y
    /// el primero que entrega es el de tiempo 0), así que no hay desfase que
    /// compensar aparte de lo que retiene, que el motor ya cuenta.
    pub fn leading_frames(&self) -> u32 {
        0
    }

    /// Codifica exactamente un bloque (`frames_per_packet` frames intercalados).
    /// Devuelve un paquete AAC crudo, o `None` si el codificador aún lo retiene.
    pub fn encode(&mut self, pcm: &[f32]) -> Result<Option<&[u8]>, i32> {
        let samples = (self.frames_per_packet as usize).saturating_mul(self.channels as usize);
        if pcm.len() != samples {
            return Err(PARAM_ERROR);
        }
        let mut resampled = Vec::new();
        let input: &[f32] = if self.in_rate == self.out_rate {
            pcm
        } else {
            self.resampler.process(pcm, self.channels as usize, self.in_rate, self.out_rate, &mut resampled);
            &resampled
        };
        self.pcm16.clear();
        for s in input {
            let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            self.pcm16.extend_from_slice(&v.to_le_bytes());
        }
        if !self.pcm16.is_empty() {
            self.feed().map_err(hr)?;
        }
        Ok(self.ready.pop_front().map(|packet| {
            self.out = packet;
            self.out.as_slice()
        }))
    }

    fn feed(&mut self) -> windows::core::Result<()> {
        // SAFETY: el búfer tiene `len` bytes reservados y se escribe dentro de Lock/Unlock.
        unsafe {
            let len = self.pcm16.len() as u32;
            let buffer = MFCreateMemoryBuffer(len)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            std::ptr::copy_nonoverlapping(self.pcm16.as_ptr(), data, self.pcm16.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(len)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            let frames = u64::from(len) / (u64::from(self.channels) * 2);
            let at = |frames: u64| (frames * 10_000_000 / u64::from(self.out_rate)) as i64;
            sample.SetSampleTime(at(self.fed_frames))?;
            sample.SetSampleDuration(at(self.fed_frames + frames) - at(self.fed_frames))?;
            self.fed_frames += frames;
            if let Err(e) = self.transform.ProcessInput(0, &sample, 0) {
                if e.code() != MF_E_NOTACCEPTING {
                    return Err(e);
                }
                self.drain_outputs()?;
                self.transform.ProcessInput(0, &sample, 0)?;
            }
        }
        self.drain_outputs()
    }

    /// Recoge todos los paquetes que tenga listos el MFT.
    fn drain_outputs(&mut self) -> windows::core::Result<()> {
        loop {
            // SAFETY: búfer de salida local; la muestra se toma de ManuallyDrop y se suelta al salir.
            unsafe {
                let sample = MFCreateSample()?;
                sample.AddBuffer(&MFCreateMemoryBuffer(self.output_size)?)?;
                let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(Some(sample)),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let result = self.transform.ProcessOutput(0, &mut buffers, &mut status);
                let sample = ManuallyDrop::take(&mut buffers[0].pSample);
                drop(ManuallyDrop::take(&mut buffers[0].pEvents));
                match result {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    Err(e) => return Err(e),
                }
                let Some(sample) = sample else { continue };
                let buffer = sample.ConvertToContiguousBuffer()?;
                let mut data = std::ptr::null_mut();
                let mut len = 0u32;
                buffer.Lock(&mut data, None, Some(&mut len))?;
                let packet = std::slice::from_raw_parts(data, len as usize).to_vec();
                buffer.Unlock()?;
                if !packet.is_empty() {
                    self.ready.push_back(packet);
                }
            }
        }
    }

    /// Descarta lo que retiene el codificador (tras una discontinuidad).
    pub fn reset(&mut self) {
        // SAFETY: mensaje sin punteros.
        let _ = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
        self.ready.clear();
        self.resampler = Resampler::default();
        self.fed_frames = 0;
    }
}

impl Drop for AacEncoder {
    fn drop(&mut self) {
        // SAFETY: mensajes sin punteros.
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1 s de seno a 440 Hz, estéreo a 48 kHz, en bloques de 1024.
    fn sine_blocks(seconds: f32) -> Vec<Vec<f32>> {
        let frames = (48_000.0 * seconds) as usize;
        let samples: Vec<f32> = (0..frames)
            .flat_map(|i| {
                let s = (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5;
                [s, s]
            })
            .collect();
        samples.chunks_exact(1024 * 2).map(<[f32]>::to_vec).collect()
    }

    #[test]
    fn a_second_of_sine_gives_about_one_aac_frame_per_block() {
        let mut encoder = AacEncoder::new(48_000, 48_000, 2, 1024, 160_000).unwrap();
        let mut frames = 0;
        for block in sine_blocks(1.0) {
            if let Some(aac) = encoder.encode(&block).unwrap() {
                assert!(!aac.is_empty());
                frames += 1;
            }
        }
        assert!((40..=47).contains(&frames), "{frames} frames");
    }

    #[test]
    fn resamples_to_44100() {
        let mut encoder = AacEncoder::new(48_000, 44_100, 2, 1024, 160_000).unwrap();
        let frames = sine_blocks(4.0).iter().filter(|b| encoder.encode(b).unwrap().is_some()).count();
        // 4 s a 44,1 kHz son 172 frames AAC; el codificador retiene alguno.
        assert!((165..=173).contains(&frames), "{frames} frames");
    }

    #[test]
    fn rejects_blocks_of_another_size() {
        let mut encoder = AacEncoder::new(48_000, 48_000, 2, 1024, 160_000).unwrap();
        assert!(encoder.encode(&[0.0; 100]).is_err());
    }
}
