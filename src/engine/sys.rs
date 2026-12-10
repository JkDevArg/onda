//! Utilidades comunes sobre los frames del motor.

// Los tipos de frame del motor; los stubs de la Task 3 aún no los usan todos.
#[allow(unused_imports)]
pub use platform::cv::{BufferPool, ColorMatrix, CpuImage, PixelBuffer, PixelFormat};

/// Rejilla común de presentación. Calcula cada límite desde el origen para que
/// 60 fotogramas duren exactamente un segundo, también tras horas de emisión.
pub fn video_ticks(at: std::time::Instant, fps: u32) -> (u64, std::time::Instant, std::time::Instant) {
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    let origin = *ORIGIN.get_or_init(|| at);
    let fps = u128::from(fps.max(1));
    let index = at.saturating_duration_since(origin).as_nanos() * fps / 1_000_000_000;
    let boundary = |i: u128| origin + Duration::from_nanos((i * 1_000_000_000).div_ceil(fps) as u64);
    (index as u64, boundary(index), boundary(index + 1))
}

/// Tiempo monotónico en nanosegundos.
pub fn now_ns() -> u64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

/// ¿La imagen es negra (o casi)? Barato, sólo para avisos.
pub fn is_black(frame: &PixelBuffer) -> bool {
    frame.is_black()
}
