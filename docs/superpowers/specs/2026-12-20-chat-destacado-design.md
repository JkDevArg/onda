# Mensaje destacado del chat en el directo — diseño corto

## Para qué

Que quien mira el directo (y la grabación) vea el mensaje del chat que se destaca desde el
panel del chat, como tarjeta. Hoy en Windows la fuente «Chat individual» ya anima la entrada y la
salida y calcula su posición, pero no dibuja nada (`text_raster` en `compositor.rs`).

Es la primera de dos piezas; la segunda, el chat continuo (fuente «Chat»), va aparte.

## Objetivos

- La tarjeta del original: círculo con la foto del autor (o su color con la inicial), nombre en
  negrita y el mensaje con emotes y emojis en color, partido en líneas al ancho de la fuente.
- Super Chat de YouTube: fondo opaco del color de YouTube y todo el texto en `color`.
- Sale en todos los destinos y en la grabación (como el resto de fuentes de la escena).

## Fuera de alcance

- El chat continuo.
- Cambiar la animación, la posición o la sombra, que ya existen.
- Estilos nuevos: sólo el tamaño de letra de `ChatOverlayStyle`.

## Enfoques considerados

- **A (elegido): portar `chat_card` del original sobre los ayudantes de las alertas**
  (`CardDraft`, `rich_text`, `chat_lines`, `Block`, `chat_initial`), en un módulo propio
  `src/engine/compositor/chat_card.rs`.
- B: una tarjeta nueva con otro diseño. Sin motivo: el original ya está pensado y probado.

## Medidas (las del original, `size` = `style.size` limitado a 8–400)

- Márgenes: `0.7·size` a los lados, `0.6·size` arriba y abajo.
- Círculo: `1.2·size`; entre círculo y nombre `0.35·size`; entre cabecera y mensaje
  `0.35·size`.
- Nombre: sistema, peso 700, `0.8·size`, en `chat.color`. Inicial: sistema, 700, `0.62·size`,
  del color de fondo. Mensaje: sistema, 500, `size`.
- Fondo: `CHAT_BACKGROUND` al 92 % con texto blanco; con Super Chat, su color al 100 % y el
  texto en `chat.color`. Radio `size · CHAT_RADIUS`.
- Ancho máximo: el que ya pasa el compositor (`source.w.max(120)`).
- Sin nombre ni texto, no hay tarjeta.
- Foto ilegible (cabecera mala): la inicial, como en las alertas.

## Rendimiento

La tarjeta se dibuja una vez por mensaje y ancho (la caché de `cached` ya lo hace), y el
compositor ya descuenta ese tiempo de la animación de entrada.

## Pruebas

- La tarjeta crece con el mensaje y respeta el ancho máximo.
- Sin foto lleva la inicial; con foto, la imagen en el círculo.
- Super Chat: fondo opaco de su color.
- Los emotes son imágenes del tamaño de la línea.
- La prueba del compositor que hoy espera «sin tarjeta» pasa a esperar la sombra y la tarjeta.
- Visual: un PNG de ejemplo para revisarlo a ojo (prueba ignorada).
