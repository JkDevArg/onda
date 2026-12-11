# Fase 2: texto y vídeo en Windows — diseño

Aprobado por el usuario el 2026-12-10. Continúa `2026-12-10-port-windows-design.md`
(fase 2: «texto/imagen/video»). La imagen ya funciona; esto cubre texto y vídeo.

## Por qué

En la ventana real se vio que las fuentes de texto, cuenta atrás y vídeo aparecen en la
lista pero no se dibujan. Para la demo los títulos, la cuenta atrás y los
clips son lo más visible después de la captura. La interfaz no avisa de que faltan.

## Objetivos

- **Texto** (`SourceKind::Text`): se dibuja con DirectWrite, en negrita del sistema, a su
  tamaño y color, igual que en el original (`text_card`).
- **Cuenta atrás** (`SourceKind::Countdown`): fuentes System/Rounded/Serif/Mono, pesos
  Regular/Semibold/Bold/Black, cifras de ancho fijo, caja de fondo opcional con color,
  opacidad, radio y relleno, como `countdown_card` del original.
- **Medidas reales**: `countdown_size` y el tamaño nativo del texto salen de DirectWrite;
  se quita `approx_text_size` («caracteres × 0,6»).
- **Vídeo** (`SourceKind::Video`): MP4/MOV/M4V reproducidos con Media Foundation,
  decodificados en la GPU a NV12 sin pasar por la CPU; audio a 48 kHz estéreo float al
  mezclador; bucle, silencio y pausa del decodificado cuando nadie mira, con la misma
  lógica de reloj que el `media.rs` del original.

## No objetivos

- Tarjeta del chat (`SourceKind::Chat`) y chat en pantalla (`ChatFeed`): usan el mismo
  pintor de tarjetas, pero dependen del login de Twitch/YouTube, que hoy no funciona sin
  las apps OAuth del equipo. Van en un plan aparte; siguen avisando en el log.
- Alertas de Twitch (no meta, ver la spec del port), navegador y quitar fondo (fase 3).
- Formatos nuevos (MKV, WebM): se mantiene la lista del original.

## Anti-objetivos

- Que el vídeo pase por la CPU en la ruta normal.
- Rasterizar texto en el hilo del compositor de forma que bloquee frames: el texto se
  rasteriza una vez por cambio y queda en la caché que ya existe.
- Que un archivo roto, sin pista de vídeo o borrado a mitad tumbe la app.

## Enfoques considerados

1. **DirectWrite + Direct2D sobre un bitmap WIC en memoria** (elegido). Mismo papel que el
   `CGContext` del original: se pinta la tarjeta en BGRA premultiplicado y se sube como
   `PixelBuffer::from_bgra`. Sin contención con el dispositivo D3D11 del compositor,
   probable en pruebas sin ventana.
2. Direct2D directo sobre una textura D3D11 compartida. Ahorra la subida, pero el texto
   cambia como mucho una vez por segundo y ya está en caché; obliga a crear el dispositivo
   con `BGRA_SUPPORT` y a coordinar `gpu.lock()` con Direct2D. Descartado.
3. Vídeo decodificado en la CPU y subido por frame. Más simple, pero rompe el principio de
   la spec del port. Descartado salvo como respaldo cuando la GPU no puede decodificar.

## Diseño

### Plataforma (`crates/platform`)

- `text.rs` (nuevo): fábricas compartidas de DirectWrite, Direct2D (multihilo) y WIC.
  - `measure(text, &Font) -> Option<(f32, f32)>`: caja de una línea.
  - `rasterize(&Card) -> Option<Vec<u8>>`: BGRA premultiplicado, origen arriba a la
    izquierda, antialias en escala de grises (como el original, sin suavizado
    subpíxel sobre fondo transparente).
  - `Card` = tamaño + rellenos redondeados (rgb, alpha, radio) + textos posicionados.
  - Cifras tabulares con la característica OpenType `tnum`.
- `media.rs` (nuevo): `VideoFile::open(path)` (duración, pistas) y
  `VideoFile::reader(start, with_video)`. El lector es un `IMFSourceReader` con el gestor
  DXGI del dispositivo compartido (como `camera.rs`). Devuelve frames NV12 copiados a un
  `BufferPool` con su tiempo, y bloques de audio float 48 kHz estéreo con su tiempo. Si no
  hay decodificación por hardware, el lector entrega NV12 en memoria y se sube a la
  textura (respaldo, con aviso en el log).

### Motor

- `compositor.rs`: `text_card` y `countdown_card` con `platform::text`; se quitan
  `text_raster("texto")`, `text_raster("cuenta atrás")` y `approx_text_size`. El chat
  sigue con su aviso.
- `media.rs`: el bucle `play`/`run_pass` del original sobre `platform::media`.

### Fuentes de Windows

| Original | Windows |
| --- | --- |
| System | Segoe UI |
| Rounded | Segoe UI (Windows no trae una redondeada del sistema) |
| Serif | Cambria |
| Mono | Cascadia Mono si está; si no, Consolas |

## Pruebas

- Plataforma: medidas crecen con tamaño y longitud; «111» y «888» miden lo mismo con
  cifras tabulares; el raster tiene tinta dentro de la caja; el relleno sale con su color
  premultiplicado; texto vacío o tarjeta de más de 16384 px devuelve `None`.
- Vídeo: un MP4 sintético pequeño en el repo (patrón `testsrc2` + tono, 2 s, 320×240):
  duración, frames NV12 con tiempos crecientes, audio de ~2 s, empezar en 1 s, archivo
  inexistente da error.
- Motor: el texto y la cuenta atrás producen capas del tamaño medido; el reproductor
  publica frames y audio, repite en bucle y deja de decodificar sin mirar.
- A mano con la ventana: título, cuenta atrás y patrón visibles.

## Lo que decide quien lo construye

Estructura interna de `text.rs` y `media.rs`, nombres privados, cómo se reparte el
trabajo entre hilos dentro del lector, y el tamaño del pool de frames del vídeo.
