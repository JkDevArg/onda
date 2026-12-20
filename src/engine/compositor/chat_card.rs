// SPDX-License-Identifier: GPL-3.0-only
//! Tarjeta del mensaje del chat que se destaca en el directo (fuente «Chat
//! individual»): la foto del autor (o un círculo de su color con su inicial), su
//! nombre y el mensaje con sus emotes, partido en líneas. Las medidas son las
//! del original.

use super::*;
use crate::config::{ChatHighlight, ChatOverlayStyle};
use platform::text::{CardImage, Family, Fill, Font};

fn system(size: f32, weight: u16) -> Font {
    Font { family: Family::System, size, weight, tabular: false }
}

/// La tarjeta de `chat`, de como mucho `max_width` píxeles de ancho. Sin nombre
/// ni texto, `None`.
pub(super) fn chat_card(chat: &ChatHighlight, style: &ChatOverlayStyle, max_width: f32) -> Option<platform::text::Card> {
    let size = style.size.clamp(8.0, 400.0);
    let (pad_x, pad_y) = ((size * 0.7).round(), (size * 0.6).round());
    let avatar = (size * 1.2).round();
    // Entre el círculo y el nombre, y entre la cabecera y el mensaje.
    let (beside, below) = ((size * 0.35).round(), (size * 0.35).round());
    // Un Super Chat lleva su color, sin transparencia, y todo el texto en `color`.
    let (background, alpha, text_rgb) = match chat.background {
        Some(rgb) => (rgb, 1.0, chat.color),
        None => (CHAT_BACKGROUND, 0.92, 0xFFFFFF),
    };
    let name = Some(chat.name.trim()).filter(|name| !name.is_empty());
    let name_block = name.and_then(|name| Block::new(name, system(size * 0.8, 700), chat.color));
    let (text, emotes) = rich_text(&chat.text, &chat.emotes);
    let inner = (max_width - pad_x * 2.0).max(size * 4.0);
    let lines = chat_lines(&text, size, inner, |word| Block::new(word, system(size, 500), text_rgb));
    if name_block.is_none() && lines.is_empty() {
        return None;
    }
    let (header_w, header_h) = name_block.as_ref().map_or((0.0, 0.0), |name| (avatar + beside + name.w, avatar.max(name.h)));
    let lines_w = lines.iter().map(|line| line.width).fold(0.0, f32::max);
    let lines_h: f32 = lines.iter().map(|line| line.height).sum();
    let spacing = if name_block.is_some() && !lines.is_empty() { below } else { 0.0 };
    let (w, h) = ((header_w.max(lines_w) + pad_x * 2.0).ceil(), (header_h + spacing + lines_h + pad_y * 2.0).ceil());
    let mut card = CardDraft::new((w, h));
    card.fills.push(Fill { x: 0.0, y: 0.0, w, h, rgb: background, alpha, radius: (size as f64 * CHAT_RADIUS) as f32 });
    if let Some(name_block) = name_block {
        let circle_top = pad_y + ((header_h - avatar) / 2.0).round();
        card.fills.push(Fill { x: pad_x, y: circle_top, w: avatar, h: avatar, rgb: chat.color, alpha: 1.0, radius: avatar / 2.0 });
        match chat.avatar.clone().filter(|bytes| platform::text::image_size(bytes).is_some()) {
            Some(bytes) => {
                card.images.push(CardImage { bytes, x: pad_x, y: circle_top, w: avatar, h: avatar, radius: avatar / 2.0 });
            }
            None => {
                let initial = name.and_then(chat_initial).and_then(|letter| Block::new(&letter, system(size * 0.62, 700), background));
                if let Some(letter) = initial {
                    let (x, y) = (pad_x + ((avatar - letter.w) / 2.0).round(), circle_top + ((avatar - letter.h) / 2.0).round());
                    card.texts.push(letter.at(x, y));
                }
            }
        }
        let top = pad_y + ((header_h - name_block.h) / 2.0).round();
        card.texts.push(name_block.at(pad_x + avatar + beside, top));
    }
    card.add_lines(lines, emotes, pad_x, pad_y + header_h + spacing);
    card.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ChatHighlight, ChatOverlayStyle};
    use std::sync::Arc;

    fn png(w: u32, h: u32) -> Arc<[u8]> {
        let image = image::RgbaImage::from_pixel(w, h, image::Rgba([200, 30, 30, 255]));
        let mut out = std::io::Cursor::new(Vec::new());
        image.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner().into()
    }

    fn base() -> ChatHighlight {
        ChatHighlight { name: "ana".into(), color: 0xFF4500, text: "Hola".into(), ..Default::default() }
    }

    fn card(chat: &ChatHighlight) -> platform::text::Card {
        chat_card(chat, &ChatOverlayStyle::default(), 600.0).expect("tarjeta")
    }

    fn texts(card: &platform::text::Card) -> Vec<&str> {
        card.texts.iter().map(|t| t.text.as_str()).collect()
    }

    #[test]
    fn chat_card_grows_with_the_message() {
        let short = card(&base());
        let long = card(&ChatHighlight {
            text: "Este es un mensaje bastante largo que tiene que ocupar varias líneas en la tarjeta".into(),
            ..base()
        });
        assert!(short.width < 600 && long.width <= 600, "{} {}", short.width, long.width);
        assert!(long.height as f32 > short.height as f32 * 1.5, "{} → {}", short.height, long.height);
    }

    #[test]
    fn chat_card_without_avatar_draws_the_initial() {
        let plain = card(&base());
        assert_eq!(texts(&plain), ["A", "ana", "Hola"]);
        assert!(plain.images.is_empty());
        let photo = card(&ChatHighlight { avatar: Some(png(4, 4)), ..base() });
        let side = (ChatOverlayStyle::default().size * 1.2).round();
        assert_eq!(photo.images.len(), 1);
        assert_eq!((photo.images[0].w, photo.images[0].h), (side, side));
        assert_eq!(texts(&photo), ["ana", "Hola"]);
        let unreadable = card(&ChatHighlight { avatar: Some(Arc::from(&b"no es una imagen"[..])), ..base() });
        assert_eq!(texts(&unreadable), ["A", "ana", "Hola"], "foto ilegible: la inicial");
        assert!(unreadable.images.is_empty());
    }

    #[test]
    fn super_chat_uses_its_own_background() {
        let paid = card(&ChatHighlight { background: Some(0x1E88E5), ..base() });
        assert_eq!((paid.fills[0].rgb, paid.fills[0].alpha), (0x1E88E5, 1.0));
        let plain = card(&base());
        assert_eq!((plain.fills[0].rgb, plain.fills[0].alpha), (CHAT_BACKGROUND, 0.92));
    }

    #[test]
    fn emotes_are_images_on_the_line() {
        let chat = ChatHighlight { text: "hola KEKW".into(), emotes: vec![(5..9, png(28, 28))], ..base() };
        let drawn = card(&chat);
        let side = emote_size(ChatOverlayStyle::default().size);
        assert_eq!(drawn.images.len(), 1, "sólo el emote: no hay foto");
        assert_eq!((drawn.images[0].w, drawn.images[0].h), (side, side));
    }

    #[test]
    fn chat_card_without_name_shows_only_the_message() {
        let drawn = card(&ChatHighlight { name: String::new(), ..base() });
        assert_eq!(drawn.fills.len(), 1, "sólo el fondo, sin círculo");
        assert_eq!(texts(&drawn), ["Hola"]);
    }

    #[test]
    fn chat_card_of_only_spaces_keeps_the_header() {
        let drawn = card(&ChatHighlight { text: "   ".into(), ..base() });
        assert_eq!(texts(&drawn), ["A", "ana"]);
        let empty = ChatHighlight { name: String::new(), text: "   ".into(), ..base() };
        assert!(chat_card(&empty, &ChatOverlayStyle::default(), 600.0).is_none());
    }

    /// `ONDA_CHAT_PNG=ruta.png cargo test --bin onda chat_card_png -- --ignored`: guarda la tarjeta.
    #[test]
    #[ignore]
    fn chat_card_png() {
        let path = std::env::var("ONDA_CHAT_PNG").expect("ONDA_CHAT_PNG");
        let chat = ChatHighlight {
            text: "¡Qué buen directo! 🔥 KEKW se ve todo muy fluido en Windows".into(),
            emotes: vec![(26..30, png(28, 28))],
            ..base()
        };
        let drawn = card(&chat);
        let pixels = platform::text::rasterize(&drawn).expect("píxeles");
        let mut rgba = pixels.to_vec();
        for px in rgba.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        image::RgbaImage::from_raw(drawn.width, drawn.height, rgba).unwrap().save(path).unwrap();
    }
}
