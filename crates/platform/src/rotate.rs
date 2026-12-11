// SPDX-License-Identifier: GPL-3.0-only
//! Giro de frames NV12 en la GPU con el procesador de vídeo de Direct3D 11.
//!
//! Los vídeos verticales de un móvil se graban en horizontal y el archivo dice
//! cuánto hay que girarlos para verlos (`MF_MT_VIDEO_ROTATION`). El lector de
//! Media Foundation no los gira: aquí se giran al copiarlos del decodificador,
//! así el resto del programa recibe el frame ya derecho.

use crate::cv::{BufferPool, ColorMatrix, PixelBuffer, PixelFormat};
use crate::d3d::gpu;
use anyhow::Context;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_RATIONAL};
use windows::Win32::Media::MediaFoundation::{IMFDXGIBuffer, IMFSample};
use windows::core::Interface;

/// Gira frames de `width`×`height` (la parte visible del decodificador).
pub(crate) struct Rotator {
    video: ID3D11VideoDevice,
    context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    pool: BufferPool,
}

// SAFETY: las interfaces de vídeo de D3D11 son libres de hilo como el
// dispositivo (creado multihilo); el contexto se usa con `gpu().lock()`.
unsafe impl Send for Rotator {}

/// Giro del procesador para enderezar un vídeo marcado con `degrees`
/// (`MF_MT_VIDEO_ROTATION`): los dos cuentan en sentido horario, así que es el
/// mismo. `None` si no hay que girar.
fn rotation_for(degrees: u32) -> Option<D3D11_VIDEO_PROCESSOR_ROTATION> {
    match degrees {
        90 => Some(D3D11_VIDEO_PROCESSOR_ROTATION_90),
        180 => Some(D3D11_VIDEO_PROCESSOR_ROTATION_180),
        270 => Some(D3D11_VIDEO_PROCESSOR_ROTATION_270),
        _ => None,
    }
}

/// Espacio de color igual a la entrada y a la salida: sólo se gira.
fn color_space(format: PixelFormat, matrix: ColorMatrix) -> D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
    let bt709 = u32::from(matrix != ColorMatrix::Bt601);
    let nominal = if format == PixelFormat::Nv12Full { 2 } else { 1 }; // 0-255 o 16-235
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: (bt709 << 2) | (nominal << 4) }
}

impl Rotator {
    /// `None` si el archivo no pide giro; error si la GPU no sabe girar.
    pub(crate) fn new(
        degrees: u32,
        (width, height): (u32, u32),
        format: PixelFormat,
        matrix: ColorMatrix,
    ) -> anyhow::Result<Option<Rotator>> {
        let Some(rotation) = rotation_for(degrees) else { return Ok(None) };
        let (out_w, out_h) = if degrees == 180 { (width, height) } else { (height, width) };
        let gpu = gpu();
        // SAFETY: llamadas COM sobre el dispositivo compartido con descriptores locales.
        unsafe {
            let video: ID3D11VideoDevice = gpu.device.cast().context("sin dispositivo de vídeo D3D11")?;
            let context: ID3D11VideoContext = gpu.context.cast().context("sin contexto de vídeo D3D11")?;
            let rate = DXGI_RATIONAL { Numerator: 30, Denominator: 1 };
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: width,
                InputHeight: height,
                OutputFrameRate: rate,
                OutputWidth: out_w,
                OutputHeight: out_h,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let enumerator = video.CreateVideoProcessorEnumerator(&desc)?;
            let mut caps = D3D11_VIDEO_PROCESSOR_CAPS::default();
            enumerator.GetVideoProcessorCaps(&mut caps)?;
            anyhow::ensure!(
                caps.FeatureCaps & D3D11_VIDEO_PROCESSOR_FEATURE_CAPS_ROTATION.0 as u32 != 0,
                "la GPU no gira vídeo"
            );
            let support = enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_NV12)?;
            let both = (D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 | D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0) as u32;
            anyhow::ensure!(support & both == both, "la GPU no procesa NV12");
            let processor = video.CreateVideoProcessor(&enumerator, 0)?;
            let pool = BufferPool::new(out_w, out_h, format, matrix).context("tamaño de frame no válido")?;
            let space = color_space(format, matrix);
            let source = RECT { left: 0, top: 0, right: width as i32, bottom: height as i32 };
            let target = RECT { left: 0, top: 0, right: out_w as i32, bottom: out_h as i32 };
            let _sequence = gpu.lock();
            context.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            context.VideoProcessorSetStreamColorSpace(&processor, 0, &space);
            context.VideoProcessorSetOutputColorSpace(&processor, &space);
            context.VideoProcessorSetStreamRotation(&processor, 0, true, rotation);
            context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&source));
            context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&target));
            context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&target));
            Ok(Some(Rotator { video, context, enumerator, processor, pool }))
        }
    }

    /// El frame de `sample` girado; error si no está en la GPU.
    pub(crate) fn rotate(&self, sample: &IMFSample) -> anyhow::Result<PixelBuffer> {
        let out = self.pool.next().context("sin texturas libres")?;
        // SAFETY: llamadas COM con descriptores locales; la vista de entrada se
        // suelta a mano porque la estructura del stream la guarda en ManuallyDrop.
        unsafe {
            let dxgi = sample.GetBufferByIndex(0)?.cast::<IMFDXGIBuffer>().context("frame en memoria")?;
            let mut texture: *mut std::ffi::c_void = std::ptr::null_mut();
            dxgi.GetResource(&ID3D11Texture2D::IID, &mut texture)?;
            let texture = ID3D11Texture2D::from_raw(texture);
            let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: dxgi.GetSubresourceIndex()? },
                },
            };
            let mut input = None;
            self.video.CreateVideoProcessorInputView(&texture, &self.enumerator, &input_desc, Some(&mut input))?;
            let output_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
            };
            let mut output = None;
            self.video.CreateVideoProcessorOutputView(out.texture(), &self.enumerator, &output_desc, Some(&mut output))?;
            let output = output.context("sin vista de salida")?;
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: std::mem::ManuallyDrop::new(input),
                ..Default::default()
            };
            let result = {
                let gpu = gpu();
                let _sequence = gpu.lock();
                self.context.VideoProcessorBlt(&self.processor, &output, 0, std::slice::from_ref(&stream))
            };
            std::mem::ManuallyDrop::drop(&mut stream.pInputSurface);
            result?;
            Ok(out)
        }
    }
}
