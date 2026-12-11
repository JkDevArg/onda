// SPDX-License-Identifier: GPL-3.0-only
//! Captura de pantallas y ventanas con Windows Graphics Capture (WGC).
//!
//! WGC entrega cada frame en una textura de la GPU compartida que recicla en
//! cuanto se suelta: se copia GPU→GPU (sin pasar por la CPU) a una textura de
//! un [`BufferPool`] propio y se entrega con el instante en que se capturó.

/// ¿Puede la captura de una pantalla dejar fuera las notificaciones del sistema?
/// En Windows, no: WGC captura lo que se ve (la UI recomienda «No molestar»).
pub const HIDES_NOTIFICATIONS: bool = false;

use crate::cv::{BufferPool, ColorMatrix, PixelBuffer, PixelFormat};
use crate::d3d::gpu;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D11::{D3D11_BOX, D3D11_TEXTURE2D_DESC, ID3D11Texture2D};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GWL_EXSTYLE, GetWindow, GetWindowLongW, GetWindowTextLengthW, GetWindowTextW,
    GetSystemMetrics, GetWindowThreadProcessId, IsWindow, IsWindowVisible, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, Interface, PWSTR};

/// Qué se captura: un monitor (`HMONITOR`) o una ventana (`HWND`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamTarget {
    Monitor(u64),
    Window(u64),
}

#[derive(Clone, Copy, Debug)]
pub struct StreamOptions {
    pub show_cursor: bool,
    /// Como mucho estos frames por segundo (0: los que entregue el sistema).
    pub max_fps: u32,
}

/// Ventana que se puede capturar.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowInfo {
    /// `HWND` (cabe en 32 bits).
    pub id: u64,
    pub title: String,
    /// Nombre del ejecutable, sin extensión.
    pub process: String,
    pub width: u32,
    pub height: u32,
}

/// Recibe cada frame con el instante en que se capturó.
pub type FrameSink = Arc<dyn Fn(PixelBuffer, Instant) + Send + Sync>;

/// Ventanas de primer nivel visibles con título, sin herramientas, ventanas
/// con dueño, ocultas por DWM (apps suspendidas) ni ventanas de este proceso.
pub fn list_windows() -> Vec<WindowInfo> {
    unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> BOOL {
        // SAFETY: `data` apunta al Vec local de `list_windows`, vivo durante EnumWindows.
        let out = unsafe { &mut *(data.0 as *mut Vec<HWND>) };
        out.push(hwnd);
        BOOL(1)
    }
    let mut handles: Vec<HWND> = Vec::new();
    // SAFETY: la callback sólo escribe en `handles`.
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&mut handles as *mut _ as isize)) };
    let own = std::process::id();
    handles.into_iter().filter_map(|hwnd| window_info(hwnd, own)).collect()
}

fn window_info(hwnd: HWND, own_pid: u32) -> Option<WindowInfo> {
    // SAFETY: consultas de sólo lectura sobre un HWND que puede haber dejado de
    // existir: en ese caso fallan y se descarta.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || GetWindow(hwnd, GW_OWNER).is_ok_and(|o| !o.is_invalid()) {
            return None;
        }
        if GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0 {
            return None;
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&mut cloaked as *mut u32).cast(), 4);
        if cloaked != 0 {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == own_pid {
            return None;
        }
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return None;
        }
        let mut title = vec![0u16; len as usize + 1];
        let n = GetWindowTextW(hwnd, &mut title);
        let title = String::from_utf16_lossy(&title[..n.max(0) as usize]);
        let mut rect = RECT::default();
        DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, (&mut rect as *mut RECT).cast(), size_of::<RECT>() as u32)
            .ok()?;
        let (width, height) = ((rect.right - rect.left).max(0) as u32, (rect.bottom - rect.top).max(0) as u32);
        if width < 120 || height < 80 {
            return None;
        }
        Some(WindowInfo { id: hwnd.0 as usize as u64, title, process: process_name(pid).unwrap_or_default(), width, height })
    }
}

fn process_name(pid: u32) -> Option<String> {
    // SAFETY: el handle se cierra antes de salir; el búfer es local.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(process);
        ok.ok()?;
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        std::path::Path::new(&path).file_stem().map(|s| s.to_string_lossy().into_owned())
    }
}

/// Instante (reloj de `Instant`) que corresponde a una marca de QPC en
/// unidades de 100 ns (`SystemRelativeTime` de WGC).
fn instant_of_qpc_100ns(at: i64) -> Instant {
    let now = Instant::now();
    let (mut counter, mut freq) = (0i64, 0i64);
    // SAFETY: punteros de salida locales.
    unsafe {
        let _ = QueryPerformanceCounter(&mut counter);
        let _ = QueryPerformanceFrequency(&mut freq);
    }
    if freq <= 0 {
        return now;
    }
    let now_100ns = (counter as i128 * 10_000_000 / freq as i128) as i64;
    let age = now_100ns.saturating_sub(at);
    if !(0..50_000_000).contains(&age) {
        return now; // Marca absurda (o de hace más de 5 s): se toma la llegada.
    }
    now.checked_sub(Duration::from_nanos(age as u64 * 100)).unwrap_or(now)
}

/// WGC vive en el apartamento multihilo (MTA) de COM. Si el MTA se desmonta
/// cuando termina el último hilo que lo usaba, Windows descarga el componente
/// de captura con sus ganchos aún puestos y el proceso cae al crear la
/// siguiente ventana (reproducido en `capture::tests` encadenadas). Se mantiene
/// vivo todo el proceso; los hilos sin inicializar quedan en el MTA implícito.
fn keep_mta_alive() {
    static MTA: std::sync::Once = std::sync::Once::new();
    MTA.call_once(|| {
        // SAFETY: sin punteros; la cookie no se libera nunca a propósito.
        if let Err(e) = unsafe { CoIncrementMTAUsage() } {
            log::warn!("CoIncrementMTAUsage: {e}");
        }
    });
}

fn direct3d_device() -> windows::core::Result<IDirect3DDevice> {
    let dxgi: IDXGIDevice = gpu().device.cast()?;
    // SAFETY: `dxgi` es un dispositivo DXGI válido.
    unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()
}

fn capture_item(target: StreamTarget) -> windows::core::Result<GraphicsCaptureItem> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    // SAFETY: el handle se valida en el sistema; si no existe, devuelve error.
    unsafe {
        match target {
            StreamTarget::Monitor(id) => interop.CreateForMonitor(HMONITOR(id as usize as *mut _)),
            StreamTarget::Window(id) => interop.CreateForWindow(HWND(id as usize as *mut _)),
        }
    }
}

/// Tamaño de las superficies de WGC. Una ventana puede crecer: si su contenido
/// no cabe, hay que recrearlas y, con la ventana quieta, WGC puede no volver a
/// entregar el frame completo. Por eso las de una ventana miden como toda la
/// pantalla virtual (el contenido válido lo dice `ContentSize`).
fn pool_size(target: StreamTarget, item: SizeInt32) -> SizeInt32 {
    match target {
        StreamTarget::Monitor(_) => item,
        StreamTarget::Window(_) => {
            // SAFETY: consultas sin punteros.
            let (w, h) = unsafe { (GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN)) };
            SizeInt32 { Width: item.Width.max(w).max(1), Height: item.Height.max(h).max(1) }
        }
    }
}

/// Lo que recuerda el manejador de frames entre llamadas.
struct FrameState {
    /// Tamaño con el que está creado el pool de WGC.
    pool_size: SizeInt32,
    /// Texturas de salida, del tamaño del contenido.
    buffers: Option<BufferPool>,
    last: Option<Instant>,
}

/// Una captura en marcha. Se detiene con [`ScreenStream::stop`] o al soltarla.
pub struct ScreenStream {
    target: StreamTarget,
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    closed: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    max_fps: Arc<AtomicU32>,
}

impl ScreenStream {
    pub fn start(target: StreamTarget, opts: StreamOptions, on_frame: FrameSink) -> anyhow::Result<ScreenStream> {
        keep_mta_alive();
        if !GraphicsCaptureSession::IsSupported()? {
            anyhow::bail!("Windows Graphics Capture no está disponible en este sistema");
        }
        let device = direct3d_device()?;
        let item = capture_item(target)?;
        let size = pool_size(target, item.Size()?);
        let format = DirectXPixelFormat::B8G8R8A8UIntNormalized;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, format, 2, size)?;
        let session = pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsCursorCaptureEnabled(opts.show_cursor);
        // Sin el marco amarillo de captura (Windows 11).
        let _ = session.SetIsBorderRequired(false);
        let closed = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let max_fps = Arc::new(AtomicU32::new(opts.max_fps));
        set_min_interval(&session, opts.max_fps);

        let flag = closed.clone();
        item.Closed(&TypedEventHandler::new(move |_, _| {
            flag.store(true, Ordering::Release);
            Ok(())
        }))?;

        let state = Mutex::new(FrameState { pool_size: size, buffers: None, last: None });
        let (stop_flag, fps) = (stopped.clone(), max_fps.clone());
        pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, windows::core::IInspectable>::new(
            move |pool, _| {
                let Ok(pool) = pool.ok() else { return Ok(()) };
                let Ok(frame) = pool.TryGetNextFrame() else { return Ok(()) };
                if stop_flag.load(Ordering::Acquire) {
                    let _ = frame.Close();
                    return Ok(());
                }
                let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
                let content = frame.ContentSize()?;
                if content.Width <= 0 || content.Height <= 0 {
                    return frame.Close();
                }
                if content.Width > state.pool_size.Width || content.Height > state.pool_size.Height {
                    // El contenido ya no cabe en las superficies de WGC: se recrean
                    // más grandes. Este frame sale recortado; con una ventana quieta
                    // WGC puede no mandar otro, por eso el pool nace con margen.
                    let grown = SizeInt32 {
                        Width: content.Width.max(state.pool_size.Width),
                        Height: content.Height.max(state.pool_size.Height),
                    };
                    pool.Recreate(&direct3d_device()?, format, 2, grown)?;
                    state.pool_size = grown;
                }
                let now = Instant::now();
                let limit = fps.load(Ordering::Relaxed);
                if limit > 0
                    && let Some(last) = state.last
                    // Se aceptan frames un poco adelantados: la entrega tiembla.
                    && now.duration_since(last) < Duration::from_secs_f64(0.8 / f64::from(limit))
                {
                    return frame.Close();
                }
                let at = instant_of_qpc_100ns(frame.SystemRelativeTime()?.Duration);
                let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
                // SAFETY: la superficie de WGC es una textura D3D11 del mismo dispositivo.
                let source: ID3D11Texture2D = unsafe { access.GetInterface()? };
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                // SAFETY: puntero de salida local.
                unsafe { source.GetDesc(&mut desc) };
                let (w, h) = ((content.Width as u32).min(desc.Width), (content.Height as u32).min(desc.Height));
                if state.buffers.as_ref().is_none_or(|b| (b.width, b.height) != (w, h)) {
                    state.buffers = BufferPool::new(w, h, PixelFormat::Bgra8, ColorMatrix::Bt709);
                }
                let Some(out) = state.buffers.as_ref().and_then(BufferPool::next) else { return frame.Close() };
                let region = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
                // SAFETY: las dos texturas son BGRA del mismo dispositivo y la
                // región cabe en ambas.
                unsafe { gpu().context.CopySubresourceRegion(out.texture(), 0, 0, 0, 0, &source, 0, Some(&region)) };
                // La copia ya está encolada: la superficie puede volver a WGC.
                frame.Close()?;
                state.last = Some(now);
                drop(state);
                on_frame(out, at);
                Ok(())
            },
        ))?;
        session.StartCapture()?;
        Ok(ScreenStream { target, session, pool, closed, stopped, max_fps })
    }

    /// Cambia el máximo de frames por segundo (p. ej. 1 mientras nadie los usa).
    pub fn set_max_fps(&self, fps: u32) {
        if self.max_fps.swap(fps, Ordering::Relaxed) != fps {
            set_min_interval(&self.session, fps);
        }
    }

    /// Detiene la captura. No entrega más frames después de volver.
    pub fn stop(&self) {
        if !self.stopped.swap(true, Ordering::AcqRel) {
            let _ = self.session.Close();
            let _ = self.pool.Close();
        }
    }

    /// El origen ya no existe: la ventana se cerró o el monitor se desconectó.
    /// WGC avisa con `Closed`, pero el aviso puede tardar (o no llegar si el
    /// hilo que creó la captura no atiende mensajes): también se comprueba que
    /// la ventana o el monitor sigan existiendo.
    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire) || !target_alive(self.target)
    }
}

impl Drop for ScreenStream {
    fn drop(&mut self) {
        self.stop();
    }
}

fn target_alive(target: StreamTarget) -> bool {
    // SAFETY: consultas de sólo lectura; un handle que ya no existe sólo hace fallar la llamada.
    unsafe {
        match target {
            StreamTarget::Window(id) => IsWindow(Some(HWND(id as usize as *mut _))).as_bool(),
            StreamTarget::Monitor(id) => {
                let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
                GetMonitorInfoW(HMONITOR(id as usize as *mut _), &mut info).as_bool()
            }
        }
    }
}

/// Pide a WGC que no entregue más de `fps` frames por segundo (Windows 11
/// 24H2+; en versiones anteriores no existe y se limita al recibirlos).
fn set_min_interval(session: &GraphicsCaptureSession, fps: u32) {
    let interval = if fps == 0 { 0 } else { 10_000_000 / i64::from(fps) };
    let _ = session.SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: interval });
}

/// Ventana propia para las pruebas de captura.
#[cfg(test)]
pub(crate) mod test_window {
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::Graphics::Gdi::{COLOR_WINDOW, HBRUSH};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, MSG, PM_REMOVE,
        PeekMessageW, RegisterClassW, SWP_NOMOVE, SWP_NOZORDER, SW_SHOWNOACTIVATE, SetCursorPos, SetWindowPos,
        ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WNDCLASSW, WS_OVERLAPPEDWINDOW,
    };
    use windows::core::w;

    unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        // SAFETY: reenvío directo al procedimiento por defecto.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    pub struct TestWindow(HWND);

    impl TestWindow {
        pub fn new(width: i32, height: i32) -> Self {
            // SAFETY: registro (idempotente: si ya existe, falla sin efecto) y
            // creación de una ventana de este hilo.
            unsafe {
                let instance = GetModuleHandleW(None).unwrap();
                let class = WNDCLASSW {
                    lpfnWndProc: Some(proc),
                    hInstance: instance.into(),
                    lpszClassName: w!("OndaTestCapture"),
                    hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as usize as *mut _),
                    ..Default::default()
                };
                static REGISTER: std::sync::Once = std::sync::Once::new();
                REGISTER.call_once(|| {
                    RegisterClassW(&class);
                });
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("OndaTestCapture"),
                    w!("Onda prueba de captura"),
                    WS_OVERLAPPEDWINDOW,
                    CW_USEDEFAULT,
                    CW_USEDEFAULT,
                    width,
                    height,
                    None,
                    None,
                    Some(instance.into()),
                    None,
                )
                .unwrap();
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                let window = TestWindow(hwnd);
                window.pump_for(Duration::from_millis(100));
                window
            }
        }

        pub fn id(&self) -> u64 {
            self.0.0 as usize as u64
        }

        pub fn resize(&self, width: i32, height: i32) {
            // SAFETY: HWND propio y vivo.
            let _ = unsafe { SetWindowPos(self.0, None, 0, 0, width, height, SWP_NOMOVE | SWP_NOZORDER) };
        }

        /// Atiende los mensajes de la ventana durante `time`.
        pub fn pump_for(&self, time: Duration) {
            let start = Instant::now();
            while start.elapsed() < time {
                let mut msg = MSG::default();
                // SAFETY: bucle de mensajes estándar del hilo que creó la ventana.
                unsafe {
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    impl Drop for TestWindow {
        fn drop(&mut self) {
            // SAFETY: HWND propio.
            let _ = unsafe { DestroyWindow(self.0) };
            self.pump_for(Duration::from_millis(20));
        }
    }

    /// Mueve el ratón un píxel y lo devuelve (para que la pantalla cambie).
    pub fn wiggle_cursor() {
        let mut p = POINT::default();
        // SAFETY: puntero de salida local.
        unsafe {
            if GetCursorPos(&mut p).is_ok() {
                let _ = SetCursorPos(p.x + 1, p.y);
                let _ = SetCursorPos(p.x, p.y);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cv::PixelBuffer;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    fn collect() -> (Arc<Mutex<Vec<(usize, usize)>>>, Arc<dyn Fn(PixelBuffer, Instant) + Send + Sync>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        (seen, Arc::new(move |frame: PixelBuffer, _| sink.lock().unwrap().push((frame.width(), frame.height()))))
    }

    #[test]
    #[ignore = "hw: captura el monitor primario"]
    fn primary_monitor_delivers_frames() {
        let monitor = crate::sys::monitors().into_iter().find(|m| m.primary).unwrap();
        let (seen, sink) = collect();
        let opts = StreamOptions { show_cursor: true, max_fps: 60 };
        let stream = ScreenStream::start(StreamTarget::Monitor(monitor.id), opts, sink).unwrap();
        // La pantalla puede estar quieta: se mueve el ratón para que haya cambios.
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(1) {
            test_window::wiggle_cursor();
            std::thread::sleep(Duration::from_millis(16));
        }
        stream.stop();
        let seen = seen.lock().unwrap();
        assert!(seen.len() >= 5, "{} frames", seen.len());
        assert!(seen.iter().all(|&s| s == (monitor.width as usize, monitor.height as usize)), "{seen:?}");
    }

    #[test]
    #[ignore = "hw: crea y captura una ventana"]
    fn screen_stream_survives_resize() {
        let window = test_window::TestWindow::new(400, 300);
        let (seen, sink) = collect();
        let opts = StreamOptions { show_cursor: false, max_fps: 60 };
        let stream = ScreenStream::start(StreamTarget::Window(window.id()), opts, sink).unwrap();
        window.pump_for(Duration::from_millis(500));
        window.resize(800, 600);
        window.pump_for(Duration::from_millis(800));
        stream.stop();
        let seen = seen.lock().unwrap();
        let small = seen.iter().any(|&(w, h)| w < 600 && h < 450);
        let big = seen.iter().any(|&(w, h)| w > 600 && h > 450);
        assert!(small && big, "{seen:?}");
    }

    #[test]
    #[ignore = "hw: crea y captura una ventana"]
    fn closed_window_reports_closed() {
        let window = test_window::TestWindow::new(400, 300);
        let (_seen, sink) = collect();
        let opts = StreamOptions { show_cursor: false, max_fps: 30 };
        let stream = ScreenStream::start(StreamTarget::Window(window.id()), opts, sink).unwrap();
        window.pump_for(Duration::from_millis(300));
        assert!(!stream.closed());
        drop(window);
        let start = Instant::now();
        while !stream.closed() && start.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(stream.closed(), "no avisó del cierre");
    }

    #[test]
    fn own_and_tool_windows_are_not_listed() {
        let window = test_window::TestWindow::new(400, 300);
        window.pump_for(Duration::from_millis(50));
        assert!(list_windows().iter().all(|w| w.id != window.id()), "la ventana propia no se ofrece");
    }
}
