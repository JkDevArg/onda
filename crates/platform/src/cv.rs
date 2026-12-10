// SPDX-License-Identifier: GPL-3.0-only
//! Imágenes del motor: `PixelBuffer` (un frame), `BufferPool` y `CpuImage`.
//!
//! Versión provisional en memoria de CPU (Task 3 del plan): sólo para que el
//! motor compile. La Task 4 la cambia a texturas Direct3D 11 sin tocar las firmas.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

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
    /// Plano 0 y, en NV12, el plano CbCr detrás.
    data: parking::Mutex<Vec<u8>>,
}

mod parking {
    pub type Mutex<T> = std::sync::Mutex<T>;
}

/// Un frame. Clonarlo es barato (comparte la imagen).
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

impl PixelBuffer {
    fn alloc(width: usize, height: usize, format: PixelFormat, matrix: ColorMatrix) -> PixelBuffer {
        let luma = width * height * format.bytes_per_pixel();
        let len = if format.is_planar() { luma + width.div_ceil(2) * 2 * height.div_ceil(2) } else { luma };
        PixelBuffer(Arc::new(Inner { width, height, format, matrix, data: parking::Mutex::new(vec![0; len]) }))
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

    /// Crea un frame BGRA a partir de bytes (`width * height * 4`).
    pub fn from_bgra(width: u32, height: u32, bgra: &[u8]) -> Option<PixelBuffer> {
        let (w, h) = (width as usize, height as usize);
        if w == 0 || h == 0 || bgra.len() != w * h * 4 {
            return None;
        }
        let frame = PixelBuffer::alloc(w, h, PixelFormat::Bgra8, ColorMatrix::Bt709);
        frame.0.data.lock().unwrap().copy_from_slice(bgra);
        Some(frame)
    }

    /// Copia el frame BGRA a memoria (pruebas, capturas y vista previa de respaldo).
    pub fn read_bgra(&self) -> Option<CpuImage> {
        if self.0.format != PixelFormat::Bgra8 {
            return None;
        }
        let data = self.0.data.lock().unwrap();
        Some(CpuImage {
            width: self.0.width as u32,
            height: self.0.height as u32,
            bgra: Arc::from(data.as_slice()),
            generation: next_generation(),
        })
    }

    /// Planos Y y CbCr de un frame NV12 (pruebas).
    pub fn read_nv12(&self) -> Option<(Vec<u8>, Vec<u8>)> {
        if !self.is_planar() {
            return None;
        }
        let data = self.0.data.lock().unwrap();
        let luma = self.0.width * self.0.height;
        Some((data[..luma].to_vec(), data[luma..].to_vec()))
    }

    /// ¿La imagen es negra (o casi)? Muestrea una rejilla de 48×27 puntos: barato,
    /// sólo para avisos.
    pub fn is_black(&self) -> bool {
        let (w, h) = (self.0.width, self.0.height);
        if w == 0 || h == 0 || !matches!(self.0.format, PixelFormat::Bgra8 | PixelFormat::Nv12Video | PixelFormat::Nv12Full) {
            return false;
        }
        let data = self.0.data.lock().unwrap();
        let planar = self.is_planar();
        let bpp = if planar { 1 } else { 4 };
        for gy in 0..27 {
            let y = (gy * 2 + 1) * h / 54;
            for gx in 0..48 {
                let x = (gx * 2 + 1) * w / 96;
                let at = (y * w + x) * bpp;
                let value = if planar {
                    data.get(at).copied()
                } else {
                    data.get(at..at + 3).map(|px| px[0].max(px[1]).max(px[2]))
                };
                match value {
                    // Negro en rango vídeo es 16; se deja margen para el ruido.
                    Some(v) if v <= 30 => {}
                    _ => return false,
                }
            }
        }
        true
    }
}

fn next_generation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Pool de frames del mismo tamaño y formato.
pub struct BufferPool {
    pub width: u32,
    pub height: u32,
    format: PixelFormat,
    matrix: ColorMatrix,
    free: std::sync::Mutex<Vec<PixelBuffer>>,
}

impl BufferPool {
    pub fn new(width: u32, height: u32, format: PixelFormat, matrix: ColorMatrix) -> Option<Self> {
        (width > 0 && height > 0).then(|| BufferPool { width, height, format, matrix, free: Default::default() })
    }

    pub fn format(&self) -> PixelFormat {
        self.format
    }

    /// Un frame libre del pool (reutiliza los que ya nadie usa).
    pub fn next(&self) -> Option<PixelBuffer> {
        let mut free = self.free.lock().unwrap();
        if let Some(i) = free.iter().position(|f| Arc::strong_count(&f.0) == 1) {
            return Some(free[i].clone());
        }
        let frame = PixelBuffer::alloc(self.width as usize, self.height as usize, self.format, self.matrix);
        if free.len() < 8 {
            free.push(frame.clone());
        }
        Some(frame)
    }

    /// Suelta los frames que nadie usa.
    pub fn release_unused(&self) {
        self.free.lock().unwrap().retain(|f| Arc::strong_count(&f.0) > 1);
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
