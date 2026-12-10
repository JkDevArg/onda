# Port de Midulive a Windows — diseño

Fecha: 2026-12-10
Nombre de trabajo del fork: **Onda** (provisional, ver "Decisiones pendientes").

## Intención

Al equipo le entregaron
[midudev/midulive](https://github.com/midudev/midulive) para **continuarlo en Windows**.
Midulive es una alternativa nativa a OBS escrita en Rust (~44 mil líneas, GPL-3) que
hoy solo corre en macOS con Apple Silicon. Su valor es ser **liviana**: captura,
composición, vista previa y codificación comparten buffers de GPU y el video no pasa
por la CPU.

El pedido: que funcione en Windows de forma **fluida y funcional**, buscando el mejor
rendimiento posible. Éxito = en la demo se transmite en vivo desde Windows a
YouTube/Twitch (y a cualquier RTMP) sin cortes ni frames perdidos, y se muestra con
números que consume menos que OBS en la misma máquina.

## Metas

1. Compila y corre en Windows 10 22H2+ / Windows 11, x64, con `cargo run --release`.
2. Núcleo funcional: pantalla, ventana, cámara y micrófono (más audio del sistema);
   composición de escenas; vista previa; transmisión multidestino por RTMP/RTMPS;
   grabación MP4.
3. Mismo principio de rendimiento que el original: en la ruta normal el video vive en
   la GPU (D3D11) de la captura al codificador por hardware.
4. Funciones del original que ya son portables siguen funcionando: chats de Twitch y
   YouTube, lienzo vertical, fuentes de texto/imagen/video, reconexión, bitrate
   adaptativo, inglés y español.
5. Una tabla de rendimiento Onda vs OBS medida en Windows, como la del README original.

## No metas (por ahora)

- Mantener compilable la versión de macOS (el fork pasa a ser solo Windows).
- Twitch Enhanced Broadcasting, importar escenas de OBS, firma de código,
  instalador MSIX, actualizaciones automáticas, Windows ARM64.
- Sincronizar con cambios futuros de upstream.

## Anti-metas (fallaría aunque "funcione")

- Que el video pase por la CPU en la ruta normal (readback por frame), salvo como
  respaldo explícito y avisado en la UI.
- Que se caiga o congele en la demo: cualquier fallo de una fuente o destino se
  recupera solo, como en el original.
- Usar el nombre "Midulive", su ícono o presentarse como oficial (lo prohíbe la
  licencia).
- Subir credenciales OAuth o claves de transmisión al repositorio.

## Restricciones

- **Licencia GPL-3 + términos del NOTICE.md:** código abierto; nombre e ícono propios;
  identificador de app propio (AppUserModelID, no `dev.midu.midulive`); la ventana
  Acerca de debe decir *"Based on Midulive by midudev (https://github.com/midudev/midulive)"*;
  conservar los avisos de copyright en las fuentes; apps OAuth propias de Twitch y
  YouTube en `.env.local` (ignorado por git).
- **Marca:** nombre e ícono propios de Onda.
- **Datos:** la demo usa contenido ficticio o del propio equipo; nada de datos
  personales en pantalla ni en grabaciones.
- **Hardware de desarrollo:** i7-12700K, AMD RX 6600 XT (codificador AMF por hardware),
  64 GB RAM. Debe funcionar también con NVIDIA e Intel, porque el equipo y otros usuarios
  pueden tener otras máquinas.
- **Código `unsafe`:** se mantiene la regla del original: la app declara
  `#![forbid(unsafe_code)]` y todo el FFI vive en el crate de plataforma.
- **Enfoque:** demo-first: cada fase deja algo usable.

## Lo que se encontró en el código

- `crates/platform` (3.9k líneas) envuelve los frameworks de Apple: ScreenCaptureKit,
  AVFoundation, VideoToolbox, AudioToolbox, Metal, CoreImage, Vision, WebKit, IOKit.
- Además, 19 archivos de `src/` usan `objc2` directamente (texturas Metal,
  `CVPixelBuffer` y colas de dispatch viajan por el motor). El compositor
  (`src/engine/compositor.rs`, 2.8k líneas) tiene sus shaders en MSL.
- Portables casi tal cual: `flv.rs`, `rtmp.rs`, `output.rs` (multidestino, reconexión),
  `recorder.rs` (muxer MP4 propio), `config.rs`, `i18n.rs`, `twitch/`, `youtube/`,
  y la UI (GPUI tiene backend Windows: `gpui-pre-windows`).
- La vista previa usa el elemento `surface` de GPUI, que **solo existe en macOS**
  (recibe un `CVPixelBuffer`). En Windows hay que darle un equivalente.

## Enfoques considerados

1. **Port nativo en Rust con APIs de Windows (elegido).** Reemplazar la capa de Apple
   por su equivalente: Windows Graphics Capture, Media Foundation, WASAPI, Direct3D 11,
   DirectWrite, WebView2. Conserva el principio "el video no toca la CPU" y continúa el
   proyecto de verdad. Es el más largo; se mitiga por fases.
2. **Port usando ffmpeg para codificar/capturar.** Arranca más rápido, pero cada frame
   baja de GPU a CPU: más consumo y menos fluidez, contra la razón de ser del proyecto.
   Descartado; queda solo como plan de emergencia si el codificador por hardware no
   funciona.
3. **Rehacerlo en Electron/web.** Pierde todo lo que hace valiosa a Midulive. Descartado.

Se eligió en conjunto con el usuario, priorizando el máximo rendimiento y que sea
funcional.

## Diseño

### Estructura

- Fork con historia de git de upstream (`upstream` = midudev/midulive).
- `crates/platform` se reemplaza por **`crates/platform-win`** (crate `platform`,
  mismo nombre de módulo para tocar lo menos posible en `src/`), construido sobre el
  crate `windows` (windows-rs). Todo el `unsafe` vive ahí.
- Los tipos de Apple que hoy cruzan el motor se sustituyen por tipos propios del crate
  de plataforma: `GpuDevice` (ID3D11Device + contexto, compartido por todo el motor),
  `GpuFrame` (textura D3D11 NV12/BGRA + timestamp), `AudioChunk` (PCM f32 48 kHz).
- Se quitan `objc2*`, `dispatch2` y `rustix` de `Cargo.toml`; los hilos y colas que
  usaban dispatch pasan a hilos propios + `crossbeam-channel` (ya es dependencia).

### Mapa de equivalencias

| Función | macOS (original) | Windows (Onda) |
|---|---|---|
| Captura de pantalla/ventana | ScreenCaptureKit | Windows Graphics Capture (`Direct3D11CaptureFramePool`), sin borde amarillo cuando el SO lo permite |
| Cámara | AVFoundation | Media Foundation `IMFSourceReader` con salida D3D11 (NV12) |
| Micrófono | AVFoundation/CoreAudio | WASAPI captura, modo compartido, eventos |
| Audio del sistema | ScreenCaptureKit | WASAPI loopback |
| Composición | Metal + MSL | Direct3D 11 + HLSL (shaders portados 1:1, compilados en build con `D3DCompile` o precompilados) |
| Conversión a NV12 | Metal (pipelines Y/CbCr) | D3D11 (mismas dos pasadas Y y CbCr) |
| Codificador H.264 | VideoToolbox | MFT de hardware de Media Foundation (AMF/NVENC/QSV según la GPU) con `IMFDXGIDeviceManager`, entrada D3D11 sin copia; respaldo: MFT por software de Microsoft, avisado en la UI |
| AAC | AudioToolbox | MFT AAC de Media Foundation |
| Texto | CoreText | DirectWrite + Direct2D sobre textura D3D11 |
| Imágenes/video | CoreImage/AVFoundation | WIC / `IMFSourceReader` |
| Fuente web | WebKit | WebView2 (fase 3) |
| Quitar fondo | Vision (Neural Engine) | ONNX Runtime + DirectML con un modelo de segmentación de persona (fase 3) |
| Datos del sistema (GPU, carga) | IOKit | DXGI (`QueryVideoMemoryInfo`) + contadores de rendimiento |

### Vista previa

Decisión: **parchear GPUI** para que en Windows `surface` acepte una textura
D3D11 compartida, igual que el original ya parchea `gpui-pre` (se vendoriza
`gpui-pre-windows` igual que `vendor/gpui-pre`). Mantiene la composición de la UI
(manijas de edición y overlays dibujados encima de la vista previa) y no copia a CPU.
Respaldo si el parche se complica: vista previa reducida (p. ej. 960×540) leída a CPU
y pintada como imagen, avisada en el panel de GPU. Se descarta la ventana hija con su
propio swapchain porque taparía menús y manijas dibujados por GPUI.

### Fases y entregables

- **Fase 0: compila y abre.** Fork, nombre, ícono, AppUserModelID, Acerca de
  con la atribución, `.env.local` de ejemplo. `platform-win` con stubs: la UI abre,
  se pueden crear escenas y editar ajustes.
- **Fase 1: núcleo.** D3D11 compartido, captura de pantalla y ventana,
  cámara, micrófono y audio del sistema, compositor en HLSL, NV12, codificador H.264
  por hardware y AAC, vista previa, transmisión RTMP multidestino y grabación MP4.
  Al cierre: transmisión de 1080p30 a un servidor RTMP local y a YouTube/Twitch.
- **Fase 2: paridad.** Lienzo vertical, texto/imagen/video,
  chats y login de Twitch y YouTube, reconexión de fuentes y destinos, bitrate
  adaptativo, panel de GPU con datos de Windows.
- **Fase 3 (opcional):** fuente web con WebView2, quitar fondo de
  cámara.
- **Cierre:** solo correcciones; prueba de 1 hora en vivo, medición
  contra OBS, build `release` empaquetada en un zip portable, ensayo de la demo.

Si una fase se complica, se recorta de la siguiente hacia adelante; la fase 1 no se
recorta.

### Rendimiento: cómo se mide

Escenario como el del README: pantalla 1440p/4K + cámara + micrófono, H.264 1080p30
a 6000 kbps CBR por hardware, a un servidor RTMP local, promedio de 60 s. Se mide CPU,
memoria, tiempo de GPU (contadores "GPU Engine" de Windows) e hilos, contra OBS Studio
(versión estable vigente) con la misma escena. Meta: menos CPU y memoria que OBS y
cero frames perdidos en la prueba de 1 hora.

### Pruebas

- Se conservan las pruebas existentes de las partes portables (`cargo test`).
- Pruebas nuevas del crate de plataforma que no necesitan hardware (conversión de
  formatos, timestamps, muxer) y una autoprueba (`selftest.rs`) que en Windows abre
  D3D11, codifica unos frames y los envía a un RTMP local.
- Servidor RTMP local para pruebas (MediaMTX), descargado con permiso del usuario.

## Decisiones técnicas

- Nombre de trabajo "Onda" y carpeta `G:\PROYECTOS\Onda`.
- Fork solo Windows; macOS fuera.
- Media Foundation en vez de SDKs de cada fabricante (AMF/NVENC/QSV): un solo código
  que funciona en cualquier GPU.
- Vista previa parcheando GPUI (ver arriba).
- ONNX Runtime + DirectML para quitar fondo (fase 3).
- **Base de upstream fijada** en el commit `83b84b84b194dbd9a3a1e786b4e5a3417411cf80`
  (v0.2.0, 2026-12-10), el que se revisó. El fork se clona desde GitHub para conservar
  la historia; `upstream` queda como remoto, pero no se sincroniza por ahora.
- **Códecs:** la emisión es solo H.264 (fases 1–2). HEVC queda para la grabación en la
  fase 2 si el MFT HEVC de la GPU funciona; si no, la grabación también es H.264 y la
  opción HEVC se oculta. Como la configuración de Windows empieza en una carpeta nueva,
  no hay que migrar nada.
- **Alertas de Twitch:** el original las inyecta solo en el codificador de Twitch, y eso
  obliga a una segunda codificación. En el fork se quedan fuera (no meta) y se puede
  activar mostrarlas en todos los destinos.
- **Fuentes "Chat en pantalla" y cuenta regresiva:** entran en la fase 2 junto con texto,
  porque usan la misma ruta de DirectWrite.
- **Botones extra del ratón en todo el sistema** (`input.rs`): no meta.
- **Otras GPU:** la ruta por GPU se verifica en la máquina de desarrollo (AMD) y en la de
  la demo. En las marcas que no se puedan probar, la condición mínima es que no se caiga
  y use el codificador por software con aviso en la UI.

## Decisiones del usuario

- **Cómo se construye:** el usuario junto con Claude como asistente de programación,
  en una sola línea de trabajo. Las pruebas y las demos se hicieron en tiempo real, en
  conjunto con el usuario, que además toma las decisiones.
- **Máquina de la demo:** esta PC (i7-12700K + RX 6600 XT). La ruta por GPU se
  garantiza aquí. Las mediciones contra OBS también se hacen aquí.
- **Cuentas:** canales de prueba propios del equipo en YouTube y Twitch.
- **Nombre:** "Onda", provisional y sin marca institucional. El ícono es propio, simple,
  y no se parece al de Midulive.

### Consecuencias en el plan

- **Orden dentro de la fase 1** (una sola línea, así que se prioriza la "primera señal"
  de punta a punta). Primero D3D11, captura de pantalla, compositor, vista previa de
  respaldo (lectura a CPU), H.264 por hardware y RTMP: la meta es transmitir pantalla a
  un RTMP local antes que lo demás. Después vienen micrófono y AAC, cámara, grabación
  MP4, audio del sistema, captura de ventana y el parche de `surface` en GPUI.
- **Si la fase 1 se complica, se recorta en este orden:** el parche de GPUI (se queda la
  vista previa de respaldo), la captura de ventana y el audio del sistema. Lo que no se
  recorta: pantalla, cámara, micrófono, H.264 por hardware, RTMP multidestino y MP4.
- **Tareas del usuario al inicio,** porque tardan y no dependen del código:
  1. Habilitar los directos en el canal de YouTube del equipo (puede tardar unas 24 h).
  2. Registrar una app de Twitch de tipo Public.
  3. Crear un cliente OAuth de tipo Desktop en Google Cloud con YouTube Data API v3 y
     agregar las cuentas del equipo como usuarios de prueba.
  4. Poner las credenciales en `.env.local`, que nunca se sube al repositorio. Hasta
     que existan, se transmite pegando la clave de transmisión a mano, que ya funciona
     sin login.
- **Repositorio:** git local en `G:\PROYECTOS\Onda`. Antes de repartir un zip, el
  código se publica en un repositorio público del equipo, porque la GPL lo exige.
  Decidir dónde se aloja no bloquea el trabajo.
