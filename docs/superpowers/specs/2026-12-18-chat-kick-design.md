# Chat de Kick en Onda: diseño

Estado: pendiente de aprobación.

## Para qué

Onda emite a Kick, pero su chat no existe dentro de la app: quien transmite tiene
que tener la web de Kick abierta aparte para leer, contestar y moderar. Para la
próxima demo el equipo quiere que Kick esté al
mismo nivel que Twitch y YouTube: **leer** el chat en el panel y en el directo, y
**escribir y moderar** desde Onda.

## Objetivos

1. Los mensajes del chat de Kick aparecen en el panel de chat, mezclados con los de
   Twitch y YouTube, con el icono de Kick, el color y las insignias del autor.
2. La fuente «Chat» del directo puede mostrar Kick (sola o con las demás) y «Chat
   individual» puede destacar un mensaje de Kick.
3. Desde el panel se escribe en Kick (selector de destino: Todos, Twitch, YouTube, Kick).
4. Moderación de Kick: borrar un mensaje, timeout y ban/unban de su autor, con un
   menú nuevo de clic derecho sobre los mensajes de Kick y con los comandos `/ban`,
   `/unban`, `/timeout` cuando el destino elegido es Kick.
5. Conectar Kick es un botón en Ajustes → Emisión, como Twitch y YouTube.

## No objetivos

- Alertas de Kick (follows, subs, kicks/regalos): son otros eventos; otra fase.
- Emotes de Kick como imagen: en esta fase se muestran como su código `[emote:ID:nombre]`
  convertido en texto `:nombre:` (ver «Lo que queda al constructor»).
- Cambiar título o categoría del directo de Kick.
- Leer el chat de un canal ajeno: sólo el canal de la cuenta conectada.

## Antiobjetivos (fracaso aunque funcione)

- Que el *client secret* o los tokens acaben en git, en el exe distribuido o en el log.
- Exponer el PC a internet (túneles, webhooks) o hospedar algo fuera de la institución.
- Que un fallo de la lectura no oficial cuelgue, ralentice o tumbe el directo o la UI.
- Que un mensaje enviado se pierda en silencio: si no se envía, se ve el error.

## Restricciones

- **API oficial de Kick** ([docs.kick.com](https://docs.kick.com)):
  - OAuth 2.1 con PKCE (S256) en `https://id.kick.com/oauth/authorize` y
    `https://id.kick.com/oauth/token`; el token y la renovación exigen
    `client_secret`. `redirect_uri` debe coincidir **exactamente** con la registrada.
  - Permisos: `user:read`, `channel:read`, `chat:write`, `moderation:ban`,
    `moderation:chat_message:manage`.
  - Escribir: `POST https://api.kick.com/public/v1/chat`
    `{type:"user", broadcaster_user_id, content}`; máx. 500 grafemas / 2048 bytes.
  - Borrar: `DELETE https://api.kick.com/public/v1/chat/{message_id}` (204).
  - Ban/timeout: `POST https://api.kick.com/public/v1/moderation/bans`
    `{broadcaster_user_id, user_id, duration?(1–10080 min), reason?(≤100)}`;
    unban: `DELETE` mismo path con `{broadcaster_user_id, user_id}`.
  - Canal propio: `GET https://api.kick.com/public/v1/channels` (sin parámetros)
    devuelve `broadcaster_user_id` y `slug`; **no** devuelve el id de la sala de chat.
  - La lectura oficial del chat sólo existe por webhooks (descartada: necesita
    servidor público).
- **Lectura no oficial (Pusher)**, la que usa la web de Kick:
  `wss://ws-us2.pusher.com/app/32cbd69e4b950bf97679?protocol=7&client=js&version=8.4.0`,
  suscripción al canal `chatrooms.{chatroom_id}.v2`, evento
  `App\Events\ChatMessageEvent` (y `MessageDeletedEvent`, `UserBannedEvent` para
  marcar borrados). El `chatroom_id` sale de `https://kick.com/api/v2/channels/{slug}`
  (`chatroom.id`), endpoint interno detrás de Cloudflare. No documentado: puede
  cambiar sin aviso.
- **Credenciales:** sólo en Ajustes o en `.env.local`
  (gitignored); nada en git; sin servicios externos no aprobados.
- **Licencia:** GPL-3 como el resto; sin código copiado de clientes de terceros.
- **Código:** el crate de la app no usa `unsafe`; HTTP con el cliente propio sobre
  rustls (`src/twitch/http.rs`); hilos de red con reconexión por espera creciente,
  como `twitch::chat`.

## Enfoques considerados

| | Lectura | Escritura y moderación | Coste |
|---|---|---|---|
| **A (elegido)** | Pusher no oficial | API oficial con OAuth | Sin servidor. La lectura puede romperse si Kick la cambia. |
| B | Webhooks oficiales vía túnel (Cloudflare Tunnel/ngrok) al PC | API oficial | Publica un puerto del PC en internet; necesita VB de TI y Seguridad. |
| C | Webhooks oficiales vía servidor intermedio hospedado | API oficial | Lo de B más montar y mantener un servidor. |

El usuario eligió **A** el 18/12/2026.

## Diseño

### Módulo `src/kick/` (nuevo, como `src/twitch/` y `src/youtube/`)

- `mod.rs`: credenciales. El **Client ID** puede fijarse al compilar o por entorno
  (`ONDA_KICK_CLIENT_ID`, vía `build.rs` y `.env.local`) como el de YouTube. El
  **Client Secret nunca se incrusta en el exe**: se lee al ejecutar, de la variable
  de entorno `ONDA_KICK_CLIENT_SECRET` o de Ajustes (`config.kick_client.secret`);
  no se añade a `BUILD_SETTINGS`. `.env.local.example` documenta sólo el ID y explica
  por qué el secreto va en Ajustes. ID y secreto salen del mismo sitio cuando ambos
  están en Ajustes.
- `api.rs`: OAuth y API REST.
  - `Authorization::start(client_id)` escucha en `127.0.0.1:47813` (si está ocupado,
    `47814`) y arma la URL de autorización con PKCE y `state`;
    `redirect_uri = http://localhost:{puerto}/kick/callback`. **Las dos URIs se
    registran en la app de Kick.** `finish(...)` espera la vuelta (10 min, cancelable)
    y canjea el código. Reutiliza `youtube::pkce` (moverlo a un módulo común `oauth`
    si hace falta compartirlo).
  - `Client` con renovación automática del token ante 401 (y aviso `on_refresh` para
    guardar los nuevos tokens), como `youtube::api::Client`.
  - `me()` → `{broadcaster_user_id, slug}`; `send(text)`; `delete_message(id)`;
    `ban(user_id, minutes: Option<u32>, reason)`; `unban(user_id)`.
  - `chatroom_id(slug)`: GET al endpoint interno v2 con cabeceras de navegador
    normales; si responde 403/HTML (Cloudflare), error «Kick bloqueó la consulta de la
    sala: pega el id de la sala en Ajustes».
- `chat.rs`: lectura por Pusher.
  - Un hilo por conexión: TLS (rustls) + WebSocket (crate `tungstenite`, versión a
    verificar en crates.io al planificar, sin TLS propio: sobre el stream de
    `http::tls_connect`).
  - Protocolo Pusher: recibir `pusher:connection_established`, enviar
    `pusher:subscribe {channel}`, responder `pusher:ping` con `pusher:pong`, y si no
    hay tráfico en `activity_timeout` mandar ping; sin pong en 30 s, reconectar.
  - Reconexión con espera creciente 1 s → 30 s; estado `Connecting / Connected /
    Disconnected(motivo)` como `twitch::chat::ChatStatus`.
  - Eventos al hilo de UI por `async_channel`: `Message`, `Deleted{id}`,
    `Banned{user_id}`, `Status`.
  - `parse_event(json) -> Option<Event>` puro y probado con mensajes de ejemplo
    guardados en `src/kick/testdata/`.

### Configuración (`src/config.rs`)

- `kick_client: KickClient { id, secret }` (Ajustes → Emisión, junto al de YouTube).
- `kick: Option<KickAccount { user_id, slug, chatroom_id: Option<u64>,
  access_token, refresh_token }>`; se guarda con el resto (permisos restringidos).
- `kick_chatroom_override: Option<u64>`: el id pegado a mano si Cloudflare bloquea.
- `ChatPlatforms` pasa de `Both/Twitch/YouTube` a `All/Twitch/YouTube/Kick`;
  `Both` se sigue leyendo de configuraciones viejas como `All` (serde alias).

### Interfaz

- **Ajustes → Emisión:** campos Client ID y Client Secret de Kick (el secreto
  enmascarado), la URI de retorno a registrar con botón Copiar, botón «Conectar con
  Kick» / «Desconectar» (revoca el token), y el campo opcional «Id de la sala».
- **Panel de chat:** los mensajes de Kick entran por el mismo `Chat::push` que
  Twitch y YouTube, con `Platform::Kick`, `author = user_id` y su color/insignias.
  Estado de la conexión de Kick en la barra del panel, como las otras.
- **Enviar:** el selector de destino suma Kick (`SendTarget::Kick`); «Todos» incluye
  Kick si está conectado, **sólo para mensajes normales**.
- **Comandos:** con destino «Todos» o «Twitch», los comandos siguen yendo sólo a
  Twitch, como hoy (nada se banea a ciegas en otra plataforma con el mismo nombre).
  Con destino «Kick», `/ban usuario [motivo]`, `/unban usuario` y
  `/timeout usuario [segundos] [motivo]` van a Kick: el usuario se resuelve al
  `user_id` del último mensaje suyo visto en el panel (Kick pide id, no nombre); si
  no se ha visto, error «No hay mensajes de ese usuario en Kick». Los segundos del
  timeout se redondean hacia arriba a minutos (1–10080). Otros comandos con destino
  Kick: error «Ese comando sólo funciona en Twitch».
- **Menú del mensaje (nuevo):** clic derecho sobre un mensaje **de Kick** abre un
  menú con «Borrar mensaje», «Timeout 10 min» y «Banear» (este último pide
  confirmación). Usa el `user_id` y el `id` del propio mensaje, sin ambigüedad. El
  clic izquierdo sigue siendo «mostrar en el directo». Twitch y YouTube no reciben
  menú en esta fase. El borrado se marca en el acto si la API responde 204 (y otra
  vez, sin efecto, al llegar `MessageDeletedEvent`).
- **Directo:** `update_feeds` reparte líneas también a Kick; la fuente «Chat» ofrece
  Kick en su selector.

### Errores y degradación

- Lectura caída (Pusher o sala no encontrada): estado rojo en el panel con el motivo;
  escribir y moderar siguen funcionando.
- Token caducado sin renovación posible: «Vuelve a conectar Kick», como Twitch.
- Envío fallido: línea de error en el panel con el mensaje de la API.
- Nada del módulo Kick corre en los hilos del motor (captura, composición,
  codificación): un cuelgue de red no toca el directo.
- El log nunca escribe tokens, secreto ni código de autorización.

### Pruebas

- Unitarias puras: `parse_event` con los JSON de ejemplo (mensaje con emote,
  respuesta, borrado, ban), armado de la URL de autorización (PKCE, `state`,
  `redirect_uri` exacta), parseo de `/ban`/`/timeout` para Kick, alias `Both → All`.
- Integración local sin internet: un servidor WebSocket de prueba en `127.0.0.1`
  que habla el protocolo Pusher (handshake, subscribe, ping, mensaje, cierre) para
  probar el hilo de lectura y su reconexión; y un servidor HTTP local para `send`,
  `delete`, `ban` y la renovación ante 401.
- Prueba manual del equipo, con su cuenta: conectar, leer, escribir, borrar, timeout.

## Lo que decidió el usuario

- Leer **y** escribir (18/12/2026).
- Enfoque A: Pusher para leer, API oficial para escribir y moderar (18/12/2026).

## Decisiones mías (corregibles)

- Moderación incluida (borrar, timeout, ban), porque la API oficial lo permite con el
  mismo inicio de sesión y Twitch ya lo tiene.
- Menú de clic derecho sólo para mensajes de Kick; Twitch y YouTube siguen con sus
  comandos.
- Con destino «Todos», los comandos siguen siendo sólo de Twitch.
- El secreto de Kick no se incrusta al compilar.
- La captura de frames reales la hace el equipo en su propio canal, con
  `--kick-capture`.
- Puertos de retorno fijos 47813 y 47814 (libres y fuera de los rangos que Windows
  reserva en el PC de la demo); hay que registrar ambas URIs en Kick.
- El secreto se pega en Ajustes o va en `.env.local`; nunca en el código.
- Emotes como texto en esta fase.

## Lo que queda al constructor

- Versión exacta de `tungstenite` (verificar en crates.io) y si basta su feature
  `handshake` sin TLS.
- Forma exacta de los JSON de Pusher. El plan empieza con una tarea de captura:
  una opción de diagnóstico `--kick-capture ARCHIVO` que guarda los frames crudos del
  canal **del equipo** mientras el equipo escribe, borra y banea con sus propias
  cuentas de prueba. Con eso se arman los datos de prueba, con los nombres y ids
  reemplazados por ficticios; el archivo crudo se borra después. Hasta tener esa
  captura, el parseo se escribe contra los ejemplos de librerías públicas y se marca
  como provisional.
- Colores e insignias: mapear los de `sender.identity` a `Badge` existentes; las
  que no tengan equivalente se omiten.
- Qué hacer con mensajes de más de 500 grafemas al enviar (partir o rechazar con
  aviso; proponer rechazar).

## Lo que hace el equipo

- Correr `--kick-capture` una vez en su canal y mandar desde sus cuentas: un mensaje
  normal, uno con emote, una respuesta, un borrado y un timeout de prueba.

- Crear la app en el panel de desarrollador de Kick con su cuenta, registrar
  `http://localhost:47813/kick/callback` y `http://localhost:47814/kick/callback`,
  y pegar Client ID y Client Secret en Ajustes.
