# Onda

**Transmite en vivo a varias plataformas a la vez, nativo y liviano en Windows.**

Onda es un fork para Windows de [Midulive](https://github.com/midudev/midulive),
la alternativa nativa a OBS escrita en Rust por midudev.

> Based on Midulive by midudev (https://github.com/midudev/midulive)

Onda no es Midulive ni está respaldado por su autor. "Midulive" y su ícono son
marcas de Miguel Ángel Durán (midudev); ver [TRADEMARKS.md](TRADEMARKS.md).

## Demo

![Onda transmitiendo en vivo a un servidor RTMP local: se inicia la emisión, se cambia de escena y se vuelve](docs/media/demo.gif)

En 20 segundos:

1. **La escena se compone en la GPU:** título, subtítulo, cuenta atrás y un clip en
   bucle, en la vista previa a 1080p30.
2. **Iniciar transmisión:** Onda codifica una vez con H.264 por hardware y emite al
   destino activo. Aparecen *EN VIVO*, el bitrate real (~6 Mbps) y el uso de CPU y memoria.
3. **Cambio de escena en vivo:** de *Directo* a *Pausa* y de vuelta, con fundido de
   300 ms, sin cortar la emisión. Para detener hay que mantener pulsado el botón, así
   no se corta un directo por error.

### Pruébalo sin cuentas

No hace falta ninguna plataforma: basta con un servidor RTMP local.

1. Descarga [MediaMTX](https://github.com/bluenviron/mediamtx/releases/latest) y
   arráncalo (ver [docs/pruebas-locales.md](docs/pruebas-locales.md)).
2. En Onda, ve a **Ajustes → Emisión → Añadir RTMP personalizado**, con el servidor
   `rtmp://127.0.0.1:1935/live` y la clave `prueba`.
3. Pulsa **Iniciar transmisión** y míralo con `ffplay rtmp://127.0.0.1:1935/live/prueba`
   (o en VLC → Abrir ubicación de red).

## Qué hace

- Transmite a YouTube, Twitch, Kick, TikTok, Instagram, X o cualquier servidor RTMP.
  Se codifica una sola vez y se envía a todos los destinos.
- Captura pantalla, ventana, cámara, micrófono y el audio del sistema.
- Graba en MP4 directo desde la transmisión, sin una segunda codificación.
- Liviano por diseño: captura (Windows Graphics Capture), composición (Direct3D 11)
  y codificación por hardware (Media Foundation: AMD, NVIDIA o Intel) comparten la
  memoria de la GPU. El video no pasa por la CPU.

El port está en curso. El estado de cada función está en
[docs/superpowers/specs](docs/superpowers/specs).

## Requisitos

Windows 10 22H2 o Windows 11, x64, con una GPU con Direct3D 11.

## Compilar

```powershell
git clone https://github.com/JkDevArg/onda.git
cd onda
cargo run --release
```

Para iniciar sesión en Twitch o YouTube necesitas apps OAuth propias: copia
`.env.local.example` a `.env.local` y complétalo (ver
[docs/DEVELOPMENT.md](docs/DEVELOPMENT.md)).

## Licencia

Software libre bajo la [GNU GPL v3](LICENSE), con los [términos adicionales](NOTICE.md)
de Midulive: la atribución *"Based on Midulive by midudev"* en la ventana Acerca de,
y nombre e ícono propios. Avisos de terceros en
[THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).
