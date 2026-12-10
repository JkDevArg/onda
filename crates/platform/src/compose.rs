// SPDX-License-Identifier: GPL-3.0-only
//! Composición en la GPU con Direct3D 11 (port del compositor Metal de Midulive).
//!
//! Cada capa es un quad. El mismo shader escribe directamente en el destino:
//! en un NV12 dibuja dos pases (plano Y y plano CbCr, con vistas R8 y R8G8 de la
//! misma textura), así que no hay lienzo intermedio ni copias; en un BGRA (la
//! vista previa) dibuja uno. La mezcla es «source-over» con color
//! premultiplicado en el espacio del destino, como el original.

use crate::cv::{PixelBuffer, PixelFormat};
use crate::d3d::gpu;
use std::sync::OnceLock;
use windows::core::BOOL;
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::{
    D3D_SRV_DIMENSION_TEXTURE2D, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BLEND_DESC,
    D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD, D3D11_BUFFER_DESC, D3D11_COLOR_WRITE_ENABLE_ALL,
    D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_WRITE, D3D11_CULL_NONE, D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR,
    D3D11_MAP_WRITE_DISCARD, D3D11_MAPPED_SUBRESOURCE, D3D11_QUERY_DESC, D3D11_QUERY_EVENT, D3D11_RASTERIZER_DESC,
    D3D11_RENDER_TARGET_BLEND_DESC, D3D11_RENDER_TARGET_VIEW_DESC, D3D11_RENDER_TARGET_VIEW_DESC_0,
    D3D11_RTV_DIMENSION_TEXTURE2D, D3D11_SAMPLER_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC,
    D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_RTV, D3D11_TEX2D_SRV, D3D11_TEXTURE_ADDRESS_CLAMP,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT, ID3D11BlendState, ID3D11Buffer,
    ID3D11PixelShader, ID3D11Query, ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11SamplerState,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::core::{PCSTR, s};

const HLSL: &str = include_str!("compose.hlsl");

/// Uniformes de una capa: espejo exacto del `cbuffer Uniforms` de
/// `compose.hlsl` (nueve registros de 16 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LayerUniforms {
    /// Esquinas en clip space: x0, y0 (arriba-izq), x1, y1 (abajo-der).
    pub rect: [f32; 4],
    /// Color sólido (origen 0).
    pub color: [f32; 4],
    /// y_offset, y_scale, c_scale, opacidad.
    pub decode: [f32; 4],
    /// Parte visible de la textura (recorte): u0, v0, u1, v1.
    pub region: [f32; 4],
    /// Origen (0 color, 1 BGRA, 2 NV12), color origen (bit0 = BT.709),
    /// plano destino (lo pone `Composer::draw`), flags destino (bit0 = 709, bit1 = rango vídeo).
    pub modes: [i32; 4],
    /// Forma en px de destino: ancho, alto, radio de las esquinas, grosor del borde.
    pub shape: [f32; 4],
    /// Quad en px de destino: ancho, alto; sombra: desenfoque (px), opacidad.
    pub quad: [f32; 4],
    /// Color del borde (rgb).
    pub border: [f32; 4],
    /// x: recortar a la forma, y: máscara de persona (textura 2), z: capa de sombra, w: hay recorte de UV.
    pub fx: [i32; 4],
}

/// Tipo de una textura que lee un shader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextureKind {
    Bgra8,
    R8,
    Rg8,
}

impl TextureKind {
    fn dxgi(self) -> DXGI_FORMAT {
        match self {
            TextureKind::Bgra8 => DXGI_FORMAT_B8G8R8A8_UNORM,
            TextureKind::R8 => DXGI_FORMAT_R8_UNORM,
            TextureKind::Rg8 => DXGI_FORMAT_R8G8_UNORM,
        }
    }
}

/// Un plano de un frame (o una textura intermedia) listo para leer en un shader.
/// Clonarlo es barato; mantiene viva la memoria de la GPU que lee.
#[derive(Clone)]
pub struct Texture {
    view: ID3D11ShaderResourceView,
    width: u32,
    height: u32,
    kind: TextureKind,
}

impl Texture {
    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn kind(&self) -> TextureKind {
        self.kind
    }
}

/// Vistas de un frame para el compositor: se crean la primera vez que se usan
/// y viven lo que el frame (los pools los reutilizan con sus vistas).
pub(crate) struct Views {
    planes: [Option<Texture>; 2],
    targets: [Option<ID3D11RenderTargetView>; 2],
}

/// (formato de la vista, tipo, divisor del tamaño) de cada plano de `format`.
fn plane_layout(format: PixelFormat) -> [Option<(DXGI_FORMAT, Option<TextureKind>, u32)>; 2] {
    match format {
        PixelFormat::Bgra8 => [Some((DXGI_FORMAT_B8G8R8A8_UNORM, Some(TextureKind::Bgra8), 1)), None],
        PixelFormat::R8 => [Some((DXGI_FORMAT_R8_UNORM, Some(TextureKind::R8), 1)), None],
        PixelFormat::Nv12Video | PixelFormat::Nv12Full => [
            Some((DXGI_FORMAT_R8_UNORM, Some(TextureKind::R8), 1)),
            Some((DXGI_FORMAT_R8G8_UNORM, Some(TextureKind::Rg8), 2)),
        ],
        PixelFormat::Rgba16f => [Some((DXGI_FORMAT_R16G16B16A16_FLOAT, None, 1)), None],
    }
}

fn shader_view(texture: &ID3D11Texture2D, format: DXGI_FORMAT) -> Option<ID3D11ShaderResourceView> {
    let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 } },
    };
    let mut view = None;
    // SAFETY: descripción válida para una textura 2D de un solo mip; puntero de salida local.
    unsafe { gpu().device.CreateShaderResourceView(texture, Some(&desc), Some(&mut view)) }
        .map_err(|e| log::warn!("No se pudo crear una vista de lectura {format:?}: {e}"))
        .ok()?;
    view
}

fn target_view(texture: &ID3D11Texture2D, format: DXGI_FORMAT) -> Option<ID3D11RenderTargetView> {
    let desc = D3D11_RENDER_TARGET_VIEW_DESC {
        Format: format,
        ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 } },
    };
    let mut view = None;
    // SAFETY: descripción válida para una textura 2D; puntero de salida local.
    unsafe { gpu().device.CreateRenderTargetView(texture, Some(&desc), Some(&mut view)) }
        .map_err(|e| log::warn!("No se pudo crear una vista de destino {format:?}: {e}"))
        .ok()?;
    view
}

impl Views {
    /// En un NV12, la vista R8 es el plano Y y la R8G8 el CbCr (a media resolución).
    pub(crate) fn new(texture: &ID3D11Texture2D, format: PixelFormat, width: usize, height: usize) -> Views {
        let mut views = Views { planes: [None, None], targets: [None, None] };
        for (i, layout) in plane_layout(format).into_iter().enumerate() {
            let Some((dxgi, kind, div)) = layout else { continue };
            if let Some(kind) = kind {
                views.planes[i] = shader_view(texture, dxgi).map(|view| Texture {
                    view,
                    width: width as u32 / div,
                    height: height as u32 / div,
                    kind,
                });
            }
            views.targets[i] = target_view(texture, dxgi);
        }
        views
    }

    pub(crate) fn plane(&self, index: usize) -> Option<Texture> {
        self.planes.get(index)?.clone()
    }
}

/// Textura intermedia que es destino de una reducción previa.
pub struct Scratch {
    texture: Texture,
    target: ID3D11RenderTargetView,
}

impl Scratch {
    pub fn new(kind: TextureKind, width: u32, height: u32) -> Option<Scratch> {
        if width == 0 || height == 0 || width > 16384 || height > 16384 {
            return None;
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: kind.dxgi(),
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        // SAFETY: descripción válida y puntero de salida local.
        unsafe { gpu().device.CreateTexture2D(&desc, None, Some(&mut texture)) }.ok()?;
        let texture: ID3D11Texture2D = texture?;
        let view = shader_view(&texture, kind.dxgi())?;
        let target = target_view(&texture, kind.dxgi())?;
        Some(Scratch { texture: Texture { view, width, height, kind }, target })
    }

    pub fn texture(&self) -> &Texture {
        &self.texture
    }
}

/// Una capa para [`Composer::draw`]: uniformes y texturas (plano principal,
/// croma y máscara de la persona).
pub struct DrawLayer<'a> {
    pub uniforms: LayerUniforms,
    pub textures: [Option<&'a Texture>; 3],
}

/// Shaders y estados del compositor (uno por proceso, en la GPU compartida).
pub struct Composer {
    layer_vs: ID3D11VertexShader,
    layer_ps: ID3D11PixelShader,
    box_vs: ID3D11VertexShader,
    box_ps: ID3D11PixelShader,
    uniforms: ID3D11Buffer,
    params: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    /// «Source-over» con color premultiplicado.
    blend: ID3D11BlendState,
    raster: ID3D11RasterizerState,
}

// SAFETY: los objetos de un dispositivo D3D11 son de uso libre entre hilos; el
// contexto inmediato se usa sólo dentro de `Gpu::lock`.
unsafe impl Send for Composer {}
// SAFETY: ídem; `Composer` no tiene estado mutable propio.
unsafe impl Sync for Composer {}

/// El compositor del proceso: compila los shaders la primera vez.
pub fn composer() -> Result<&'static Composer, String> {
    static COMPOSER: OnceLock<Result<Composer, String>> = OnceLock::new();
    COMPOSER
        .get_or_init(|| {
            let start = std::time::Instant::now();
            let composer = Composer::new();
            match &composer {
                Ok(_) => log::info!("Compositor Direct3D 11 listo en {:.1} ms", start.elapsed().as_secs_f64() * 1000.0),
                Err(e) => log::error!("Compositor Direct3D 11: {e}"),
            }
            composer
        })
        .as_ref()
        .map_err(Clone::clone)
}

fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: el blob es dueño de `GetBufferSize()` bytes en `GetBufferPointer()`
    // y vive al menos lo que el préstamo devuelto.
    unsafe { std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize()) }
}

fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob, String> {
    let (mut code, mut errors) = (None, None);
    // SAFETY: el código fuente vive durante la llamada; nombres terminados en
    // NUL (`s!`); punteros de salida locales.
    let result = unsafe {
        D3DCompile(
            HLSL.as_ptr().cast(),
            HLSL.len(),
            s!("compose.hlsl"),
            None,
            None,
            entry,
            target,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    match (result, code) {
        (Ok(()), Some(code)) => Ok(code),
        (result, _) => {
            let detail = errors.as_ref().map(|e| String::from_utf8_lossy(blob_bytes(e)).into_owned());
            // SAFETY: `entry` es un literal `s!` terminado en NUL.
            let name = unsafe { entry.to_string() }.unwrap_or_default();
            Err(format!("no compila {name}: {}", detail.unwrap_or_else(|| format!("{result:?}"))))
        }
    }
}

fn constant_buffer(size: usize) -> Result<ID3D11Buffer, String> {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: size as u32,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let mut buffer = None;
    // SAFETY: descripción válida (tamaño múltiplo de 16) y puntero de salida local.
    unsafe { gpu().device.CreateBuffer(&desc, None, Some(&mut buffer)) }.map_err(|e| e.to_string())?;
    buffer.ok_or_else(|| "CreateBuffer sin resultado".into())
}

impl Composer {
    fn new() -> Result<Composer, String> {
        let device = &gpu().device;
        let (mut layer_vs, mut layer_ps, mut box_vs, mut box_ps) = (None, None, None, None);
        let (lvs, lps) = (compile(s!("layer_vs"), s!("vs_5_0"))?, compile(s!("layer_ps"), s!("ps_5_0"))?);
        let (bvs, bps) = (compile(s!("box_vs"), s!("vs_5_0"))?, compile(s!("box_ps"), s!("ps_5_0"))?);
        let blend_desc = D3D11_BLEND_DESC {
            AlphaToCoverageEnable: false.into(),
            IndependentBlendEnable: false.into(),
            RenderTarget: [D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            }; 8],
        };
        let sampler_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            MipLODBias: 0.0,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            BorderColor: [0.0; 4],
            MinLOD: 0.0,
            MaxLOD: 0.0,
        };
        let raster_desc = D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_SOLID,
            CullMode: D3D11_CULL_NONE,
            DepthClipEnable: true.into(),
            ..Default::default()
        };
        let (mut blend, mut sampler, mut raster) = (None, None, None);
        // SAFETY: bytecode recién compilado, descripciones válidas y punteros de salida locales.
        unsafe {
            device.CreateVertexShader(blob_bytes(&lvs), None, Some(&mut layer_vs)).map_err(|e| e.to_string())?;
            device.CreatePixelShader(blob_bytes(&lps), None, Some(&mut layer_ps)).map_err(|e| e.to_string())?;
            device.CreateVertexShader(blob_bytes(&bvs), None, Some(&mut box_vs)).map_err(|e| e.to_string())?;
            device.CreatePixelShader(blob_bytes(&bps), None, Some(&mut box_ps)).map_err(|e| e.to_string())?;
            device.CreateBlendState(&blend_desc, Some(&mut blend)).map_err(|e| e.to_string())?;
            device.CreateSamplerState(&sampler_desc, Some(&mut sampler)).map_err(|e| e.to_string())?;
            device.CreateRasterizerState(&raster_desc, Some(&mut raster)).map_err(|e| e.to_string())?;
        }
        let missing = || "Direct3D no devolvió el objeto".to_string();
        Ok(Composer {
            layer_vs: layer_vs.ok_or_else(missing)?,
            layer_ps: layer_ps.ok_or_else(missing)?,
            box_vs: box_vs.ok_or_else(missing)?,
            box_ps: box_ps.ok_or_else(missing)?,
            uniforms: constant_buffer(std::mem::size_of::<LayerUniforms>())?,
            params: constant_buffer(16)?,
            sampler: sampler.ok_or_else(missing)?,
            blend: blend.ok_or_else(missing)?,
            raster: raster.ok_or_else(missing)?,
        })
    }

    /// Copia `value` en un constant buffer dinámico. Dentro de `Gpu::lock`.
    fn upload<T: Copy>(&self, buffer: &ID3D11Buffer, value: &T) -> bool {
        let context = &gpu().context;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: el buffer mide al menos `size_of::<T>()` (se crea con ese tamaño)
        // y se escribe dentro del mapa, que se cierra antes de usarlo.
        unsafe {
            if context.Map(buffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped)).is_err() {
                return false;
            }
            std::ptr::copy_nonoverlapping(value as *const T as *const u8, mapped.pData as *mut u8, std::mem::size_of::<T>());
            context.Unmap(buffer, 0);
        }
        true
    }

    /// Dibuja `layers` en `target`, que antes se borra con `clear` (ya en el
    /// espacio del destino: [Y, Cb, Cr] en un NV12, [R, G, B] en un BGRA).
    pub fn draw(&self, target: &PixelBuffer, clear: [f32; 3], layers: &[DrawLayer<'_>]) -> bool {
        let views = target.views();
        let (w, h) = (target.width() as f32, target.height() as f32);
        let passes: Vec<(&ID3D11RenderTargetView, i32, [f32; 4], f32, f32)> = match target.format() {
            PixelFormat::Nv12Video | PixelFormat::Nv12Full => {
                let (Some(y), Some(c)) = (&views.targets[0], &views.targets[1]) else { return false };
                vec![(y, 1, [clear[0], 0.0, 0.0, 1.0], w, h), (c, 2, [clear[1], clear[2], 0.0, 1.0], w / 2.0, h / 2.0)]
            }
            PixelFormat::Bgra8 | PixelFormat::Rgba16f => {
                let Some(rgb) = &views.targets[0] else { return false };
                vec![(rgb, 3, [clear[0], clear[1], clear[2], 1.0], w, h)]
            }
            PixelFormat::R8 => return false,
        };
        let gpu = gpu();
        let _sequence = gpu.lock();
        let context = &gpu.context;
        // SAFETY: todos los objetos son del mismo dispositivo; el contexto se usa
        // dentro de `Gpu::lock`; los slices de vistas viven durante cada llamada.
        unsafe {
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.IASetInputLayout(None);
            context.VSSetShader(&self.layer_vs, None);
            context.PSSetShader(&self.layer_ps, None);
            let uniforms = [Some(self.uniforms.clone())];
            context.VSSetConstantBuffers(0, Some(&uniforms));
            context.PSSetConstantBuffers(0, Some(&uniforms));
            context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            context.OMSetBlendState(&self.blend, None, u32::MAX);
            context.RSSetState(&self.raster);
            for (view, plane, clear, width, height) in passes {
                context.OMSetRenderTargets(Some(&[Some(view.clone())]), None);
                context.ClearRenderTargetView(view, &clear);
                context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: width,
                    Height: height,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }]));
                for layer in layers {
                    let mut uniforms = layer.uniforms;
                    uniforms.modes[2] = plane;
                    if !self.upload(&self.uniforms, &uniforms) {
                        continue;
                    }
                    let [t0, t1, t2] = layer.textures;
                    let srv = |t: Option<&Texture>| t.map(|t| t.view.clone());
                    context.PSSetShaderResources(0, Some(&[srv(t0), srv(t1.or(t0)), srv(t2)]));
                    context.Draw(6, 0);
                }
            }
            // Ningún recurso queda enlazado: el siguiente uso (codificar, leer) no choca.
            context.OMSetRenderTargets(None, None);
            context.PSSetShaderResources(0, Some(&[None, None, None]));
        }
        true
    }

    /// Reduce `src` por bloques de `n`×`n` texels en `dst`.
    pub fn reduce(&self, src: &Texture, dst: &Scratch, n: u32) -> bool {
        let (w, h) = (dst.texture.width, dst.texture.height);
        let gpu = gpu();
        let _sequence = gpu.lock();
        let context = &gpu.context;
        if !self.upload(&self.params, &[n as f32, w as f32, h as f32, 0.0]) {
            return false;
        }
        // SAFETY: como en `draw`.
        unsafe {
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.IASetInputLayout(None);
            context.VSSetShader(&self.box_vs, None);
            context.PSSetShader(&self.box_ps, None);
            context.PSSetConstantBuffers(1, Some(&[Some(self.params.clone())]));
            context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            context.OMSetBlendState(None, None, u32::MAX);
            context.RSSetState(&self.raster);
            context.OMSetRenderTargets(Some(&[Some(dst.target.clone())]), None);
            context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: w as f32,
                Height: h as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
            context.PSSetShaderResources(0, Some(&[Some(src.view.clone())]));
            context.Draw(3, 0);
            context.OMSetRenderTargets(None, None);
            context.PSSetShaderResources(0, Some(&[None]));
        }
        true
    }

    /// Marca el final de lo enviado hasta ahora y lo pone en marcha en la GPU.
    pub fn fence(&self) -> Option<Fence> {
        let gpu = gpu();
        let desc = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
        let mut query = None;
        // SAFETY: descripción válida y puntero de salida local; contexto dentro de `Gpu::lock`.
        unsafe {
            gpu.device.CreateQuery(&desc, Some(&mut query)).ok()?;
            let query: ID3D11Query = query?;
            let _sequence = gpu.lock();
            gpu.context.End(&query);
            gpu.context.Flush();
            Some(Fence(query))
        }
    }
}

/// Fin de un envío a la GPU.
pub struct Fence(ID3D11Query);

// SAFETY: una consulta D3D11 se puede leer desde cualquier hilo (el contexto
// inmediato está protegido para varios hilos).
unsafe impl Send for Fence {}

impl Fence {
    /// Espera a que la GPU termine el envío: primero cede el hilo unas veces
    /// (suele bastar) y luego duerme 100 µs entre consultas. `false` si no
    /// termina en 2 s (dispositivo perdido).
    pub fn wait(self) -> bool {
        let context = &gpu().context;
        let start = std::time::Instant::now();
        for attempt in 0u32.. {
            let mut done = BOOL(0);
            // SAFETY: `done` es un BOOL local del tamaño que se indica.
            let result = unsafe {
                context.GetData(&self.0, Some(&mut done as *mut BOOL as *mut _), std::mem::size_of::<BOOL>() as u32, 0)
            };
            if result.is_err() {
                return false;
            }
            if done.as_bool() {
                return true;
            }
            if start.elapsed() > std::time::Duration::from_secs(2) {
                log::warn!("La GPU no terminó un envío en 2 s");
                return false;
            }
            if attempt < 64 {
                std::thread::yield_now();
            } else {
                crate::process::precise_sleep(std::time::Duration::from_micros(100));
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cv::{BufferPool, ColorMatrix, PixelFormat};

    const FULL: [f32; 4] = [0.0, 0.0, 1.0, 1.0];
    /// Destino de programa: BT.709, rango vídeo.
    const PROGRAM: i32 = 0b11;
    /// Negro de rango vídeo: [Y, Cb, Cr].
    const VIDEO_BLACK: [f32; 3] = [16.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0];

    /// Capa que cubre (x, y, w, h) px de un destino de `size` px.
    fn at(size: (f32, f32), (x, y, w, h): (f32, f32, f32, f32), flags: i32) -> LayerUniforms {
        LayerUniforms {
            rect: [x / size.0 * 2.0 - 1.0, 1.0 - y / size.1 * 2.0, (x + w) / size.0 * 2.0 - 1.0, 1.0 - (y + h) / size.1 * 2.0],
            decode: [0.0, 1.0, 1.0, 1.0],
            region: FULL,
            modes: [0, 1, 0, flags],
            quad: [w, h, 0.0, 0.0],
            ..Default::default()
        }
    }

    fn solid(size: (f32, f32), rgb: [f32; 3], opacity: f32, flags: i32) -> LayerUniforms {
        let mut u = at(size, (0.0, 0.0, size.0, size.1), flags);
        u.color = [rgb[0], rgb[1], rgb[2], 1.0];
        u.decode[3] = opacity;
        u
    }

    fn frame(w: u32, h: u32, format: PixelFormat) -> PixelBuffer {
        BufferPool::new(w, h, format, ColorMatrix::Bt709).unwrap().next().unwrap()
    }

    fn draw(target: &PixelBuffer, clear: [f32; 3], layers: &[DrawLayer<'_>]) {
        let composer = composer().expect("compositor");
        assert!(composer.draw(target, clear, layers), "draw");
        assert!(composer.fence().expect("fence").wait(), "la GPU termina");
    }

    fn near(actual: u8, expected: u8, what: &str) {
        assert!(actual.abs_diff(expected) <= 1, "{what}: {actual}, se esperaba {expected}");
    }

    fn nv12_of(rgb: [f32; 3]) -> (u8, u8, u8) {
        let out = frame(64, 64, PixelFormat::Nv12Video);
        let layer = solid((64.0, 64.0), rgb, 1.0, PROGRAM);
        draw(&out, VIDEO_BLACK, &[DrawLayer { uniforms: layer, textures: [None, None, None] }]);
        let (y, uv) = out.read_nv12().unwrap();
        (y[32 * 64 + 32], uv[16 * 64 + 32], uv[16 * 64 + 33])
    }

    #[test]
    fn solid_red_to_nv12_bt709() {
        let (y, u, v) = nv12_of([1.0, 0.0, 0.0]);
        near(y, 63, "Y");
        near(u, 102, "Cb");
        near(v, 240, "Cr");
    }

    #[test]
    fn solid_white_and_black_ranges() {
        let (y, u, v) = nv12_of([1.0, 1.0, 1.0]);
        near(y, 235, "Y blanco");
        near(u, 128, "Cb blanco");
        near(v, 128, "Cr blanco");
        let (y, u, v) = nv12_of([0.0, 0.0, 0.0]);
        near(y, 16, "Y negro");
        near(u, 128, "Cb negro");
        near(v, 128, "Cr negro");
    }

    fn pixel(image: &crate::cv::CpuImage, x: usize, y: usize) -> [u8; 4] {
        let at = (y * image.width as usize + x) * 4;
        image.bgra[at..at + 4].try_into().unwrap()
    }

    #[test]
    fn layer_is_placed_at_rect() {
        let green = PixelBuffer::from_bgra(16, 16, &[0, 255, 0, 255].repeat(16 * 16)).unwrap();
        let plane = green.plane(0).expect("plano BGRA");
        let preview = frame(32, 32, PixelFormat::Bgra8);
        let mut layer = at((32.0, 32.0), (8.0, 8.0, 16.0, 16.0), 0);
        layer.modes[0] = 1;
        draw(&preview, [0.0; 3], &[DrawLayer { uniforms: layer, textures: [Some(&plane), None, None] }]);
        let image = preview.read_bgra().unwrap();
        assert_eq!(pixel(&image, 16, 16), [0, 255, 0, 255]);
        assert_eq!(pixel(&image, 2, 2), [0, 0, 0, 255]);
        assert_eq!(pixel(&image, 25, 25), [0, 0, 0, 255]);
    }

    /// La mezcla es en el espacio del destino (sRGB con gamma), como Midulive:
    /// blanco al 50 % sobre negro da 50 % de 255.
    #[test]
    fn opacity_half_blends() {
        let preview = frame(16, 16, PixelFormat::Bgra8);
        let layer = solid((16.0, 16.0), [1.0, 1.0, 1.0], 0.5, 0);
        draw(&preview, [0.0; 3], &[DrawLayer { uniforms: layer, textures: [None, None, None] }]);
        let [b, g, r, a] = pixel(&preview.read_bgra().unwrap(), 8, 8);
        for (c, name) in [(b, "B"), (g, "G"), (r, "R")] {
            assert!((127..=129).contains(&c), "{name}: {c}");
        }
        assert_eq!(a, 255);
    }

    /// Un NV12 de programa leído como capa (la vista previa sale de la salida).
    #[test]
    fn nv12_layer_reads_back_as_rgb() {
        let program = frame(32, 32, PixelFormat::Nv12Video);
        let red = solid((32.0, 32.0), [1.0, 0.0, 0.0], 1.0, PROGRAM);
        draw(&program, VIDEO_BLACK, &[DrawLayer { uniforms: red, textures: [None, None, None] }]);
        let (y, c) = (program.plane(0).expect("Y"), program.plane(1).expect("CbCr"));
        assert_eq!((y.kind(), c.kind(), c.width(), c.height()), (TextureKind::R8, TextureKind::Rg8, 16, 16));
        let preview = frame(32, 32, PixelFormat::Bgra8);
        let mut layer = at((32.0, 32.0), (0.0, 0.0, 32.0, 32.0), 0);
        // NV12 BT.709 de rango vídeo.
        layer.modes = [2, 1, 0, 0];
        layer.decode = [16.0 / 255.0, 255.0 / 219.0, 255.0 / 224.0, 1.0];
        draw(&preview, [0.0; 3], &[DrawLayer { uniforms: layer, textures: [Some(&y), Some(&c), None] }]);
        let [b, g, r, _] = pixel(&preview.read_bgra().unwrap(), 16, 16);
        assert!(r >= 250 && g <= 4 && b <= 4, "rojo: {r} {g} {b}");
    }

    /// Columnas de 1 px reducidas 4× por bloques dan un gris uniforme.
    #[test]
    fn box_reduction_averages_blocks() {
        let stripes: Vec<u8> = (0..64 * 8).flat_map(|i| if i % 2 == 0 { [255; 4] } else { [0, 0, 0, 255] }).collect();
        let lines = PixelBuffer::from_bgra(64, 8, &stripes).unwrap();
        let reduced = Scratch::new(TextureKind::Bgra8, 16, 2).expect("textura intermedia");
        let composer = composer().expect("compositor");
        assert!(composer.reduce(&lines.plane(0).unwrap(), &reduced, 4));
        // Se lee dibujándola en un BGRA del mismo tamaño.
        let out = frame(16, 2, PixelFormat::Bgra8);
        let mut layer = at((16.0, 2.0), (0.0, 0.0, 16.0, 2.0), 0);
        layer.modes[0] = 1;
        draw(&out, [0.0; 3], &[DrawLayer { uniforms: layer, textures: [Some(reduced.texture()), None, None] }]);
        let image = out.read_bgra().unwrap();
        for x in 0..16 {
            let [b, ..] = pixel(&image, x, 1);
            assert!((125..=130).contains(&b), "x={x}: {b}");
        }
    }
}
