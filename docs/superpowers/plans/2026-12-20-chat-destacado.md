# Mensaje destacado del chat en el directo — plan de implementación

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Que la fuente «Chat individual» dibuje en el directo la tarjeta del mensaje destacado.

**Architecture:** Una función pura `chat_card` en `src/engine/compositor/chat_card.rs` arma una `platform::text::Card` con los ayudantes de las alertas; el brazo `SourceKind::Chat` de `compose_at` la rasteriza con `rasterize_card` en lugar de `text_raster`.

**Tech Stack:** Rust, DirectWrite/Direct2D/WIC (`platform::text`).

**Spec:** `docs/superpowers/specs/2026-12-20-chat-destacado-design.md`

## Global Constraints

- Medidas del spec, exactas: márgenes 0.7/0.6·size; círculo 1.2·size; separaciones 0.35·size; nombre 700 a 0.8·size; inicial 700 a 0.62·size; mensaje 500 a size; fondo `CHAT_BACKGROUND` al 0.92 o Super Chat al 1.0; radio `size · CHAT_RADIUS`; `size` limitado a 8–400.
- Todo con la familia `platform::text::Family::System`.
- Textos de prueba sin datos reales de personas.
- Commits terminan con `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Review Focus

1. Nombre vacío con texto: la tarjeta sale sin cabecera (sólo el mensaje). Lo cubre `chat_card_without_name_shows_only_the_message`.
2. Mensaje sólo de emotes o sólo espacios: no debe caer; con nombre sale la cabecera. Lo cubre `chat_card_of_only_spaces_keeps_the_header`.
3. Foto con cabecera ilegible: la inicial. Lo cubre `chat_card_without_avatar_draws_the_initial`.
4. Fuente estrecha (menos de 4·size de interior): el ancho interior mínimo es `4·size`, como en el original.
5. Mensaje muy largo: crece hacia abajo; el compositor ya reduce la tarjeta si no cabe en el rectángulo.

---

### Task 1: Tarjeta del mensaje destacado

**Files:**
- Create: `src/engine/compositor/chat_card.rs`
- Modify: `src/engine/compositor.rs` (`mod chat_card;`, el brazo `SourceKind::Chat`, borrar `text_raster`, la prueba `chat_animation_follows_the_clock_without_a_card`)

**Interfaces:**
- Produces: `pub(super) fn chat_card(chat: &ChatHighlight, style: &ChatOverlayStyle, max_width: f32) -> Option<platform::text::Card>`.

- [ ] **Step 1: Write the failing tests** en `chat_card.rs` (`#[cfg(test)] mod tests`), con `ChatHighlight { name: "ana".into(), color: 0xFF4500, text: "Hola".into(), ..Default::default() }` como base:
  - `chat_card_grows_with_the_message`: con ancho 600, la corta mide < 600 de ancho; una de ~80 caracteres mide ≤ 600 y más de 1,5 veces la altura de la corta.
  - `chat_card_without_avatar_draws_the_initial`: sin `avatar`, los textos son `["A", "ana", "Hola"]` (inicial, nombre, mensaje) y no hay imágenes; con `avatar` = un PNG válido de 4×4 (crear con el crate `image`), hay 1 imagen del tamaño del círculo (`1.2·size` redondeado) y los textos son `["ana", "Hola"]`.
  - `super_chat_uses_its_own_background`: con `background: Some(0x1E88E5)`, el primer `fill` tiene `rgb == 0x1E88E5` y `alpha == 1.0`; sin él, `CHAT_BACKGROUND` y `0.92`.
  - `emotes_are_images_on_the_line`: `text: "hola KEKW"`, `emotes: vec![(5..9, png)]` → una imagen (además de ninguna foto) de lado `emote_size(size)`.
  - `chat_card_without_name_shows_only_the_message`: `name: ""` → hay tarjeta, sin círculo (sólo el `fill` de fondo) y los textos son `["Hola"]`.
  - `chat_card_of_only_spaces_keeps_the_header`: `text: "   "` → hay tarjeta con textos `["A", "ana"]`; con `name: ""` y `text: "   "` → `None`.
  - `chat_card_png` (`#[ignore]`): con `ONDA_CHAT_PNG=<ruta>`, guarda la tarjeta rasterizada (`platform::text::rasterize`) como PNG para verla.
  - En `compositor.rs`, la prueba `chat_animation_follows_the_clock_without_a_card` pasa a llamarse `chat_animation_follows_the_clock` y espera `compose(&scene, |_| None).len() == 2` (sombra y tarjeta) en lugar de vacío.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --bin onda chat_card`
Expected: FAIL de compilación (`chat_card` no existe).

- [ ] **Step 3: Implement** `chat_card` con las medidas de Global Constraints, siguiendo `alert_card` (`twitch_alerts.rs`): `rich_text(&chat.text, &chat.emotes)`, `chat_lines`, `CardDraft`, foto con `platform::text::image_size(bytes).is_some()` o inicial con `chat_initial`. Cabecera = círculo + nombre centrados en `max(círculo, alto del nombre)`; sin nombre, sin cabecera ni separación. En `compositor.rs`, el brazo `Chat` usa `rasterize_card(&chat_card::chat_card(&chat, style, wrap)?)` y se borra `text_raster` y su comentario.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test --bin onda chat_` → Expected: PASS (las 7 de `chat_card` salvo la ignorada, y `chat_animation_follows_the_clock`).
Run: `ONDA_CHAT_PNG=<scratchpad>/chat-destacado.png cargo test --bin onda chat_card_png -- --ignored` y mirar el PNG.

- [ ] **Step 5: Full suite**

Run: `cargo test --workspace 2>&1 | tail -n 30` → Expected: 0 fallos.

- [ ] **Step 6: Commit**

```bash
git add src/engine/compositor/chat_card.rs src/engine/compositor.rs
git commit -m "feat(chat): el mensaje destacado del chat se dibuja en el directo"
```
