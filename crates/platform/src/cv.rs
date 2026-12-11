// SPDX-License-Identifier: GPL-3.0-only
//! Imágenes del motor: `PixelBuffer` (un frame en una textura Direct3D 11 de la
//! GPU compartida), `BufferPool` y `CpuImage`.
//!
//! Los frames no pasan por la CPU: captura, compositor y codificador trabajan
//! sobre las mismas texturas. Sólo `read_bgra`/`read_nv12` copian a memoria
//! (pruebas, capturas de pantalla, vista previa de respaldo y avisos).

use crate::d3d::gpu;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_FLAG, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_RESOURCE_MISC_FLAG, D3D11_RESOURCE_MISC_SHARED, D3D11_SUBRESOURCE_DATA,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_SAMPLE_DESC,
};
#[cfg(test)]
use windows::core::Interface;

/// Formato de píxel de un frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    /// 8 bits por canal, orden B, G, R, A.
    Bgra8,
    /// Y + CbCr intercalado, rango limitado (16–235).
    Nv12Video,
    /// Y + CbCr intercalado, rango completo (0–255).
    Nv12Full,
    /// Un canal de 8 bits (máscaras).
    R8,
    /// RGBA de 16 bits en coma flotante (lienzo intermedio).
    Rgba16f,
}

impl PixelFormat {
    pub fn is_planar(self) -> bool {
        matches!(self, PixelFormat::Nv12Video | PixelFormat::Nv12Full)
    }

    /// Bytes por píxel del primer plano.
    pub fn bytes_per_pixel(self) -> usize {
        match self {
            PixelFormat::Bgra8 => 4,
            PixelFormat::Nv12Video | PixelFormat::Nv12Full | PixelFormat::R8 => 1,
            PixelFormat::Rgba16f => 8,
        }
    }

    pub(crate) fn dxgi(self) -> DXGI_FORMAT {
        match self {
            PixelFormat::Bgra8 => DXGI_FORMAT_B8G8R8A8_UNORM,
            PixelFormat::Nv12Video | PixelFormat::Nv12Full => DXGI_FORMAT_NV12,
            PixelFormat::R8 => DXGI_FORMAT_R8_UNORM,
            PixelFormat::Rgba16f => DXGI_FORMAT_R16G16B16A16_FLOAT,
        }
    }
}

/// Matriz de color de un frame YUV.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum ColorMatrix {
    Bt601,
    Bt709,
}

struct Inner {
    width: usize,
    height: usize,
    format: PixelFormat,
    matrix: ColorMatrix,
    texture: ID3D11Texture2D,
    views: std::sync::OnceLock<crate::compose::Views>,
}

/// Un frame. Clonarlo es barato (comparte la textura).
#[derive(Clone)]
pub struct PixelBuffer(Arc<Inner>);

impl std::fmt::Debug for PixelBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PixelBuffer({}×{} {:?})", self.0.width, self.0.height, self.0.format)
    }
}

impl PartialEq for PixelBuffer {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Descripción de una textura de frame en la GPU.
fn texture_desc(width: usize, height: usize, format: PixelFormat) -> D3D11_TEXTURE2D_DESC {
    let mut misc = D3D11_RESOURCE_MISC_FLAG(0);
    if format.is_planar() {
        // La vista previa compartida (Task 13) abre la salida desde otro dispositivo.
        misc |= D3D11_RESOURCE_MISC_SHARED;
    }
    D3D11_TEXTURE2D_DESC {
        Width: width as u32,
        Height: height as u32,
        MipLevels: 1,
        ArraySize: 1,
        Format: format.dxgi(),
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: misc.0 as u32,
    }
}

impl PixelBuffer {
    fn alloc(width: usize, height: usize, format: PixelFormat, matrix: ColorMatrix) -> Option<PixelBuffer> {
        // NV12 necesita lados pares.
        if width == 0 || height == 0 || (format.is_planar() && (width % 2 != 0 || height % 2 != 0)) {
            return None;
        }
        let desc = texture_desc(width, height, format);
        let mut texture = None;
        // SAFETY: descripción válida y puntero de salida local.
        unsafe { gpu().device.CreateTexture2D(&desc, None, Some(&mut texture)) }
            .map_err(|e| log::warn!("No se pudo crear una textura {width}×{height} {format:?}: {e}"))
            .ok()?;
        Some(PixelBuffer(Arc::new(Inner { width, height, format, matrix, texture: texture?, views: Default::default() })))
    }

    /// Envuelve una textura de la GPU compartida (salidas del compositor, captura).
    #[allow(dead_code)] // lo usa el compositor (Task 5)
    pub(crate) fn from_texture(texture: ID3D11Texture2D, format: PixelFormat, matrix: ColorMatrix) -> PixelBuffer {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `desc` es un puntero de salida local.
        unsafe { texture.GetDesc(&mut desc) };
        PixelBuffer(Arc::new(Inner {
            width: desc.Width as usize,
            height: desc.Height as usize,
            format,
            matrix,
            texture,
            views: Default::default(),
        }))
    }

    pub fn width(&self) -> usize {
        self.0.width
    }

    pub fn height(&self) -> usize {
        self.0.height
    }

    pub fn format(&self) -> PixelFormat {
        self.0.format
    }

    pub fn matrix(&self) -> ColorMatrix {
        self.0.matrix
    }

    pub fn is_planar(&self) -> bool {
        self.0.format.is_planar()
    }

    pub fn is_bt601(&self) -> bool {
        self.0.matrix == ColorMatrix::Bt601
    }

    /// Identidad estable del frame (para cachés).
    pub fn id(&self) -> usize {
        Arc::as_ptr(&self.0) as usize
    }

    /// La textura del frame (en la GPU compartida).
    pub(crate) fn texture(&self) -> &ID3D11Texture2D {
        &self.0.texture
    }

    /// Puntero COM de la textura: identifica la memoria de GPU que usa el frame.
    #[cfg(test)]
    pub(crate) fn texture_ptr(&self) -> usize {
        self.0.texture.as_raw() as usize
    }

    /// Un plano del frame listo para leer en un shader: el BGRA o la máscara
    /// (0), o en un NV12 la luma (0) y el croma (1).
    pub fn plane(&self, index: usize) -> Option<crate::compose::Texture> {
        self.views().plane(index)
    }

    /// Vistas del frame para el compositor (se crean la primera vez).
    pub(crate) fn views(&self) -> &crate::compose::Views {
        self.0.views.get_or_init(|| crate::compose::Views::new(&self.0.texture, self.0.format, self.0.width, self.0.height))
    }

    /// Crea un frame BGRA a partir de bytes (`width * height * 4`).
    pub fn from_bgra(width: u32, height: u32, bgra: &[u8]) -> Option<PixelBuffer> {
        let (w, h) = (width as usize, height as usize);
        if w == 0 || h == 0 || bgra.len() != w * h * 4 {
            return None;
        }
        let desc = texture_desc(w, h, PixelFormat::Bgra8);
        let data = D3D11_SUBRESOURCE_DATA { pSysMem: bgra.as_ptr().cast(), SysMemPitch: (w * 4) as u32, SysMemSlicePitch: 0 };
        let mut texture = None;
        // SAFETY: `bgra` mide `SysMemPitch * h` bytes y vive durante la llamada.
        unsafe { gpu().device.CreateTexture2D(&desc, Some(&data), Some(&mut texture)) }.ok()?;
        Some(PixelBuffer(Arc::new(Inner {
            width: w,
            height: h,
            format: PixelFormat::Bgra8,
            matrix: ColorMatrix::Bt709,
            texture: texture?,
            views: Default::default(),
        })))
    }

    /// Copia la textura a memoria: `rows(data, row_pitch)` recibe lo mapeado.
    fn read<T>(&self, rows: impl FnOnce(&[u8], usize) -> T) -> Option<T> {
        let gpu = gpu();
        let mut desc = texture_desc(self.0.width, self.0.height, self.0.format);
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = D3D11_BIND_FLAG(0).0 as u32;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        desc.MiscFlags = 0;
        let mut staging = None;
        // SAFETY: descripción válida y puntero de salida local.
        unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut staging)) }.ok()?;
        let staging: ID3D11Texture2D = staging?;
        let _sequence = gpu.lock();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: las dos texturas son del mismo dispositivo, tamaño y formato;
        // el mapa se lee dentro de su tamaño (`RowPitch` por las filas de cada plano).
        unsafe {
            gpu.context.CopyResource(&staging, &self.0.texture);
            gpu.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).ok()?;
            let rows_total = if self.is_planar() { self.0.height + self.0.height / 2 } else { self.0.height };
            let len = mapped.RowPitch as usize * rows_total;
            let data = std::slice::from_raw_parts(mapped.pData as *const u8, len);
            let out = rows(data, mapped.RowPitch as usize);
            gpu.context.Unmap(&staging, 0);
            Some(out)
        }
    }

    /// Copia el frame BGRA a memoria (pruebas, capturas y vista previa de respaldo).
    pub fn read_bgra(&self) -> Option<CpuImage> {
        if self.0.format != PixelFormat::Bgra8 {
            return None;
        }
        let (w, h) = (self.0.width, self.0.height);
        let bgra = self.read(|data, pitch| {
            let mut out = Vec::with_capacity(w * h * 4);
            for row in 0..h {
                out.extend_from_slice(&data[row * pitch..row * pitch + w * 4]);
            }
            out
        })?;
        Some(CpuImage { width: w as u32, height: h as u32, bgra: Arc::from(bgra), generation: next_generation() })
    }

    /// Planos Y y CbCr de un frame NV12 (pruebas).
    pub fn read_nv12(&self) -> Option<(Vec<u8>, Vec<u8>)> {
        if !self.is_planar() {
            return None;
        }
        let (w, h) = (self.0.width, self.0.height);
        self.read(|data, pitch| {
            let mut y = Vec::with_capacity(w * h);
            for row in 0..h {
                y.extend_from_slice(&data[row * pitch..row * pitch + w]);
            }
            let mut uv = Vec::with_capacity(w * h / 2);
            for row in h..h + h / 2 {
                uv.extend_from_slice(&data[row * pitch..row * pitch + w]);
            }
            (y, uv)
        })
    }

    /// ¿La imagen es negra (o casi)? Muestrea una rejilla de 48×27 puntos. Lee
    /// el frame de la GPU: sólo para avisos (antes de emitir), no por frame.
    pub fn is_black(&self) -> bool {
        let (w, h) = (self.0.width, self.0.height);
        let planar = self.is_planar();
        if w == 0 || h == 0 || !matches!(self.0.format, PixelFormat::Bgra8 | PixelFormat::Nv12Video | PixelFormat::Nv12Full) {
            return false;
        }
        let bpp = if planar { 1 } else { 4 };
        self.read(|data, pitch| {
            for gy in 0..27 {
                let y = (gy * 2 + 1) * h / 54;
                for gx in 0..48 {
                    let at = y * pitch + (gx * 2 + 1) * w / 96 * bpp;
                    let value = if planar { data[at] } else { data[at].max(data[at + 1]).max(data[at + 2]) };
                    // Negro en rango vídeo es 16; se deja margen para el ruido.
                    if value > 30 {
                        return false;
                    }
                }
            }
            true
        })
        .unwrap_or(false)
    }
}

fn next_generation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Frames que guarda un pool para reutilizar.
const POOL_KEEP: usize = 8;

/// Pool de frames del mismo tamaño y formato. Reutiliza las texturas que ya
/// nadie usa: crear texturas en cada frame cuesta y fragmenta la memoria de vídeo.
pub struct BufferPool {
    pub width: u32,
    pub height: u32,
    format: PixelFormat,
    matrix: ColorMatrix,
    frames: std::sync::Mutex<Vec<PixelBuffer>>,
}

impl BufferPool {
    pub fn new(width: u32, height: u32, format: PixelFormat, matrix: ColorMatrix) -> Option<Self> {
        let valid = width > 0 && height > 0 && (!format.is_planar() || (width % 2 == 0 && height % 2 == 0));
        valid.then(|| BufferPool { width, height, format, matrix, frames: Default::default() })
    }

    pub fn format(&self) -> PixelFormat {
        self.format
    }

    pub fn matrix(&self) -> ColorMatrix {
        self.matrix
    }

    /// Un frame libre del pool (reutiliza los que ya nadie usa).
    pub fn next(&self) -> Option<PixelBuffer> {
        let mut frames = self.frames.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(free) = frames.iter().find(|f| Arc::strong_count(&f.0) == 1) {
            return Some(free.clone());
        }
        let frame = PixelBuffer::alloc(self.width as usize, self.height as usize, self.format, self.matrix)?;
        if frames.len() < POOL_KEEP {
            frames.push(frame.clone());
        }
        Some(frame)
    }

    /// Suelta los frames que nadie usa.
    pub fn release_unused(&self) {
        self.frames.lock().unwrap_or_else(|e| e.into_inner()).retain(|f| Arc::strong_count(&f.0) > 1);
    }
}

/// Imagen BGRA en memoria de CPU (vista previa de respaldo, capturas, pruebas).
#[derive(Clone, Debug)]
pub struct CpuImage {
    pub width: u32,
    pub height: u32,
    pub bgra: Arc<[u8]>,
    /// Cambia con cada imagen nueva: la UI la usa para no recrear texturas.
    pub generation: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_roundtrip() {
        let bytes: Vec<u8> = (0..4 * 2 * 4).map(|i| (i * 7) as u8).collect();
        let frame = PixelBuffer::from_bgra(4, 2, &bytes).unwrap();
        assert_eq!((frame.width(), frame.height(), frame.format()), (4, 2, PixelFormat::Bgra8));
        let image = frame.read_bgra().unwrap();
        assert_eq!((image.width, image.height), (4, 2));
        assert_eq!(&image.bgra[..], &bytes[..]);
    }

    #[test]
    fn pool_reuses_textures() {
        let pool = BufferPool::new(64, 32, PixelFormat::Bgra8, ColorMatrix::Bt709).unwrap();
        let first = pool.next().unwrap();
        let raw = first.texture_ptr();
        drop(first);
        let again = pool.next().unwrap();
        assert_eq!(again.texture_ptr(), raw, "la textura que nadie usa se reutiliza");
        let busy = pool.next().unwrap();
        assert_ne!(busy.texture_ptr(), raw, "la que está en uso no");
    }

    #[test]
    fn nv12_planes_have_the_right_size() {
        let pool = BufferPool::new(64, 36, PixelFormat::Nv12Video, ColorMatrix::Bt709).unwrap();
        let frame = pool.next().unwrap();
        let (y, uv) = frame.read_nv12().unwrap();
        assert_eq!((y.len(), uv.len()), (64 * 36, 64 * 18));
    }

    #[test]
    fn black_and_not_black() {
        let black = PixelBuffer::from_bgra(96, 54, &[0u8; 96 * 54 * 4]).unwrap();
        assert!(black.is_black());
        let white = PixelBuffer::from_bgra(96, 54, &[255u8; 96 * 54 * 4]).unwrap();
        assert!(!white.is_black());
    }
}
