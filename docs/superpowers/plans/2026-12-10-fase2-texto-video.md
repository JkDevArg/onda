# Fase 2: texto y vídeo — plan de implementación

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Que las fuentes de texto, cuenta atrás y vídeo se dibujen en Windows.

**Architecture:** El texto se pinta con DirectWrite + Direct2D sobre un bitmap WIC en
memoria (BGRA premultiplicado) y entra en la caché de rasters que ya existe. El vídeo se
lee con `IMFSourceReader` sobre el dispositivo D3D11 compartido, reutilizando las piezas
del lector de la cámara, y el bucle de reproducción del original se porta encima.

**Tech Stack:** Rust, windows-rs 0.62 (DirectWrite, Direct2D, WIC, Media Foundation).

**Spec:** `docs/superpowers/specs/2026-12-10-fase2-texto-video-design.md` (y la del port,
`docs/superpowers/specs/2026-12-10-port-windows-design.md`).

## Global Constraints

- Todo el código `unsafe` va en `crates/platform`; la app sigue con `forbid(unsafe_code)`.
- Cada bloque `unsafe` lleva su comentario `// SAFETY:`.
- Cabecera SPDX de GPL-3.0 en los archivos nuevos, como el resto del crate.
- No fijar versiones de dependencias de memoria: las features nuevas son de `windows`
  0.62 que ya está en el `Cargo.toml`.
- El vídeo no pasa por la CPU en la ruta normal (solo en el respaldo por software).
- Las pruebas que necesitan GPU o Media Foundation corren en esta PC; el MP4 de prueba
  es sintético (patrón + tono), sin datos de personas.
- Commits terminan con `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`; nunca push.

## Review Focus

1. Texto con emojis o escrituras sin glifo en Segoe UI: DirectWrite debe usar su
   respaldo de fuentes y no caer ni dibujar cajas vacías en silencio.
2. Texto gigante (tamaño 2000 y muchos caracteres): tarjeta de más de 16384 px → `None`,
   sin pánico ni asignar gigas.
3. Vídeo que se borra o se cambia mientras se reproduce: el lector devuelve error, el
   reproductor espera a que reaparezca como el original, sin pánico.
4. Archivo sin pista de audio, o con audio pero sin vídeo: se reproduce lo que haya.
5. Vídeo de lado impar (p. ej. 853×480): el pool lo recorta a par (`output_pool` ya lo
   hace) y la copia no sale del tamaño de la textura.

Cada uno tiene su prueba en la tarea que lo posee.

---

### Task 1: Texto en la plataforma (`platform::text`)

**Files:**
- Create: `crates/platform/src/text.rs`
- Modify: `crates/platform/src/lib.rs` (`pub mod text;`)
- Modify: `crates/platform/Cargo.toml` (features `Win32_Graphics_Direct2D`,
  `Win32_Graphics_Direct2D_Common`, `Win32_Graphics_DirectWrite`, `Win32_Graphics_Imaging`)

**Interfaces:**
- Produces:
  - `pub enum Family { System, Rounded, Serif, Mono }`
  - `pub struct Font { pub family: Family, pub size: f32, pub weight: u16, pub tabular: bool }`
    (`weight`: 400/600/700/900, como `DWRITE_FONT_WEIGHT`)
  - `pub fn measure(text: &str, font: &Font) -> Option<(f32, f32)>`: caja de una línea, sin
    ajuste de línea; `None` si el texto está vacío.
  - `pub struct Fill { pub x: f32, pub y: f32, pub w: f32, pub h: f32, pub rgb: u32, pub alpha: f32, pub radius: f32 }`
  - `pub struct TextRun { pub text: String, pub font: Font, pub rgb: u32, pub x: f32, pub y: f32 }`
  - `pub struct Card { pub width: u32, pub height: u32, pub fills: Vec<Fill>, pub texts: Vec<TextRun> }`
  - `pub fn rasterize(card: &Card) -> Option<Vec<u8>>`: BGRA premultiplicado,
    `width*height*4` bytes, origen arriba a la izquierda; `None` si algún lado es 0 o > 16384.

Familias: System → «Segoe UI»; Rounded → «Segoe UI»; Serif → «Cambria»; Mono →
«Cascadia Mono» si está instalada, si no «Consolas». Cifras tabulares con la
característica `tnum` en el `IDWriteTextLayout`. Antialias en escala de grises
(`D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE`). Fábricas: DirectWrite compartida y Direct2D
multihilo en `OnceLock`; WIC se crea por llamada tras `CoInitializeEx(MTA)` (ignorando
`RPC_E_CHANGED_MODE`).

- [ ] **Step 1: Escribir las pruebas que fallan** en `text.rs` (`mod tests`):
  - `measure_grows_with_size_and_length`: `measure("Hola", 40)` < `measure("Hola", 80)` en
    ancho y alto; `measure("Hola mundo", 40).0 > measure("Hola", 40).0`; `measure("", f)` es `None`.
  - `tabular_digits_have_the_same_width`: con `tabular: true`, `measure("111")` y
    `measure("888")` tienen el mismo ancho (±0,5 px), para System y Mono.
  - `rasterize_draws_ink_inside_the_card`: una tarjeta 400×120 con «Onda» blanco a 80 px
    tiene píxeles con alfa > 200 y todos los bytes fuera de la caja medida son 0.
  - `fill_is_premultiplied_with_its_color`: relleno 0x336699 alfa 0,5 en toda la tarjeta →
    el píxel del centro es BGRA ≈ (0x4C, 0x33, 0x19, 0x80) (±2).
  - `oversized_or_empty_cards_are_none`: 0×10 y 20000×10 → `None`.
  - `emoji_falls_back_to_a_font_with_glyphs`: «Hola 🎉» tiene tinta en la zona del emoji
    (la mitad derecha de su caja medida).
- [ ] **Step 2: Correr y verlas fallar.** `cargo test -q -p onda-platform text::` →
  no compila (módulo inexistente).
- [ ] **Step 3: Implementar `text.rs`** con las interfaces de arriba.
- [ ] **Step 4: Correr y verlas pasar.** `cargo test -q -p onda-platform text::` → 6 passed.
- [ ] **Step 5: Commit** `feat(platform): texto con DirectWrite y Direct2D`.

### Task 2: Texto y cuenta atrás en el compositor

**Files:**
- Modify: `src/engine/compositor.rs` (compose de `Text` y `Countdown`, `countdown_size`,
  quitar `approx_text_size`; `text_raster` queda solo para el chat)

**Interfaces:**
- Consumes: `platform::text::{Family, Font, Card, Fill, TextRun, measure, rasterize}`;
  `PixelBuffer::from_bgra(w, h, &bytes)`.
- Produces: `fn text_card(text: &str, size: f32, rgb: u32) -> Option<Card>` (System,
  negrita 700, `tabular: false`, tamaño `clamp(4, 2000)`, tarjeta del tamaño medido
  redondeado hacia arriba); `fn countdown_card(text: &str, style: &CountdownStyle) -> Option<Card>`
  (fuente por `style.font`, peso Regular 400 / Semibold 600 / Bold 700 / Black 900,
  `tabular: true`; con `background`, relleno `bg_rgb`/`bg_opacity`/`bg_radius` y margen
  `bg_padding.clamp(0, 1000).round()` por lado); `pub fn countdown_size` igual que el
  original: el mayor tamaño de tarjeta entre `layout_texts()`.

- [ ] **Step 1: Escribir las pruebas que fallan** (en el `mod tests` del compositor):
  - `text_source_draws_a_raster_of_its_measured_size`: una escena con `Text { "Onda", 96, 0xFFFFFF }`
    → `compose` da una capa `Raster` cuyo buffer mide lo que `measure` (redondeado).
  - `countdown_digits_have_fixed_width` (portada del original): «11:11» y «88:88» dan el mismo `countdown_size`.
  - `countdown_fonts_are_distinct` (portada): System y Serif con el mismo texto dan anchos distintos.
  - La existente `countdown_box_grows_with_padding` sigue pasando.
  - `huge_text_does_not_panic`: `Text` de 5000 caracteres a 2000 px → sin capa y sin pánico.
- [ ] **Step 2: Correr y verlas fallar.** `cargo test -q --bin onda compositor::` → las
  nuevas fallan (sin capa: `text_raster` devuelve `None`).
- [ ] **Step 3: Implementar** `text_card`, `countdown_card` y el compose; quitar `approx_text_size`.
- [ ] **Step 4: Correr y verlas pasar.** `cargo test -q --bin onda compositor::` → todas pasan.
- [ ] **Step 5: Commit** `feat: texto y cuenta atrás con DirectWrite`.

### Task 3: Lector de vídeo en la plataforma (`platform::media`)

**Files:**
- Create: `crates/platform/src/media.rs`
- Create: `crates/platform/tests/data/patron-2s.mp4` (sintético: `ffmpeg -f lavfi -i
  testsrc2=size=320x240:rate=30 -f lavfi -i sine=frequency=440:sample_rate=48000 -t 2
  -c:v libx264 -pix_fmt yuv420p -c:a aac -ac 2`) y `patron-impar.mp4` (854×480, 1 s, sin audio)
- Modify: `crates/platform/src/camera.rs` (`device_manager`, `reader_attributes`,
  `output_pool`, `copy_sample` pasan a `pub(crate)`)
- Modify: `crates/platform/src/lib.rs` (`pub mod media;`)

**Interfaces:**
- Consumes: las cuatro funciones de `camera.rs` de arriba; `crate::mf::startup()`.
- Produces:
  - `pub struct VideoFile` con `pub fn open(path: &Path) -> anyhow::Result<VideoFile>`,
    `pub fn duration(&self) -> Duration`, `pub fn has_video(&self) -> bool`,
    `pub fn has_audio(&self) -> bool`.
  - `pub fn reader(&self, start: Duration, with_video: bool) -> anyhow::Result<Reader>`
  - `pub struct Reader` con `pub fn next_video(&mut self) -> Option<(PixelBuffer, Duration)>`
    (NV12 en la GPU, tiempo desde el inicio del archivo) y
    `pub fn next_audio(&mut self) -> Option<(Vec<f32>, Duration)>` (float 48 kHz estéreo
    intercalado); ambos `None` al final de su pista o si no la hay.

Audio: pedir `MFAudioFormat_Float`, 48000 Hz, 2 canales al lector (Media Foundation inserta
el resampler); si lo rechaza, pedir solo float y resamplear con el `AudioInput` del
mezclador (que ya resamplea). Sin gestor DXGI si `with_video` es falso.

- [ ] **Step 1: Generar los dos MP4 de prueba** con los comandos de arriba y comprobar con
  `ffprobe` duración y pistas.
- [ ] **Step 2: Escribir las pruebas que fallan** en `media.rs`:
  - `opens_the_pattern`: duración 2 s ±0,1, `has_video` y `has_audio`.
  - `reads_frames_in_order_on_the_gpu`: 60 frames ±2 de 320×240 NV12, tiempos crecientes.
  - `reads_two_seconds_of_stereo_audio`: suma de muestras / 2 / 48000 ≈ 2 s ±0,1.
  - `starts_where_asked`: con `start = 1 s`, el primer frame tiene tiempo ≥ 0,9 s.
  - `odd_sizes_are_cropped_to_even`: `patron-impar.mp4` da frames 854×480 (o 852) pares, y
    `has_audio` es falso y `next_audio` es `None`.
  - `missing_file_is_an_error`: `open("no-existe.mp4")` es `Err`.
- [ ] **Step 3: Correr y verlas fallar.** `cargo test -q -p onda-platform media::` → no compila.
- [ ] **Step 4: Implementar `media.rs`.**
- [ ] **Step 5: Correr y verlas pasar.** `cargo test -q -p onda-platform media::` → 6 passed;
  `cargo test -q -p onda-platform camera::` sigue pasando.
- [ ] **Step 6: Commit** `feat(platform): lector de vídeo con Media Foundation`.

### Task 4: Reproductor de vídeo en el motor

**Files:**
- Modify: `src/engine/media.rs` (portar `play`, `PassEnd`, `wait_inactive`, `run_pass` del
  original `83b84b8:src/engine/media.rs` sobre `platform::media`)
- Modify: `src/obs_import.rs:76` (quitar el aviso de «vídeo»)
- Modify: `src/ui/dialogs.rs` (comentario de `is_supported_video`, ya dice Media Foundation)

**Interfaces:**
- Consumes: `platform::media::{VideoFile, Reader}`; `FrameSlot::schedule/publish`;
  `AudioInput::push_interleaved(samples, 2, Some(instant))`.
- Produces: `VideoPlayer::start(path, slot, control, active, fps)` con la misma firma.

- [ ] **Step 1: Escribir las pruebas que fallan** en `src/engine/media.rs`:
  - `player_publishes_frames_and_audio`: con el patrón, en 1 s el `FrameSlot` cambia de
    generación ≥ 20 veces y `control.audio` recibió muestras.
  - `player_loops`: con `looping = true`, tras 2,5 s sigue llegando imagen.
  - `player_stops_decoding_while_nobody_watches`: con `active = false`, la generación no
    cambia en 0,5 s; al volver a `true`, cambia.
  - `player_waits_for_a_missing_file`: ruta inexistente → no hay pánico y soltar el
    reproductor termina en < 1 s.
  (Usan `crates/platform/tests/data/patron-2s.mp4` por `env!("CARGO_MANIFEST_DIR")`.)
- [ ] **Step 2: Correr y verlas fallar.** `cargo test -q --bin onda media::` → fallan (no se publica nada).
- [ ] **Step 3: Portar el bucle** del original.
- [ ] **Step 4: Correr y verlas pasar.** `cargo test -q --bin onda media::` → 4 passed.
- [ ] **Step 5: Commit** `feat: reproducción de vídeo en Windows`.

### Task 5: Comprobación con la ventana y paquete

**Files:**
- Modify: `docs/pruebas-locales.md`, `docs/rendimiento.md` (fila del vídeo si cambia la CPU),
  `dist/Onda-0.2.0-windows-x64/LEEME.txt` (quitar texto, cuenta atrás y vídeo de «no funciona»)

- [ ] **Step 1: Suite completa** `cargo test -q --workspace` → todo pasa.
- [ ] **Step 2: Abrir Onda** (release) con el perfil de demostración, título, cuenta atrás
  y el patrón como vídeo; foto de la ventana con `foto.ps1`: los tres se ven.
- [ ] **Step 3: Grabar 5 s** con el selftest `--video patron-2s.mp4` y comprobar el MP4 con
  `probe_mp4` (vídeo y audio); borrar el MP4.
- [ ] **Step 4: Rehacer el zip** de `dist/` y probarlo descomprimido.
- [ ] **Step 5: Commit** `docs: texto y vídeo en Windows`.
