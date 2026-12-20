# Alertas de Twitch en el directo (Windows)

Estado: aprobado.

## Qué y por qué

La fuente «Alertas de Twitch» (suscripciones, renovaciones y regalos) existe en
la interfaz, pero en Windows el compositor no la dibuja: avisa una vez en el
registro y sigue. Se quiere verla en el directo, igual que en el Midulive
original, y en **todos los destinos** (Twitch, YouTube, Kick y los RTMP
personalizados), no sólo en Twitch.

## Objetivos

- La alerta se dibuja en la imagen común del lienzo: la reciben todos los
  destinos y la grabación MP4. Se codifica una sola vez.
- Tarjeta como la del original: foto del autor (o círculo de su color con su
  inicial), nombre, qué ha hecho («Suscripción de nivel 1 · 5 meses»,
  «Regala 5 suscripciones») con su icono y, debajo, el mensaje con emotes
  partido en líneas. Usa el tamaño, la letra, los colores, la opacidad del fondo
  y la duración de la fuente.
- Misma animación que el mensaje destacado: entra (700 ms) y sale (300 ms); la
  siguiente espera a que la anterior termine de irse.
- Va siempre por encima de las demás fuentes de la escena (como en el original).
- La alerta de prueba del editor se ve sólo en la vista previa, nunca se emite.

## No objetivos

- La tarjeta del chat y el mensaje destacado (mejora 1, aparte). Esta pieza
  deja listo lo que comparten: el dibujante de tarjetas con imágenes y el
  reparto en líneas con emotes.
- Emotes animados: se usa su primer cuadro.
- Cambiar cómo llegan las alertas (la cola en la interfaz no cambia).

## Anti-objetivos

- Que una alerta cueste un tirón al directo: la tarjeta se dibuja una vez y se
  guarda en la caché del compositor; lo que tarda en dibujarse no se descuenta
  de su entrada.
- Que la alerta de prueba llegue a un destino o a la grabación.

## Enfoques considerados

1. **En la imagen común (elegido).** Todos los destinos la reciben con un
   único codificado. Lo pide «en todos».
2. **Copia aparte como en el original, para todos los codificadores.** Dibuja
   dos imágenes por fotograma para mandar lo mismo a todos: coste sin beneficio.
3. **Sólo Twitch (el original).** Descartado por el usuario.

## Cómo

- `platform::text::Card` aprende imágenes (`CardImage { bytes, x, y, w, h,
  radius }`): se decodifican con WIC desde memoria (PNG, JPEG, GIF, WebP; del
  GIF el primer cuadro), se escalan con WIC (Fant) al tamaño final y se pintan
  con un pincel de mapa de bits sobre un rectángulo redondeado (radio = mitad
  del lado → círculo). Una imagen que no se puede leer no se pinta.
- En el compositor: `alert_card` (port del original sobre DirectWrite),
  `rich_text` y `chat_lines` (texto con emotes partido en líneas; los usará
  también la mejora 1) y la cola de animación `Shown` del original.
- Las capas de una alerta real se añaden al final de la lista común. Las de una
  prueba van a las capas «sólo vista previa» que el motor ya pinta encima del
  preview y nunca codifica.
- Se elimina el concepto «sólo Twitch» (`SourceKind::twitch_only`,
  `Config::has_twitch_only_sources`, el marco morado de la vista previa): el
  respaldo de Enhanced Broadcasting vuelve a compartir el codificador del lienzo
  cuando cabe.
- Editor: el texto de «Dónde» dice que sale en el directo en todos los destinos y
  en la grabación; el aviso pasa a ser «conecta Twitch» (las alertas llegan de su
  chat) en vez de «activa Enhanced Broadcasting».

## Pruebas

- Automáticas: la alerta real está en las capas comunes y la de prueba no (va
  sólo a la vista previa); los filtros de la fuente se respetan y la prueba los
  ignora; entra y sale animada; la tarjeta crece con el mensaje y es más baja sin
  él; la foto se pinta en círculo y, sin foto, el círculo de color con la
  inicial; una imagen corrupta no rompe la tarjeta.
- Manual: la alerta de prueba se ve en la vista previa y no llega al servidor
  RTMP local. Una suscripción real sólo se puede comprobar con la cuenta de
  Twitch del equipo.
