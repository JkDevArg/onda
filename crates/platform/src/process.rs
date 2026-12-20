// SPDX-License-Identifier: GPL-3.0-only
//! Hilos, prioridades, temporizador preciso y datos del proceso.

use std::cell::RefCell;
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
use windows::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, EXECUTION_STATE, SetThreadExecutionState,
};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW};
use windows::Win32::System::Threading::{
    AvSetMmThreadCharacteristicsW, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, GetCurrentProcess,
    GetCurrentThread, GetProcessTimes, GetThreadTimes, INFINITE, SetThreadPriority, SetWaitableTimer, THREAD_PRIORITY,
    THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_HIGHEST, TIMER_ALL_ACCESS,
    WaitForSingleObject,
};
use windows::core::{HSTRING, PCWSTR, w};

/// Lanza un hilo con nombre que no tumba la app si entra en pánico (el hook de
/// pánico ya lo registró en el log).
pub fn spawn_detached(name: &str, work: impl FnOnce() + Send + 'static) {
    let result = std::thread::Builder::new().name(name.to_owned()).spawn(move || {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
    });
    if let Err(e) = result {
        log::error!("no se pudo crear el hilo {name}: {e}");
    }
}

/// Prioridad de un hilo, con los mismos nombres que tenía la versión de macOS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadQos {
    /// Composición de video: MMCSS "Games" + prioridad más alta.
    UserInteractive,
    /// Trabajo que el usuario espera (envío RTMP, codificación).
    UserInitiated,
    /// Trabajo de fondo (grabación, limpieza).
    Utility,
    /// Mezcla de audio: MMCSS "Pro Audio".
    Audio,
}

/// Ajusta la prioridad del hilo actual. Devuelve `false` si el sistema la rechazó.
pub fn set_thread_qos(qos: ThreadQos) -> bool {
    let (mmcss, priority): (Option<PCWSTR>, THREAD_PRIORITY) = match qos {
        ThreadQos::UserInteractive => (Some(w!("Games")), THREAD_PRIORITY_HIGHEST),
        ThreadQos::Audio => (Some(w!("Pro Audio")), THREAD_PRIORITY_HIGHEST),
        ThreadQos::UserInitiated => (None, THREAD_PRIORITY_ABOVE_NORMAL),
        ThreadQos::Utility => (None, THREAD_PRIORITY_BELOW_NORMAL),
    };
    if let Some(task) = mmcss {
        let mut index = 0u32;
        // SAFETY: `task` es una cadena estática terminada en NUL y `index` vive
        // durante la llamada. El handle MMCSS se deja abierto a propósito: se
        // libera solo al terminar el hilo, que es lo que queremos.
        let registered = unsafe { AvSetMmThreadCharacteristicsW(task, &mut index) };
        if let Err(e) = registered {
            log::debug!("MMCSS no disponible: {e}");
        }
    }
    // SAFETY: GetCurrentThread devuelve un pseudo-handle válido del hilo actual.
    unsafe { SetThreadPriority(GetCurrentThread(), priority) }.is_ok()
}

struct Timer(HANDLE);

impl Drop for Timer {
    fn drop(&mut self) {
        // SAFETY: el handle lo creó CreateWaitableTimerExW y sólo se cierra aquí.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

thread_local! {
    static TIMER: RefCell<Option<Timer>> = const { RefCell::new(None) };
}

fn high_resolution_timer() -> Option<HANDLE> {
    TIMER.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            // SAFETY: sin atributos ni nombre; el handle devuelto queda en `Timer`.
            let created = unsafe {
                CreateWaitableTimerExW(None, PCWSTR::null(), CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0)
            };
            *slot = created.ok().map(Timer);
        }
        slot.as_ref().map(|t| t.0)
    })
}

/// Duerme `d` con precisión de submilisegundo. `thread::sleep` en Windows
/// redondea a la resolución del reloj del sistema (~15,6 ms), lo que a 60 fps
/// produce tirones; el temporizador de alta resolución no.
pub fn precise_sleep(d: Duration) {
    if d.is_zero() {
        return;
    }
    let Some(timer) = high_resolution_timer() else {
        std::thread::sleep(d);
        return;
    };
    // Tiempo relativo en unidades de 100 ns (negativo = relativo).
    let due = -((d.as_nanos() / 100).max(1) as i64);
    // SAFETY: `timer` es un handle válido de este hilo y `due` vive durante la llamada.
    let armed = unsafe { SetWaitableTimer(timer, &due, 0, None, None, false) };
    if armed.is_err() {
        std::thread::sleep(d);
        return;
    }
    // SAFETY: esperar un handle válido.
    unsafe { WaitForSingleObject(timer, INFINITE) };
}

fn filetime_secs(t: FILETIME) -> f64 {
    ((u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)) as f64 / 1e7
}

/// Segundos de CPU (usuario + núcleo) que lleva consumidos el proceso.
pub fn cpu_time_secs() -> f64 {
    let (mut creation, mut exit, mut kernel, mut user) = Default::default();
    // SAFETY: pseudo-handle del proceso actual y punteros a variables locales.
    let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut creation, &mut exit, &mut kernel, &mut user) };
    if ok.is_err() {
        return 0.0;
    }
    filetime_secs(kernel) + filetime_secs(user)
}

/// Tiempo de CPU (usuario + núcleo) que lleva consumido el hilo actual. Comparado
/// con el tiempo de reloj dice si el hilo trabajaba o esperaba. `ZERO` si falla.
pub fn thread_cpu_time() -> Duration {
    let (mut creation, mut exit, mut kernel, mut user) = Default::default();
    // SAFETY: pseudo-handle del hilo actual y punteros a variables locales.
    let ok = unsafe { GetThreadTimes(GetCurrentThread(), &mut creation, &mut exit, &mut kernel, &mut user) };
    if ok.is_err() {
        return Duration::ZERO;
    }
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    Duration::from_nanos((ticks(kernel) + ticks(user)).saturating_mul(100))
}

/// Memoria privada comprometida del proceso, en bytes.
pub fn phys_footprint() -> Option<u64> {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    // SAFETY: la estructura EX empieza con PROCESS_MEMORY_COUNTERS y `cb` declara su tamaño real.
    let ok = unsafe {
        GetProcessMemoryInfo(GetCurrentProcess(), (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(), size)
    };
    ok.ok().map(|_| counters.PrivateUsage as u64)
}

/// Mantiene el equipo y la pantalla despiertos mientras existe (durante una emisión).
pub struct KeepAwake(EXECUTION_STATE);

impl KeepAwake {
    pub fn begin(reason: &str) -> KeepAwake {
        log::debug!("evitando la suspensión: {reason}");
        // SAFETY: sólo cambia el estado de ejecución del hilo actual.
        let previous = unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED) };
        KeepAwake(previous)
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        // SAFETY: restaura el estado anterior (ES_CONTINUOUS sin requisitos si no había).
        unsafe { SetThreadExecutionState(if self.0.0 == 0 { ES_CONTINUOUS } else { self.0 }) };
    }
}

fn registry_string(key: PCWSTR, value: PCWSTR) -> Option<String> {
    let mut buf = [0u16; 256];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: `buf` y `len` describen un búfer válido; RRF_RT_REG_SZ garantiza el NUL final.
    let status = unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, key, value, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr().cast()), Some(&mut len))
    };
    status.is_ok().then(|| {
        let chars = (len as usize / 2).saturating_sub(1);
        String::from_utf16_lossy(&buf[..chars]).trim().to_owned()
    })
}

fn registry_dword(key: PCWSTR, value: PCWSTR) -> Option<u32> {
    let mut data = 0u32;
    let mut len = 4u32;
    // SAFETY: `data` es un DWORD válido y `len` su tamaño.
    let status = unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, key, value, RRF_RT_REG_DWORD, None, Some((&mut data as *mut u32).cast()), Some(&mut len))
    };
    status.is_ok().then_some(data)
}

/// Versión de Windows, p. ej. "Windows 11 24H2 (10.0.26300)".
pub fn os_version() -> String {
    let key = w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
    let build: u32 = registry_string(key, w!("CurrentBuildNumber")).and_then(|b| b.parse().ok()).unwrap_or(0);
    let major = if build >= 22000 { 11 } else { 10 };
    let display = registry_string(key, w!("DisplayVersion")).unwrap_or_default();
    let ubr = registry_dword(key, w!("UBR")).unwrap_or(0);
    format!("Windows {major} {display} (10.0.{build}.{ubr})").replace("  ", " ")
}

/// Nombre comercial del procesador.
pub fn cpu_name() -> String {
    registry_string(w!(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0"), w!("ProcessorNameString"))
        .unwrap_or_else(|| "CPU desconocida".to_owned())
}

/// Fija el AppUserModelID del proceso (agrupa ventanas e íconos en la barra de tareas).
pub fn set_app_id(id: &str) -> bool {
    let id = HSTRING::from(id);
    // SAFETY: `id` es una cadena terminada en NUL que vive durante la llamada.
    unsafe { windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(&id) }.is_ok()
}

/// Pide a Windows que trate al proceso como si estuviera en primer plano aunque
/// la ventana esté tapada o minimizada: sin EcoQoS (hilos en núcleos de eficiencia
/// a baja frecuencia) y respetando su [`FineTimer`]. `false` si lo rechazó.
pub fn disable_power_throttling() -> bool {
    use windows::Win32::System::Threading::{
        PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling,
        SetProcessInformation,
    };
    // Controlar un bit con el estado apagado = "nunca aplicarlo".
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0,
    };
    // SAFETY: pseudo-handle del proceso actual y estructura local del tamaño indicado.
    unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            &state as *const _ as *const _,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    }
    .map_err(|e| log::debug!("No se pudo desactivar EcoQoS: {e}"))
    .is_ok()
}

/// Reloj del sistema a 1 ms mientras vive. Los drivers de codificación esperan
/// con la granularidad del reloj: con los 15,6 ms por defecto, el H.264 de AMD
/// no llega a 1080p60.
pub struct FineTimer(bool);

impl FineTimer {
    pub fn begin() -> Self {
        // SAFETY: sin punteros; se compensa con timeEndPeriod al soltarlo.
        let ok = unsafe { windows::Win32::Media::timeBeginPeriod(1) } == 0;
        if !ok {
            log::debug!("El sistema no admite el reloj de 1 ms");
        }
        FineTimer(ok)
    }
}

impl Drop for FineTimer {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: empareja el timeBeginPeriod(1) que tuvo éxito.
            unsafe { windows::Win32::Media::timeEndPeriod(1) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn precise_sleep_jitter() {
        let target = Duration::from_micros(16_667);
        let mut errors: Vec<f64> = (0..300)
            .map(|_| {
                let start = Instant::now();
                precise_sleep(target);
                (start.elapsed().as_secs_f64() - target.as_secs_f64()).abs() * 1000.0
            })
            .collect();
        errors.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p99 = errors[(errors.len() * 99) / 100 - 1];
        assert!(p99 < 2.0, "p99 del error = {p99:.3} ms");
    }

    #[test]
    fn spawn_detached_survives_panic() {
        spawn_detached("onda-test-panic", || panic!("pánico de prueba"));
        let (tx, rx) = std::sync::mpsc::channel();
        spawn_detached("onda-test-ok", move || tx.send(42).unwrap());
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 42);
    }

    #[test]
    fn thread_cpu_time_grows_with_work_not_with_sleep() {
        let before = thread_cpu_time();
        let start = Instant::now();
        let mut x = 0u64;
        while start.elapsed() < Duration::from_millis(200) {
            x = std::hint::black_box(x.wrapping_add(1));
        }
        let worked = thread_cpu_time() - before;
        assert!(worked >= Duration::from_millis(100), "trabajo: {worked:?}");
        let before = thread_cpu_time();
        std::thread::sleep(Duration::from_millis(200));
        let slept = thread_cpu_time().saturating_sub(before);
        assert!(slept < Duration::from_millis(40), "durmiendo: {slept:?}");
    }

    #[test]
    fn cpu_and_memory_are_positive() {
        let mut x = 0u64;
        for i in 0..5_000_000u64 {
            x = x.wrapping_add(i * i);
        }
        std::hint::black_box(x);
        assert!(cpu_time_secs() > 0.0);
        assert!(phys_footprint().unwrap() > 0);
    }

    #[test]
    fn os_and_cpu_names() {
        assert!(os_version().starts_with("Windows "), "{}", os_version());
        assert!(!cpu_name().is_empty());
    }

    #[test]
    fn keep_awake_and_qos_do_not_fail() {
        let _awake = KeepAwake::begin("prueba");
        assert!(set_thread_qos(ThreadQos::Utility));
    }

    #[test]
    fn power_throttling_can_be_turned_off_for_the_process() {
        use windows::Win32::System::Threading::{
            GetCurrentProcess, GetProcessInformation, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling,
        };
        assert!(disable_power_throttling());
        let mut state = PROCESS_POWER_THROTTLING_STATE { Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION, ..Default::default() };
        // SAFETY: estructura local del tamaño indicado.
        unsafe {
            GetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                &mut state as *mut _ as *mut _,
                std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            )
        }
        .unwrap();
        assert_ne!(state.ControlMask & PROCESS_POWER_THROTTLING_EXECUTION_SPEED, 0, "{state:?}");
        assert_eq!(state.StateMask & PROCESS_POWER_THROTTLING_EXECUTION_SPEED, 0, "{state:?}");
        // Sin ventana visible (minimizada, selftest) Windows 11 ignora el reloj fino.
        assert_ne!(state.ControlMask & PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, 0, "{state:?}");
        assert_eq!(state.StateMask & PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, 0, "{state:?}");
    }

    #[test]
    fn fine_timer_makes_one_millisecond_sleeps_short() {
        use windows::Win32::System::Threading::Sleep;
        assert!(disable_power_throttling());
        let _timer = FineTimer::begin();
        let start = std::time::Instant::now();
        for _ in 0..20 {
            // SAFETY: sin punteros.
            unsafe { Sleep(1) };
        }
        let average = start.elapsed() / 20;
        assert!(average < Duration::from_millis(4), "Sleep(1) dura {average:?}");
    }
}
