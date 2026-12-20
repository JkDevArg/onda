// SPDX-License-Identifier: GPL-3.0-only
//! Aviso de tirones del compositor.
//!
//! El bucle de imágenes mide siempre cuánto dura cada etapa (unas pocas lecturas del
//! reloj por imagen). Cuando el hilo se despierta más de 100 ms tarde, se escribe una
//! línea en el registro con la etapa que se llevó el tiempo de la ventana (desde la
//! imagen anterior hasta este despertar) y si el hilo trabajaba o esperaba, según su
//! tiempo de CPU en esa misma ventana. Un ejemplo:
//!
//! `tirón: la imagen llegó 182 ms tarde (6 saltadas); se fue en esperar a la GPU 176 ms;
//! el hilo esperaba (CPU 2 ms de 213 ms); armar 4, GPU 176, …`
//!
//! «Esperaba» con mucha espera a la GPU apunta al driver; con mucho «dormir de más», al
//! planificador de Windows; con «otros» grande, a algo fuera de las etapas medidas.

use std::fmt;
use std::time::{Duration, Instant};

/// Retraso a partir del cual una imagen cuenta como tirón.
pub(super) const HITCH_THRESHOLD: Duration = Duration::from_millis(100);

/// Etapas de una vuelta del bucle de imágenes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stage {
    Compose,
    GpuWait,
    Preview,
    Encode,
    Scene,
    Oversleep,
}

impl Stage {
    pub(super) const ALL: [Stage; 6] =
        [Stage::Compose, Stage::GpuWait, Stage::Preview, Stage::Encode, Stage::Scene, Stage::Oversleep];

    /// Nombre para «se fue en …».
    pub(super) fn label(self) -> &'static str {
        match self {
            Stage::Compose => "armar la imagen",
            Stage::GpuWait => "esperar a la GPU",
            Stage::Preview => "publicar la vista previa",
            Stage::Encode => "entregar a los codificadores",
            Stage::Scene => "preparar la escena (ajustes, capturas y cachés)",
            Stage::Oversleep => "dormir de más",
        }
    }

    /// Nombre corto para el desglose.
    pub(super) fn short(self) -> &'static str {
        match self {
            Stage::Compose => "armar",
            Stage::GpuWait => "GPU",
            Stage::Preview => "vista previa",
            Stage::Encode => "codificar",
            Stage::Scene => "preparar escena",
            Stage::Oversleep => "dormir de más",
        }
    }
}

/// Tiempo acumulado por etapa.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Stages([Duration; Stage::ALL.len()]);

impl Stages {
    pub(super) fn add(&mut self, stage: Stage, elapsed: Duration) {
        self.0[stage as usize] += elapsed;
    }

    pub(super) fn get(&self, stage: Stage) -> Duration {
        self.0[stage as usize]
    }

    /// Ejecuta `work` y suma lo que tardó a `stage`.
    pub(super) fn time<T>(&mut self, stage: Stage, work: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let result = work();
        self.add(stage, start.elapsed());
        result
    }

    pub(super) fn total(&self) -> Duration {
        self.0.iter().sum()
    }
}

/// Lo que se escribe en el registro cuando hay un tirón.
#[derive(Clone, Debug)]
pub(super) struct HitchReport {
    pub late: Duration,
    pub skipped: u64,
    /// La etapa que más tiempo se llevó; `None` si fue tiempo fuera de las etapas.
    pub dominant: Option<Stage>,
    pub waiting: bool,
    pub cpu: Duration,
    pub wall: Duration,
    pub stages: Stages,
    pub other: Duration,
    /// Tirones que no se escribieron desde el aviso anterior.
    pub suppressed: u32,
}

impl fmt::Display for HitchReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ms = |d: Duration| d.as_millis();
        write!(f, "tirón: la imagen llegó {} ms tarde ({} saltadas); ", ms(self.late), self.skipped)?;
        match self.dominant {
            Some(stage) => write!(f, "se fue en {} {} ms; ", stage.label(), ms(self.stages.get(stage)))?,
            None => write!(f, "se fue fuera de las etapas medidas {} ms; ", ms(self.other))?,
        }
        let doing = if self.waiting { "esperaba" } else { "trabajaba" };
        write!(f, "el hilo {doing} (CPU {} ms de {} ms); ", ms(self.cpu), ms(self.wall))?;
        for stage in Stage::ALL {
            write!(f, "{} {}, ", stage.short(), ms(self.stages.get(stage)))?;
        }
        write!(f, "otros {} ms", ms(self.other))?;
        if self.suppressed > 0 {
            write!(f, " (+{} tirones callados)", self.suppressed)?;
        }
        Ok(())
    }
}

/// Ventana entre dos imágenes procesadas y límite de avisos.
pub(super) struct HitchWatch {
    min_gap: Duration,
    /// Inicio de la ventana: instante y CPU del hilo. `None` hasta la primera imagen.
    start: Option<(Instant, Duration)>,
    stages: Stages,
    asked_sleep: Duration,
    last_report: Option<Instant>,
    suppressed: u32,
}

impl HitchWatch {
    pub(super) fn new(min_gap: Duration) -> Self {
        Self {
            min_gap,
            start: None,
            stages: Stages::default(),
            asked_sleep: Duration::ZERO,
            last_report: None,
            suppressed: 0,
        }
    }

    pub(super) fn add(&mut self, stages: &Stages) {
        for stage in Stage::ALL {
            self.stages.add(stage, stages.get(stage));
        }
    }

    /// Un descanso: lo pedido no es causa de nada; lo dormido de más, sí.
    pub(super) fn add_sleep(&mut self, asked: Duration, actual: Duration) {
        self.asked_sleep += asked;
        self.stages.add(Stage::Oversleep, actual.saturating_sub(asked));
    }

    /// El reloj se reinició a propósito: la próxima imagen sólo abre ventana.
    pub(super) fn reset(&mut self) {
        self.start = None;
        self.stages = Stages::default();
        self.asked_sleep = Duration::ZERO;
    }

    /// Cierra la ventana en el despertar de una imagen (`now`, CPU del hilo `cpu`),
    /// devuelve el aviso si llegó tarde y no toca callar, y abre la siguiente.
    pub(super) fn tick(&mut self, now: Instant, cpu: Duration, late: Duration, skipped: u64) -> Option<HitchReport> {
        let window = self.start.replace((now, cpu));
        let stages = std::mem::take(&mut self.stages);
        let asked_sleep = std::mem::take(&mut self.asked_sleep);
        let (start, start_cpu) = window?;
        if late <= HITCH_THRESHOLD {
            return None;
        }
        if self.last_report.is_some_and(|last| now.saturating_duration_since(last) < self.min_gap) {
            self.suppressed += 1;
            return None;
        }
        self.last_report = Some(now);
        let wall = now.saturating_duration_since(start);
        let cpu = cpu.saturating_sub(start_cpu);
        let other = wall.saturating_sub(stages.total()).saturating_sub(asked_sleep);
        let (top, top_time) = Stage::ALL
            .into_iter()
            .map(|stage| (stage, stages.get(stage)))
            .fold((Stage::Compose, Duration::ZERO), |best, s| if s.1 > best.1 { s } else { best });
        Some(HitchReport {
            late,
            skipped,
            dominant: (top_time >= other && !top_time.is_zero()).then_some(top),
            waiting: cpu * 2 < wall,
            cpu,
            wall,
            stages,
            other,
            suppressed: std::mem::take(&mut self.suppressed),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn opened(min_gap: Duration) -> (HitchWatch, Instant) {
        let t0 = Instant::now();
        let mut watch = HitchWatch::new(min_gap);
        assert!(watch.tick(t0, ms(0), ms(0), 0).is_none());
        (watch, t0)
    }

    fn hitch_at(watch: &mut HitchWatch, at: Instant) -> Option<HitchReport> {
        let mut stages = Stages::default();
        stages.add(Stage::GpuWait, ms(150));
        watch.add(&stages);
        watch.tick(at, ms(1), ms(150), 4)
    }

    #[test]
    fn no_report_without_delay() {
        let (mut watch, t0) = opened(Duration::ZERO);
        let mut stages = Stages::default();
        stages.add(Stage::Compose, ms(10));
        watch.add(&stages);
        assert!(watch.tick(t0 + ms(33), ms(5), ms(0), 0).is_none());
    }

    #[test]
    fn each_inflated_stage_is_named() {
        for stage in Stage::ALL {
            let (mut watch, t0) = opened(Duration::ZERO);
            let mut stages = Stages::default();
            for other in Stage::ALL {
                if other != Stage::Oversleep {
                    stages.add(other, ms(1));
                }
            }
            if stage == Stage::Oversleep {
                watch.add_sleep(ms(20), ms(170));
            } else {
                stages.add(stage, ms(150));
                watch.add_sleep(ms(20), ms(21));
            }
            watch.add(&stages);
            let report = watch.tick(t0 + ms(190), ms(2), ms(150), 4).expect("aviso");
            assert_eq!(report.dominant, Some(stage), "{report}");
            assert_eq!(report.skipped, 4);
        }
    }

    #[test]
    fn scene_stage_names_everything_it_covers() {
        let (mut watch, t0) = opened(Duration::ZERO);
        let mut stages = Stages::default();
        stages.add(Stage::Scene, ms(180));
        watch.add(&stages);
        let report = watch.tick(t0 + ms(200), ms(1), ms(170), 5).expect("aviso");
        assert!(report.to_string().contains("se fue en preparar la escena (ajustes, capturas y cachés) 180 ms"), "{report}");
    }

    #[test]
    fn unmeasured_time_is_reported_as_other() {
        let (mut watch, t0) = opened(Duration::ZERO);
        let report = watch.tick(t0 + ms(200), ms(1), ms(170), 5).expect("aviso");
        assert_eq!(report.dominant, None);
        assert!(report.to_string().contains("se fue fuera de las etapas medidas 200 ms"), "{report}");
    }

    #[test]
    fn waiting_and_working_are_told_apart() {
        for (cpu, waiting, text) in [
            (ms(2), true, "el hilo esperaba (CPU 2 ms de 200 ms)"),
            (ms(150), false, "el hilo trabajaba (CPU 150 ms de 200 ms)"),
        ] {
            let (mut watch, t0) = opened(Duration::ZERO);
            let mut stages = Stages::default();
            stages.add(Stage::GpuWait, ms(190));
            watch.add(&stages);
            let report = watch.tick(t0 + ms(200), cpu, ms(170), 5).expect("aviso");
            assert_eq!(report.waiting, waiting);
            assert!(report.to_string().contains(text), "{report}");
        }
    }

    #[test]
    fn reports_are_rate_limited_with_a_count() {
        let (mut watch, t0) = opened(Duration::from_secs(10));
        let first = hitch_at(&mut watch, t0 + ms(200)).expect("primer aviso");
        assert_eq!(first.suppressed, 0);
        assert!(hitch_at(&mut watch, t0 + ms(400)).is_none());
        assert!(hitch_at(&mut watch, t0 + ms(600)).is_none());
        let second = hitch_at(&mut watch, t0 + ms(10_300)).expect("segundo aviso");
        assert_eq!(second.suppressed, 2);
        assert!(second.to_string().ends_with(" (+2 tirones callados)"), "{second}");
        let third = hitch_at(&mut watch, t0 + ms(20_500)).expect("tercer aviso");
        assert_eq!(third.suppressed, 0);
    }

    #[test]
    fn reset_skips_the_next_window() {
        let (mut watch, t0) = opened(Duration::ZERO);
        watch.reset();
        assert!(watch.tick(t0 + ms(600), ms(1), ms(500), 15).is_none());
        assert!(watch.tick(t0 + ms(800), ms(1), ms(150), 4).is_some());
    }

    #[test]
    fn report_text_matches_the_format() {
        let (mut watch, t0) = opened(Duration::ZERO);
        let mut stages = Stages::default();
        stages.add(Stage::Compose, ms(4));
        stages.add(Stage::GpuWait, ms(176));
        stages.add(Stage::Preview, ms(1));
        stages.add(Stage::Encode, ms(1));
        watch.add(&stages);
        watch.add_sleep(ms(30), ms(30));
        let report = watch.tick(t0 + ms(213), ms(2), ms(182), 6).expect("aviso");
        assert_eq!(
            report.to_string(),
            "tirón: la imagen llegó 182 ms tarde (6 saltadas); se fue en esperar a la GPU 176 ms; \
             el hilo esperaba (CPU 2 ms de 213 ms); armar 4, GPU 176, vista previa 1, codificar 1, \
             preparar escena 0, dormir de más 0, otros 1 ms"
        );
    }
}
