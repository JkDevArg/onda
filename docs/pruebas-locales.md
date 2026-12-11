# Pruebas locales de punta a punta

Comprueba que Onda compone, codifica, emite por RTMP y graba un MP4 válido sin tocar
ninguna plataforma real ni capturar la pantalla.

## 1. Servidor RTMP local (MediaMTX)

MediaMTX es un servidor RTMP/RTSP/HLS de un solo ejecutable (licencia MIT). No va en el
repositorio: se descarga aparte en `tools/mediamtx/`, que está en `.gitignore`.

1. Descarga `mediamtx_<versión>_windows_amd64.zip` y `checksums.sha256` del release oficial:
   <https://github.com/bluenviron/mediamtx/releases/latest>.
2. Comprueba el hash antes de descomprimir:

   ```powershell
   Get-FileHash .\mediamtx_v1.22.1_windows_amd64.zip -Algorithm SHA256
   ```

   El valor debe coincidir con la línea del zip en `checksums.sha256`.
3. Descomprime en `G:\PROYECTOS\Onda\tools\mediamtx\` y arráncalo en una terminal aparte:

   ```powershell
   G:\PROYECTOS\Onda\tools\mediamtx\mediamtx.exe G:\PROYECTOS\Onda\tools\mediamtx\mediamtx.yml
   ```

   Escucha RTMP en `127.0.0.1:1935`. El firewall de Windows puede preguntar: basta con
   permitir redes privadas (o ninguna: la prueba usa solo `127.0.0.1`).

URL de emisión para Onda y el selftest: `rtmp://127.0.0.1:1935/live/prueba`
(el selftest usa la clave `selftest`, así que la ruta publicada es `live/prueba/selftest`).

Para verla: VLC → Medio → Abrir ubicación de red → `rtmp://127.0.0.1:1935/live/prueba/selftest`.

## 2. Selftest

Escena sintética (fondo de color, barra roja y texto) con tono de 440 Hz. **No captura la
pantalla** salvo que se pida `--display`.

```powershell
cargo run --release -- --selftest --secs 20 --snapshot "$env:TEMP\onda-selftest.png" rtmp://127.0.0.1:1935/live/prueba
```

| Flag | Efecto |
| --- | --- |
| `--secs N` | duración (4 s por defecto) |
| `rtmp://…` | cada argumento que empieza por `rtmp` es un destino |
| `--snapshot ruta.png` | guarda el último frame de la vista previa |
| `--1080p30` / `--1080p60` | lienzo 1920×1080 (por defecto 1280×720 a 30 fps, 2500 kbps) |
| `--software` | fuerza el H.264 por software |
| `--mic` / `--mic-id ID` | añade el micrófono predeterminado (o ese) en vez del tono |
| `--system-audio` | añade lo que suena en el equipo (sin capturar la pantalla) |
| `--display` / `--display-full` | añade la pantalla (en un recuadro, o a lienzo completo con `--display-full`) y el audio del sistema |
| `--kbps N` | otro bitrate de vídeo |
| `--video RUTA` | añade ese archivo de vídeo en bucle; su audio sustituye al tono |
| `--countdown` | añade una cuenta atrás corta con fondo |
| `--no-record` | sólo emite, sin grabar ni verificar el MP4 |

La app (no el selftest) pinta la vista previa con una textura compartida en la GPU. Con la
variable de entorno `ONDA_PREVIEW_CPU=1` usa la copia a la CPU, para comparar las dos rutas.

Sin argumento `rtmp…` solo graba: sirve sin MediaMTX.

### Qué es un resultado correcto

- Sale con código 0. Al final imprime `ARCHIVO <ruta>.mp4` y `MP4 Mp4Probe { … }`.
- `codificados` ≈ 30 × segundos (≈ 600 en 20 s) y `retrasados=0`.
- Con destino RTMP: `kbps` cerca de 2500 y el destino en estado conectado; MediaMTX
  registra `is publishing to path 'live/prueba/selftest'`.
- La verificación del MP4 (Media Foundation lo abre y lo cuenta) exige duración ≥ 90 %
  de la pedida, frames de vídeo ≥ 90 % de fps × segundos y el tamaño del lienzo. Si algo
  falla, imprime `FALLO MP4: …` y sale con código 1.
- El MP4 se reproduce en la app Reproductor multimedia.

El texto se dibuja con DirectWrite: el snapshot muestra el fondo, la barra y «Onda selftest».
