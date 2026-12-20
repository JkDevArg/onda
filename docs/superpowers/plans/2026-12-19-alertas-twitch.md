# Alertas de Twitch en el directo — plan de implementación

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** dibujar la fuente «Alertas de Twitch» en la imagen común del lienzo en Windows, para todos los destinos y la grabación, con la alerta de prueba sólo en la vista previa.

**Architecture:** `platform::text::Card` gana imágenes (WIC → escala Fant → pincel D2D en rectángulo redondeado). El compositor porta `alert_card`, `rich_text`, `chat_lines` y la animación `Shown` del original; las capas de una alerta real van al final de las comunes y las de una prueba a las capas de vista previa que el motor ya pinta encima. Se elimina el concepto «sólo Twitch».

**Tech Stack:** Rust, windows-rs (DirectWrite, Direct2D, WIC), Direct3D 11.

**Spec:** `docs/superpowers/specs/2026-12-19-alertas-twitch-design.md`

## Global Constraints

- Todo el `unsafe` en `crates/platform`; la app sigue con `forbid(unsafe_code)`.
- Se conservan las cabeceras de copyright y SPDX del upstream.
- Textos de interfaz con `tr("es", "en")`.
- Commits con `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Pruebas: `cargo test -p platform text::` y `cargo test --bin onda compositor::` (o el filtro equivalente del workspace); suite completa al final.

## Review Focus

1. Alerta sin foto y con un emote cuyos bytes aún no han llegado (vacíos): círculo con inicial y hueco, sin caer.
2. Bytes de imagen corruptos o de un formato que WIC no lee: la tarjeta se dibuja sin esa imagen.
3. Nombre vacío o sólo símbolos: sin inicial o con el primer carácter, nunca un pánico.
4. Mensaje de cientos de caracteres sin espacios: se parte por caracteres y la tarjeta no pasa de 16384 px de alto (si pasa, no se dibuja).
5. La prueba nunca entra en las capas comunes, aunque haya emisión y vista previa a la vez.

---

### Task 1: imágenes en las tarjetas

**Files:** Modify `crates/platform/src/text.rs`.

**Interfaces — Produces:**
- `pub struct CardImage { pub bytes: std::sync::Arc<[u8]>, pub x: f32, pub y: f32, pub w: f32, pub h: f32, pub radius: f32 }`
- `Card` gana `pub images: Vec<CardImage>`; orden de pintado: rellenos, imágenes, textos.
- `pub fn image_size(bytes: &[u8]) -> Option<(u32, u32)>` (para encajar emotes sin deformarlos).

- [ ] Pruebas (fallan primero): `image_is_clipped_to_a_circle` (PNG rojo 8×8 generado en la prueba con el crate `image`, `CardImage` 40×40 radio 20: centro rojo opaco, esquina transparente); `unreadable_image_is_skipped` (bytes `b"nope"`: `rasterize` devuelve `Some` y sin tinta); `image_size_reads_png` (8×8 → `Some((8, 8))`, basura → `None`).
- [ ] Implementar: `IWICStream::InitializeFromMemory` → `CreateDecoderFromStream` → `GetFrame(0)` → `IWICBitmapScaler` (Fant, al tamaño redondeado del rect) → `IWICFormatConverter` a PBGRA → `CreateBitmapFromWicBitmap` → `CreateBitmapBrush` con transformación de traslación → `FillRoundedRectangle`.
- [ ] Ajustar los literales `Card { .. }` existentes (`images: Vec::new()`).
- [ ] Commit.

### Task 2: tarjeta de la alerta y su animación

**Files:** Modify `src/engine/compositor.rs` (o nuevo `src/engine/compositor/twitch_alerts.rs` si el archivo se vuelve inmanejable).

**Interfaces — Consumes:** Task 1. **Produces:** `Compositor::set_twitch_alert(Option<Arc<TwitchAlert>>)`, `take_twitch_layers() -> Option<TwitchLayers>` (ahora sólo capas de prueba, `preview_only: true`), `shows_twitch_alert() -> bool`, `animating()` incluye la alerta; `ImageDetail::TwitchAlert(Arc<TwitchAlert>, f32)`.

- [ ] Pruebas (fallan primero), portadas del original: `alerts_are_in_the_common_frame` (sin alerta 1 capa; con alerta a 1 s, 3 capas —color, sombra, tarjeta— y `take_twitch_layers()` es `None`; tras quitarla y 3 s, 1 capa y `!shows_twitch_alert()`); `test_alerts_are_preview_only_and_ignore_the_filters` (con `subscriptions = false` una real de renovación… se filtra según `style.shows`; la prueba no entra en las comunes y `take_twitch_layers()` trae 2 capas con `preview_only`); `alert_stays_above_later_sources` (fuente de alertas primera y un color después: la tarjeta es la última capa); `card_grows_with_the_message` (mismas aserciones que el original); `alert_without_avatar_draws_the_initial` y `alert_with_empty_emote_bytes_leaves_a_gap` (se dibuja sin caer).
- [ ] Implementar `rich_text`, `chat_lines`, `ChatCardLine`, `add_lines`, `chat_initial`, `CHAT_BACKGROUND`, `alert_card` (medidas del original: padding 0.7/0.6·size, avatar 1.9·size, nombre negrita 1.0·size, título seminegrita 0.62·size con «⭐»/«🎁», mensaje 0.72·size medium, emotes 1.35·tamaño de su línea) y `Shown`.
- [ ] Commit.

### Task 3: fuera el «sólo Twitch»

**Files:** `src/config.rs`, `src/engine/core/enhanced_session.rs`, `src/ui/main_view.rs`, `src/ui/dialogs.rs`, `src/ui/live_panel.rs`.

- [ ] Quitar `SourceKind::twitch_only`, `Config::has_twitch_only_sources`, `twitch_marks` y su uso; el respaldo comparte el codificador si cabe.
- [ ] La prueba `fallback_keeps_its_own_encoder_for_twitch_only_sources` pasa a `fallback_shares_the_canvas_encoder_with_alerts` (con alertas y 4000 kbps, `pipelines[0]` es `Some` y no hay codificador propio).
- [ ] La prueba de la interfaz deja de buscar `twitch-only` y comprueba que no existe.
- [ ] Editor: «Dónde» → «En el directo: todos los destinos y la grabación la reciben. La alerta de prueba sólo se ve aquí. Va siempre por encima de las demás fuentes.»; aviso si Twitch no está conectado: «Conecta Twitch en Ajustes → Emisión: las alertas llegan de su chat.»
- [ ] Commit.

### Task 4: verificación

- [ ] Suite completa verde.
- [ ] Manual con el perfil de demo: fuente de alertas, «Probar alerta» se ve en la vista previa; con emisión al servidor local, la prueba no llega (ffplay o captura de un fotograma).
- [ ] Revisión final de la rama.
