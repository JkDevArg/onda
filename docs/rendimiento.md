# Rendimiento en Windows: primera medición

Fecha: 2026-12-10. Equipo: Intel Core i7-12700K (20 hilos lógicos), AMD Radeon RX 6600 XT,
Windows 11 Pro, pantalla principal de 1920×1080.

## Escenario

Las mismas condiciones en los dos programas:

- **Lienzo:** 1920×1080 a 30 fps, con la pantalla principal a lienzo completo.
- **Vídeo:** H.264 por hardware de la GPU (AMD) en CBR a 6000 kbps.
- **Audio:** AAC a 160 kbps con el micrófono predeterminado y lo que suena en el equipo.
- **Destino:** una sola emisión RTMP al MediaMTX local (`rtmp://127.0.0.1:1935/live/prueba`), sin grabar.
- **Muestreo:** cada segundo durante 60 s, después de 8–12 s de arranque, con
  `medir.ps1` (ver abajo).

| Programa | Cómo se lanzó |
| --- | --- |
| Onda (`windows-port` @ `8b13a34` + flags de medición del selftest) | `onda --selftest --1080p30 --kbps 6000 --display --display-full --mic --no-record --secs 75 rtmp://127.0.0.1:1935/live/prueba` |
| OBS Studio 32.2.2 | perfil y colección de escenas propios de la medición: captura de pantalla (WGC), audio de escritorio y micrófono predeterminados, salida Simple con `AMD HW H.264`, preajuste `balanced`, emitiendo con `--startstreaming --minimize-to-tray` |

Onda corre sin interfaz (el motor completo con su vista previa por lectura a CPU de 1280×720,
la de la Task 7); OBS corre minimizado en la bandeja. Ninguno de los dos dibuja su ventana.

## Resultados (60 s)

| Métrica | Onda | OBS 32.2.2 |
| --- | ---: | ---: |
| CPU, % de un núcleo (media / máx.) | 6,6 / 12,4 | 6,6 / 12,3 |
| CPU, % del equipo (media) | 0,33 | 0,33 |
| Memoria privada (MB, media / máx.) | 102 / 109 | 378 / 378 |
| Hilos | 44 | 146 |
| GPU «3D» del proceso (%, media) | 0,1 | 1,9 |
| GPU «video codec» (%, media) | 7,4 | 28,2 |
| Frames retrasados / perdidos | 0 / 0 (2271 codificados en 75 s) | no medido (ver notas) |
| Bitrate medido (kbps) | ~6150 | — |

## Notas

- **CPU:** es igual en los dos, dentro del ruido; los dos componen y codifican en la GPU.
- **Memoria:** Onda usa unas 3,7 veces menos memoria privada.
- **Hilos:** Onda usa la tercera parte de hilos que OBS.
- **Codificador:** OBS ocupa casi 4 veces más el motor de codificación de vídeo de la GPU.
  Su preajuste AMF `balanced` usa 2 B-frames, y Onda codifica sin B-frames (baja latencia).
  Con el mismo bitrate eso no es una diferencia de eficiencia del programa, sino de los
  ajustes del codificador. Queda margen para subir la calidad del de Onda si hiciera falta.
- **GPU «3D»:** la copia de la captura de pantalla la hace DWM, no el proceso, así que no
  aparece en estas cifras de ninguno de los dos.
- **Frames perdidos de OBS:** no se registraron. OBS escribe sus contadores de frames
  perdidos al parar la emisión, y como estaba en la bandeja no respondió al cierre
  ordenado. Se detuvo a la fuerza tras el muestreo. MediaMTX confirmó que recibía su
  emisión (H.264 + AAC).
- **Configuración de OBS:** el perfil y la colección de la medición se crearon aparte y
  se borraron al terminar. La configuración del usuario (`user.ini`, `global.ini`,
  `basic/`) quedó idéntica a la de antes, comprobado con `diff`.

## Prueba larga (1 h)

El mismo escenario de Onda durante 3660 s (`--secs 3660`), emitiendo sin parar al MediaMTX
local. La memoria, la CPU y los hilos se muestrearon cada 30 s, y el selftest escribió sus
contadores cada segundo.

| Métrica | Resultado | Criterio |
| --- | ---: | --- |
| Frames codificados | 110 390 a 30,0 fps | — |
| Frames retrasados | 6 (0,005 %), todos en el segundo 1200 | 0 — **no se cumple** |
| Memoria del proceso, media de los minutos 4–6 → 59–61 | 102 → 107 MB (+5 MB) | crecimiento ≤ 50 MB — se cumple |
| Memoria, mín. / máx. en la hora | 101 / 114 MB | — |
| CPU, % de un núcleo (media / máx.) | 6,4 / 21,7 | — |
| Hilos | 40–44 | — |
| Destino | `Live` toda la hora, sin reconexiones; MediaMTX vio una sola publicación de 19:52:02 a 20:53:34 | — |

**Los 6 frames retrasados.** Ocurrieron en un único tropiezo de unos 200 ms en el segundo
1200: ese segundo salieron 24,3 fps y el hilo del compositor se despertó tarde y saltó 6
ticks. La CPU de Onda bajó en ese segundo (3,1 %), así que el hilo estuvo esperando, no
trabajando. Se buscaron eventos en los registros System y Application de Windows en
±30 s y no había ninguno. No se repitió en los 41 minutos siguientes y la emisión no se
cortó. La causa no está identificada. Las hipótesis son una espera del driver de la GPU,
de la captura de pantalla o del planificador de Windows. Para cerrarlo hace falta
registrar qué esperaba el compositor cuando un tick llega más de 100 ms tarde.

**Aviso de tirón.** Desde ahora el compositor mide siempre cuánto dura cada etapa y, cuando
una imagen llega más de 100 ms tarde, escribe una sola línea de aviso en el registro:

```text
tirón: la imagen llegó 182 ms tarde (6 saltadas); se fue en esperar a la GPU 176 ms; el hilo esperaba (CPU 2 ms de 213 ms); armar 4, GPU 176, vista previa 1, codificar 1, preparar escena 0, dormir de más 0, otros 1 ms
```

- **Ventana:** desde la imagen anterior hasta este despertar, con el trabajo de la imagen
  anterior y el descanso que vino después.
- **Etapas:** *armar* compone y envía a la GPU; *GPU* espera a que termine; *vista previa*
  la publica; *codificar* entrega la imagen a los codificadores; *preparar escena* toma la escena
  y los ajustes (con sus cerrojos), abre las capturas al terminar una transición y limpia las
  cachés; *dormir de más* es lo que el descanso pasó de lo pedido;
  *otros* es el tiempo fuera de las etapas medidas.
- **«Esperaba» o «trabajaba»:** compara la CPU del hilo con la ventana. «Esperaba» con la
  GPU arriba apunta al driver; con *dormir de más* arriba, al planificador de Windows.
- **Límite:** como mucho un aviso cada 10 s; el siguiente dice cuántos se callaron.

`ONDA_FRAME_TIMINGS=1` sigue escribiendo una línea por imagen, ahora con la espera a la GPU
aparte: `escena= armar= gpu= preview= envío_vt= otros= total= margen=`.

## Vista previa compartida (Task 13)

La ventana pinta el preview desde una textura compartida en la GPU: un ring de 3 texturas
BGRA con keyed mutex, que la ventana abre con `OpenSharedResource`. Antes se copiaba a la
CPU y se subía otra vez a la GPU como imagen de GPUI. Lo que cuesta entregar cada frame del
preview a 1280×720 en el hilo del compositor (`publishing_costs_less_than_reading_back`,
`cargo test --release -p onda-platform -- --ignored --nocapture`, 300 frames):

| Ruta | µs por frame |
| --- | ---: |
| Copia a la CPU (respaldo) | 3123 |
| Textura compartida | 50 |

Además, la UI ya no crea una imagen de GPUI con cada frame ni la sube al atlas de la ventana.
El ahorro solo se nota cuando el preview cambia: con una escena estática el compositor no
lo vuelve a pintar.

### Con la ventana abierta

Onda en release con la ventana a 1336×868, el preview en modo ahorro (30 fps, tope de
1280×720) y una escena que cambia en cada frame: un patrón de prueba sintético
(`ffmpeg -f lavfi -i testsrc2=size=1920x1080:rate=30`) reproducido en bucle con `ffplay` y
capturado como ventana a todo el lienzo de 1920×1080. Sin emitir ni grabar, sin micrófono.
60 s por ruta, a partir de los 10 s de arrancar, con un perfil aparte (`ONDA_CONFIG_DIR`):

| Ruta | CPU (% de un núcleo, media / máx.) | Memoria privada (MB, media) | GPU 3D (%) |
| --- | ---: | ---: | ---: |
| Textura compartida | 5,1 / 13,9 | 116 | 2,3 |
| Copia a la CPU (`ONDA_PREVIEW_CPU=1`) | 6,7 / 17,0 | 133 | 2,7 |

La textura compartida ahorra un 23 % de CPU del proceso y unos 18 MB, y las dos rutas
pintan el preview igual. Con 20 núcleos lógicos, las dos se quedan por debajo del 1 % del
total.

## Cómo repetirlo

1. Arrancar MediaMTX: `cd tools/mediamtx; ./mediamtx.exe onda.yml` (ver `docs/pruebas-locales.md`).
2. Lanzar el programa y, a los 8–12 s, muestrear su proceso durante 60 s:
   - **CPU:** `TotalProcessorTime` del proceso entre muestras.
   - **Memoria e hilos:** `PrivateMemorySize64` y `Threads.Count`.
   - **GPU:** `Get-Counter '\GPU Engine(pid_<PID>_*)\Utilization Percentage'`, sumando las
     instancias por tipo de motor. En la RX 6600 XT el codificador aparece como
     `engtype_video codec 0`, no como `videoencode`.
