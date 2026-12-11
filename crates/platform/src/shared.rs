// SPDX-License-Identifier: GPL-3.0-only
//! Vista previa compartida: el compositor copia cada preview a una de tres
//! texturas BGRA compartidas (`D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX`) y la UI
//! las abre en su propio dispositivo con `OpenSharedResource`. El frame no pasa
//! por la CPU.
//!
//! Sincronización: cada textura tiene un `IDXGIKeyedMutex`. Los dos lados lo
//! toman con la clave 0 y lo sueltan con la clave 0 (exclusión mutua con orden
//! en la GPU). El productor no espera nunca: si la UI tiene tomada la textura,
//! se salta ese frame. Con tres texturas, el productor escribe en una que la UI
//! no está dibujando (la UI pinta la última publicada).

use crate::cv::{PixelBuffer, PixelFormat};
use crate::d3d::gpu;
use windows::Win32::Foundation::{HANDLE, S_OK};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{IDXGIKeyedMutex, IDXGIResource};
use windows::core::Interface;

/// Clave del keyed mutex que usan los dos lados.
pub const KEY: u64 = 0;

/// Una textura publicada: lo que la UI necesita para abrirla.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SharedFrame {
    /// Handle compartido «legacy» (`IDXGIResource::GetSharedHandle`).
    pub handle: isize,
    pub width: u32,
    pub height: u32,
}

/// Toma el keyed mutex sin esperar más de `ms`. `false` si lo tiene el otro lado.
///
/// `IDXGIKeyedMutex::AcquireSync` de windows-rs convierte `WAIT_TIMEOUT` (un
/// código de éxito) en `Ok`, así que se llama a la vtable y se compara con `S_OK`.
pub fn acquire(mutex: &IDXGIKeyedMutex, ms: u32) -> bool {
    // SAFETY: `mutex` es un puntero COM válido mientras dura la llamada.
    unsafe { (Interface::vtable(mutex).AcquireSync)(Interface::as_raw(mutex), KEY, ms) == S_OK }
}

/// Suelta el keyed mutex tomado con [`acquire`].
pub fn release(mutex: &IDXGIKeyedMutex) {
    // SAFETY: lo tiene este lado (lo tomó `acquire`).
    let _ = unsafe { mutex.ReleaseSync(KEY) };
}

struct Slot {
    texture: ID3D11Texture2D,
    mutex: IDXGIKeyedMutex,
    handle: isize,
}

/// Tres texturas compartidas del mismo tamaño, que se usan por turnos.
pub struct SharedRing {
    slots: Vec<Slot>,
    next: usize,
    width: u32,
    height: u32,
}

impl SharedRing {
    pub const LEN: usize = 3;

    pub fn new(width: u32, height: u32) -> Option<SharedRing> {
        if width == 0 || height == 0 {
            return None;
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32,
        };
        let mut slots = Vec::with_capacity(Self::LEN);
        for _ in 0..Self::LEN {
            let mut texture = None;
            // SAFETY: descripción válida y puntero de salida local.
            unsafe { gpu().device.CreateTexture2D(&desc, None, Some(&mut texture)) }.ok()?;
            let texture: ID3D11Texture2D = texture?;
            let mutex: IDXGIKeyedMutex = texture.cast().ok()?;
            let resource: IDXGIResource = texture.cast().ok()?;
            // SAFETY: la textura se creó compartida; el handle vive lo que ella.
            let HANDLE(handle) = unsafe { resource.GetSharedHandle() }.ok()?;
            slots.push(Slot { texture, mutex, handle: handle as isize });
        }
        Some(SharedRing { slots, next: 0, width, height })
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Copia `frame` (BGRA del tamaño del ring) a la siguiente textura libre: si
    /// la UI tiene tomada una, se usa la que sigue. `None` si no cuadra o si
    /// están todas tomadas.
    pub fn publish(&mut self, frame: &PixelBuffer) -> Option<SharedFrame> {
        if frame.format() != PixelFormat::Bgra8
            || (frame.width() as u32, frame.height() as u32) != (self.width, self.height)
        {
            return None;
        }
        let free = (0..Self::LEN).map(|k| (self.next + k) % Self::LEN).find(|&i| acquire(&self.slots[i].mutex, 0))?;
        self.next = free;
        let slot = &self.slots[free];
        let gpu = gpu();
        {
            let _sequence = gpu.lock();
            // SAFETY: mismo dispositivo, tamaño y formato; el mutex es nuestro.
            unsafe {
                gpu.context.CopyResource(&slot.texture, frame.texture());
                // Que la UI, en otro dispositivo, vea la copia terminada.
                gpu.context.Flush();
            }
        }
        release(&slot.mutex);
        self.next = (self.next + 1) % Self::LEN;
        Some(SharedFrame { handle: slot.handle, width: self.width, height: self.height })
    }

    #[cfg(test)]
    fn slot_texture(&self, handle: isize) -> Option<&ID3D11Texture2D> {
        self.slots.iter().find(|s| s.handle == handle).map(|s| &s.texture)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cv::{BufferPool, ColorMatrix};
    use windows::Win32::Graphics::Direct3D11::ID3D11Device;

    fn solid(w: u32, h: u32, bgra: [u8; 4]) -> PixelBuffer {
        let bytes: Vec<u8> = bgra.iter().copied().cycle().take((w * h * 4) as usize).collect();
        PixelBuffer::from_bgra(w, h, &bytes).unwrap()
    }

    #[test]
    fn ring_rotates_over_three_textures() {
        let mut ring = SharedRing::new(64, 32).unwrap();
        let frame = solid(64, 32, [1, 2, 3, 255]);
        let handles: Vec<isize> = (0..4).map(|_| ring.publish(&frame).unwrap().handle).collect();
        assert_ne!(handles[0], handles[1]);
        assert_ne!(handles[1], handles[2]);
        assert_ne!(handles[0], handles[2]);
        assert_eq!(handles[3], handles[0]);
    }

    /// Lo que cuesta entregar un frame del preview a 1280×720: copiarlo a la CPU
    /// (la ruta de respaldo) frente a publicarlo en el ring.
    #[test]
    #[ignore = "hw"]
    fn publishing_costs_less_than_reading_back() {
        let (w, h) = (1280, 720);
        let frame = solid(w, h, [0x33, 0x66, 0xCC, 0xFF]);
        let mut ring = SharedRing::new(w, h).unwrap();
        let time = |f: &mut dyn FnMut()| {
            for _ in 0..20 {
                f();
            }
            let n = 300;
            let start = std::time::Instant::now();
            for _ in 0..n {
                f();
            }
            start.elapsed().as_secs_f64() * 1e6 / f64::from(n)
        };
        let read_us = time(&mut || {
            frame.read_bgra().unwrap();
        });
        let publish_us = time(&mut || {
            ring.publish(&frame).unwrap();
        });
        println!("1280×720: copia a CPU {read_us:.0} µs/frame, ring compartido {publish_us:.0} µs/frame");
        assert!(publish_us * 5.0 < read_us, "{publish_us:.0} µs frente a {read_us:.0} µs");
    }

    #[test]
    fn wrong_size_or_format_is_not_published() {
        let mut ring = SharedRing::new(64, 32).unwrap();
        assert!(ring.publish(&solid(32, 32, [0; 4])).is_none());
        let nv12 = BufferPool::new(64, 32, PixelFormat::Nv12Video, ColorMatrix::Bt709).unwrap().next().unwrap();
        assert!(ring.publish(&nv12).is_none());
    }

    /// Lo publicado se ve desde otro dispositivo, como lo abriría la UI.
    #[test]
    fn another_device_opens_the_published_frame() {
        let mut ring = SharedRing::new(64, 32).unwrap();
        let shared = ring.publish(&solid(64, 32, [10, 20, 30, 255])).unwrap();
        let (device, context) = crate::d3d::tests::separate_device();
        let mut opened: Option<ID3D11Texture2D> = None;
        // SAFETY: handle compartido válido mientras viva `ring`.
        unsafe { ID3D11Device::OpenSharedResource(&device, HANDLE(shared.handle as *mut _), &mut opened) }.unwrap();
        let opened = opened.unwrap();
        let mutex: IDXGIKeyedMutex = opened.cast().unwrap();
        assert!(acquire(&mutex, 1000));
        let pixel = crate::d3d::tests::read_pixel(&device, &context, &opened, 5, 5);
        release(&mutex);
        assert_eq!(pixel, [10, 20, 30, 255]);
        // Mientras la UI la tiene, el productor no la toca: usa las otras dos.
        assert!(acquire(&mutex, 0));
        assert!(ring.slot_texture(shared.handle).is_some());
        let published: Vec<isize> =
            (0..4).map(|_| ring.publish(&solid(64, 32, [0, 0, 0, 255])).expect("hay otra libre").handle).collect();
        release(&mutex);
        assert!(!published.contains(&shared.handle), "{published:?}");
        assert_ne!(published[0], published[1]);
        assert_eq!(published[2], published[0]);
    }
}
