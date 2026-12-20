# Diagnóstico de tirones del compositor — plan de implementación

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Que el registro diga, en una sola línea, qué etapa del compositor se llevó el tiempo y si el hilo esperaba o trabajaba cuando una imagen llega más de 100 ms tarde.

**Architecture:** La lógica pura (etapas, ventana entre imágenes, decisión, texto y límite de avisos) vive en `src/engine/core/hitch.rs` y se prueba con tiempos sintéticos. `compositor_loop` mide cada etapa siempre (reemplaza `time_stage`, que sólo medía con `ONDA_FRAME_TIMINGS=1`) y le pasa los tiempos. El tiempo de CPU del hilo sale de `GetThreadTimes`, en `crates/platform`.

**Tech Stack:** Rust, windows-rs 0.62 (`Win32_System_Threading`), `log`.

**Spec:** `docs/superpowers/specs/2026-12-19-diagnostico-tirones-design.md`

## Global Constraints

- Umbral de tirón: retraso > 100 ms (`Duration::from_millis(100)`), con retraso = momento en que se despierta − `next` planificado.
- Como mucho un aviso cada 10 s; el siguiente lleva el sufijo ` (+N tirones callados)`.
- Aviso con `log::warn!`, en español, con este formato exacto (ms enteros truncados con `as_millis()`):
  `tirón: la imagen llegó 182 ms tarde (6 saltadas); se fue en esperar a la GPU 176 ms; el hilo esperaba (CPU 2 ms de 213 ms); armar 4, GPU 176, vista previa 1, codificar 1, leer escena 0, dormir de más 0, otros 1 ms`
- «esperaba» si CPU del hilo × 2 < ventana; si no, «trabajaba».
- Todo el `unsafe` va en `crates/platform`; la app tiene `forbid(unsafe_code)`.
- Cabecera `// SPDX-License-Identifier: GPL-3.0-only` en los archivos nuevos.
- Commits terminan con `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Review Focus

1. Volver de «nada que dibujar» (ventana oculta y sin emisión) o el arranque de una emisión: el reloj se reinicia y no debe salir aviso. Lo cubre `reset_skips_the_next_window` (Task 2) y las llamadas a `reset` en el bucle (Task 3).
2. Tiempo fuera de las etapas medidas como mayor parte: el aviso no debe culpar a una etapa. Lo cubre `unmeasured_time_is_reported_as_other` (Task 2).
3. Muchos tirones seguidos (p. ej. el equipo sale de suspensión): una línea, no una por imagen. Lo cubre `reports_are_rate_limited_with_a_count` (Task 2).
4. Etapas que no se ejecutan en una vuelta (escena estática sin re-render): la medición no debe inventar tiempo. `Stages` empieza en cero en cada vuelta (Task 3).
5. Coste siempre activo: sólo `Instant::now()` alrededor de cada etapa y una llamada a `GetThreadTimes` por imagen procesada; nada de asignaciones por imagen salvo cuando hay aviso.

---

### Task 1: Tiempo de CPU del hilo actual

**Files:**
- Modify: `crates/platform/src/process.rs`

**Interfaces:**
- Produces: `pub fn thread_cpu_time() -> std::time::Duration` (usuario + núcleo del hilo actual; `Duration::ZERO` si la llamada falla).

- [ ] **Step 1: Write the failing test** en `mod tests` de `process.rs`:

```rust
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
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p onda-platform --lib process::tests::thread_cpu_time`
Expected: FAIL de compilación, `cannot find function thread_cpu_time`.

- [ ] **Step 3: Implement `thread_cpu_time()`** con `GetThreadTimes(GetCurrentThread(), …)`; convertir `kernel + user` (unidades de 100 ns) a `Duration::from_nanos(x * 100)`. Comentario `// SAFETY:` como en `cpu_time_secs`.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p onda-platform --lib process::tests`
Expected: PASS (todas las de `process`).

- [ ] **Step 5: Commit**

```bash
git add crates/platform/src/process.rs
git commit -m "feat(platform): tiempo de CPU del hilo actual"
```

---

### Task 2: Lógica pura del aviso de tirón

**Files:**
- Create: `src/engine/core/hitch.rs`
- Modify: `src/engine/core.rs` (sólo `mod hitch;` junto a `mod enhanced_session;`)

**Interfaces:**
- Produces (todo `pub(super)`):
  - `enum Stage { Compose, GpuWait, Preview, Encode, Scene, Oversleep }` con `Clone, Copy, Debug, PartialEq, Eq`; `const ALL: [Stage; 6]` en ese orden; `fn label(self) -> &'static str` (larga: «armar la imagen», «esperar a la GPU», «publicar la vista previa», «entregar a los codificadores», «leer la escena», «dormir de más»); `fn short(self) -> &'static str` («armar», «GPU», «vista previa», «codificar», «leer escena», «dormir de más»).
  - `struct Stages` (`Clone, Copy, Debug, Default, PartialEq`): `fn add(&mut self, Stage, Duration)`, `fn get(&self, Stage) -> Duration`, `fn time<T>(&mut self, Stage, impl FnOnce() -> T) -> T`, `fn total(&self) -> Duration`.
  - `struct HitchReport { pub late: Duration, pub skipped: u64, pub dominant: Option<Stage>, pub waiting: bool, pub cpu: Duration, pub wall: Duration, pub stages: Stages, pub other: Duration, pub suppressed: u32 }` con `Clone, Debug` e `impl Display` (formato de Global Constraints).
  - `struct HitchWatch`: `fn new(min_gap: Duration) -> Self`, `fn add(&mut self, &Stages)`, `fn add_sleep(&mut self, asked: Duration, actual: Duration)` (suma `actual − asked` a `Oversleep` y `asked` al descanso pedido), `fn reset(&mut self)`, `fn tick(&mut self, now: Instant, cpu: Duration, late: Duration, skipped: u64) -> Option<HitchReport>`.
  - `const HITCH_THRESHOLD: Duration = 100 ms`.

Semántica de `tick`: sin ventana abierta (al empezar o tras `reset`) sólo abre la ventana en `(now, cpu)` y devuelve `None`. Con ventana: `wall = now − inicio`, `cpu = cpu − cpu_inicio` (saturando), `other = wall − stages.total() − descanso pedido` (saturando). Si `late > HITCH_THRESHOLD`: si hubo aviso hace menos de `min_gap`, `suppressed += 1` y `None`; si no, informe con `suppressed` tomado (vuelve a 0). `dominant` = etapa con más tiempo; `None` si `other` la supera. Siempre reabre la ventana en `(now, cpu)` con etapas y descanso a cero. Texto de la etapa dominante: «se fue en {label} {ms} ms»; sin dominante: «se fue fuera de las etapas medidas {other} ms».

- [ ] **Step 1: Write the failing tests** en `#[cfg(test)] mod tests` de `hitch.rs` (con `ms(n) = Duration::from_millis(n)` y `t0 = Instant::now()`):
  - `no_report_without_delay`: `tick(t0, ms(0), ms(0), 0)` → `None`; `add` de `Compose` 10 ms; `tick(t0+ms(33), ms(5), ms(0), 0)` → `None`.
  - `each_inflated_stage_is_named`: para cada `stage` de `Stage::ALL`: watch nuevo, se abre en `t0`; todas las etapas 1 ms y `stage` 150 ms (para `Oversleep`, `add_sleep(ms(20), ms(170))` en lugar de `add`); `tick(t0+ms(190), ms(2), ms(150), 4)` → `Some(r)` con `r.dominant == Some(stage)` y `r.skipped == 4`.
  - `unmeasured_time_is_reported_as_other`: sin etapas; `tick(t0+ms(200), ms(1), ms(170), 5)` → `dominant == None`, el texto contiene `"se fue fuera de las etapas medidas 200 ms"`.
  - `waiting_and_working_are_told_apart`: ventana de 200 ms con `GpuWait` 190 ms; con CPU 2 ms → `waiting` y el texto contiene `"el hilo esperaba (CPU 2 ms de 200 ms)"`; con CPU 150 ms → `!waiting` y contiene `"el hilo trabajaba (CPU 150 ms de 200 ms)"`.
  - `reports_are_rate_limited_with_a_count`: `new(Duration::from_secs(10))`; abierto en `t0`; tirones (late 150 ms) en `t0+0,2 s` → `Some` con `suppressed == 0`; en `+0,4 s` y `+0,6 s` → `None`; en `+10,3 s` → `Some` con `suppressed == 2` y texto que termina en `" (+2 tirones callados)"`; en `+20,5 s` → `Some` con `suppressed == 0`.
  - `reset_skips_the_next_window`: abierto, `reset()`, `tick(t0+ms(600), _, ms(500), 15)` → `None`; luego `tick(t0+ms(800), _, ms(150), 4)` → `Some`.
  - `report_text_matches_the_format`: `Compose` 4, `GpuWait` 176, `Preview` 1, `Encode` 1, `add_sleep(ms(30), ms(30))`; `tick(t0+ms(213), ms(2), ms(182), 6)`; `to_string()` igual a la línea exacta de Global Constraints.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --bin onda hitch::`
Expected: FAIL de compilación (tipos sin definir).

- [ ] **Step 3: Implement** los tipos y funciones de Interfaces en `hitch.rs`. `Stages` guarda `[Duration; 6]` indexado por `stage as usize`. Doc del módulo en español: para qué sirve y cómo leer el aviso.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test --bin onda hitch::`
Expected: PASS, 7 pruebas.

- [ ] **Step 5: Commit**

```bash
git add src/engine/core/hitch.rs src/engine/core.rs
git commit -m "feat(motor): lógica del aviso de tirón: etapa dominante, esperando o trabajando, y límite de avisos"
```

---

### Task 3: Medir siempre en el bucle y avisar

**Files:**
- Modify: `src/engine/core.rs` (`Inner`, su constructor, `compositor_loop`, `time_stage`, nueva prueba)
- Modify: `docs/rendimiento.md` (sección «Prueba larga (1 h)»: cómo leer el aviso)

**Interfaces:**
- Consumes: `platform::process::thread_cpu_time()` (Task 1); `hitch::{Stage, Stages, HitchWatch, HitchReport, HITCH_THRESHOLD}` (Task 2).
- Produces (sólo pruebas): en `Inner`, `#[cfg(test)] stall: Mutex<Option<(hitch::Stage, Duration)>>` y `#[cfg(test)] hitch_reports: Mutex<Vec<hitch::HitchReport>>`; función libre `fn stall(inner: &Inner, stage: hitch::Stage)` que en pruebas toma el `stall` si coincide la etapa y duerme ese tiempo, y fuera de pruebas no hace nada (`#[cfg(not(test))]` con cuerpo vacío e `#[inline(always)]`).

Reparto de etapas en `compositor_loop`:
- `Scene`: desde el inicio de la vuelta hasta `let now = Instant::now()` (en todas las vueltas, también las que duermen), y desde `now` hasta justo antes de `platform::with_pool` en la vuelta que procesa.
- Sueño: `asked = next − now`; se mide lo dormido de verdad y se llama a `watch.add_sleep(asked, actual)`. `stall(…, Oversleep)` va entre el `sleep` y la medida.
- `Compose`: `submit_scene` (programa y sólo preview), `comp.submit_frame` del preview, el respaldo `comp.render` y el `render_frame` de la alerta de prueba.
- `GpuWait`: `comp.complete_render(pending)` (programa y `PreviewOnly`).
- `Preview`: `render_preview_from_output` y todo el bloque de publicar el preview (`publish_shared` / `read_bgra` y los cerrojos).
- `Encode`: el bucle de `encode_at`.
- Cada vuelta que procesa usa un `Stages` nuevo (`frame`); al final, `watch.add(&frame)`.
- Justo después de calcular `skipped`: `late = now.saturating_duration_since(planned)` con `planned` = `next` antes de `next = following`; `watch.tick(now, thread_cpu_time(), late, skipped)`; si hay informe, `log::warn!("{report}")` y, en pruebas, se guarda en `hitch_reports`.
- `watch.reset()` donde hoy se pone `previous_tick = None` (rama «nada que dibujar» y cambio de `started`).
- `HitchWatch::new(HITCH_REPORT_GAP)` con `const HITCH_REPORT_GAP: Duration` = 10 s, y `Duration::ZERO` bajo `#[cfg(test)]` (la prueba del motor necesita varios avisos seguidos; el límite ya lo prueba Task 2).
- `ONDA_FRAME_TIMINGS=1`: se elimina `time_stage` y los acumuladores `program/preview/submit`; la línea por imagen sale de `frame`: `frame live={is_live:?} saltados={skipped} escena={:.2} armar={:.2} gpu={:.2} preview={:.2} envío_vt={:.2} otros={:.2} total={:.2} margen={:.2} ms`, con `otros = total − frame.total()`.

- [ ] **Step 1: Write the failing test** `hitch_report_names_the_stalled_stage` en `core.rs`, junto a las pruebas del motor (sin `#[ignore]`, como `recording_quality_uses_dedicated_high_bitrate_encoder_and_releases_cleanly`): config 1280×720 a 30 fps, sin micrófono ni audio del sistema, grabación a un `tempfile::tempdir()`, escena de un `SourceKind::Color`; `set_preview_size(Canvas::Main, 320, 180)`; `start_record`; 1 s de calentamiento llamando a `preview_seen()` cada 50 ms. Para cada `stage` de `Stage::ALL`: vaciar `hitch_reports`; poner `stall = Some((stage, ms(200)))`; mientras el `stall` siga puesto (máx. 3 s), `preview_seen()` y `set_scene` con otro color cada 50 ms (fuerza el re-render); luego esperar hasta 1 s a que haya un informe; `assert!(reports.iter().any(|r| r.dominant == Some(stage) && r.late > HITCH_THRESHOLD), "{stage:?}: {reports:?}")`. Al final `stop_record`, `wait_for_outputs`, `shutdown`.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --bin onda hitch_report_names_the_stalled_stage`
Expected: FAIL de compilación (`stall` y `hitch_reports` no existen en `Inner`).

- [ ] **Step 3: Implement** el reparto de etapas, `HitchWatch` en el bucle, los campos de prueba de `Inner` y la nueva línea de `ONDA_FRAME_TIMINGS`, como se describe arriba.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test --bin onda hitch`
Expected: PASS (las 7 de `hitch::` y la del motor).

- [ ] **Step 5: Document** en `docs/rendimiento.md`, al final del párrafo «Los 6 frames retrasados»: desde ahora el registro escribe una línea `tirón: …` cuando una imagen llega más de 100 ms tarde; qué significa cada parte; «esperaba» frente a «trabajaba»; y que `ONDA_FRAME_TIMINGS=1` separa ahora la espera a la GPU (`gpu=`).

- [ ] **Step 6: Full suite**

Run: `cargo test --workspace 2>&1 | tail -n 30`
Expected: 0 fallos; app ≥ 364 pasadas (356 + 8), platform ≥ 61 pasadas (60 + 1).

- [ ] **Step 7: Commit**

```bash
git add src/engine/core.rs docs/rendimiento.md
git commit -m "feat(motor): el compositor mide cada etapa siempre y avisa en el registro cuando una imagen llega más de 100 ms tarde"
```
