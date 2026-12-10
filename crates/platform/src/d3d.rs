// SPDX-License-Identifier: GPL-3.0-only
//! El dispositivo Direct3D 11 que comparten captura, compositor, codificador y
//! vista previa: todos los frames viven en su memoria y nunca pasan por la CPU.

use std::sync::{Mutex, MutexGuard, OnceLock};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice,
    ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE, IDXGIAdapter1, IDXGIFactory6,
};
use windows::core::Interface;

/// GPU de Onda. `context` es el contexto inmediato, protegido para varios hilos
/// (`SetMultithreadProtected`); las secuencias que deben ir juntas (copiar y
/// leer, por ejemplo) se hacen dentro de [`Gpu::lock`].
pub struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub adapter_name: String,
    /// LUID del adaptador: identifica la GPU (vista previa compartida, estadísticas).
    pub luid: i64,
    sequence: Mutex<()>,
}

impl Gpu {
    /// Reserva el contexto inmediato para una secuencia de órdenes.
    pub fn lock(&self) -> MutexGuard<'_, ()> {
        self.sequence.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// La GPU compartida. Se crea la primera vez; si no se puede (sin Direct3D 11),
/// el proceso no puede componer vídeo y se aborta con un mensaje claro.
pub fn gpu() -> &'static Gpu {
    try_gpu().expect("no se pudo crear el dispositivo Direct3D 11")
}

/// Como [`gpu`], sin abortar.
pub fn try_gpu() -> Option<&'static Gpu> {
    static GPU: OnceLock<Option<Gpu>> = OnceLock::new();
    GPU.get_or_init(|| match create() {
        Ok(gpu) => {
            log::info!("GPU: {} (LUID {:#x})", gpu.adapter_name, gpu.luid);
            Some(gpu)
        }
        Err(e) => {
            log::error!("No se pudo crear el dispositivo Direct3D 11: {e}");
            None
        }
    })
    .as_ref()
}

fn create() -> windows::core::Result<Gpu> {
    // SAFETY: llamadas COM con punteros de salida locales y válidos.
    unsafe {
        let factory: IDXGIFactory6 = CreateDXGIFactory1()?;
        // La GPU de alto rendimiento (la dedicada en un portátil con dos).
        let adapter: IDXGIAdapter1 = factory.EnumAdapterByGpuPreference(0, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE)?;
        let desc = adapter.GetDesc1()?;
        let name_len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
        let adapter_name = String::from_utf16_lossy(&desc.Description[..name_len]);
        let luid = (i64::from(desc.AdapterLuid.HighPart) << 32) | i64::from(desc.AdapterLuid.LowPart);
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let (mut device, mut context) = (None, None);
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
        let device = device.ok_or_else(windows::core::Error::empty)?;
        let context: ID3D11DeviceContext = context.ok_or_else(windows::core::Error::empty)?;
        // Captura, compositor y codificador usan el contexto desde hilos distintos.
        let multithread: ID3D11Multithread = context.cast()?;
        let _ = multithread.SetMultithreadProtected(true);
        Ok(Gpu { device, context, adapter_name, luid, sequence: Mutex::new(()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_gpu_is_created_once() {
        let gpu = gpu();
        assert!(!gpu.adapter_name.is_empty());
        assert!(std::ptr::eq(gpu, super::gpu()));
    }
}
