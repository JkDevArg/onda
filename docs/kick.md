# Chat de Kick: lo que tiene que hacer el equipo

Onda lee el chat de Kick por el websocket público que usa kick.com, y escribe y
modera con la API oficial de Kick. Para eso hace falta una app de Kick
Developer del equipo. Claude no crea cuentas ni apps: esto lo hace una persona
del equipo con su cuenta.

## 1. Crear la app

1. Entra en <https://kick.com/settings/developer> con la cuenta del canal del
   equipo y crea una app.
2. Registra **las dos** URIs de retorno (Onda usa la segunda si la primera
   está ocupada):
   - `http://localhost:47813/kick/callback`
   - `http://localhost:47814/kick/callback`
3. Marca los cinco permisos: `user:read`, `channel:read`, `chat:write`,
   `moderation:ban` y `moderation:chat_message:manage`.
4. En Onda, abre **Ajustes → Emisión**, busca el bloque de Kick y pega el
   **Client ID** y el **Client Secret**. Luego pulsa «Conectar Kick».

El secreto **nunca** va en `.env.local` ni en el repositorio: lo que está en
`.env.local` acaba dentro del exe. Si no quieres pegarlo en Ajustes, defínelo
al ejecutar con la variable de entorno `ONDA_KICK_CLIENT_SECRET`.

## 2. Cómo sacar el id de la sala

Onda averigua la sala del chat sola, pero kick.com a veces bloquea esa consulta
(Cloudflare). Si en el panel sale «Kick bloqueó la consulta de la sala»:

1. Abre en el navegador `https://kick.com/api/v2/channels/SU_CANAL` (el nombre
   del canal tal como sale en la URL de Kick).
2. Busca `"chatroom"` y copia el número de `"id"` que va dentro.
3. Pégalo en **Ajustes → Emisión → Id de la sala (opcional)**.

## 3. Captura para los tests

Los tests del chat usan frames escritos a mano. Para cambiarlos por frames
reales hace falta una captura corta del canal del equipo:

1. Ejecuta, con el id de la sala del paso 2:

   ```powershell
   .\Onda.exe --kick-capture kick.jsonl SALA_ID --secs 300
   ```

2. Mientras corre, desde las cuentas de prueba del equipo, en el propio canal:
   - un mensaje normal;
   - un mensaje con un emote;
   - una respuesta a otro mensaje;
   - borra un mensaje;
   - da un timeout a una cuenta de prueba.
3. Pasa `kick.jsonl` para anonimizarlo y **borra el archivo crudo** después:
   lleva nombres de usuario reales.
