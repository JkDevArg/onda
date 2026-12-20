//! Fuente «Alertas de Twitch»: suscripciones, renovaciones y regalos.
//!
//! Se dibujan en la imagen común del lienzo, encima de las demás fuentes: las
//! reciben todos los destinos y la grabación. La alerta de prueba del editor no:
//! sus capas se apartan (ver `take_twitch_layers`) y el motor sólo las pinta
//! encima del preview.

use super::*;
use crate::config::{CountdownFont, TwitchAlertEvent, TwitchAlertStyle};
use platform::text::{CardImage, Fill, Font};
use std::time::Instant;

/// La alerta que se ve y su animación (la misma que la del mensaje destacado).
#[derive(Default)]
pub(super) struct Shown {
    current: Option<Arc<TwitchAlert>>,
    /// Cuándo empieza a entrar (al acabar de irse la anterior).
    since: Option<Instant>,
    /// La que se está yendo, desde cuándo y dónde estaba.
    leaving: Option<(Arc<TwitchAlert>, Instant, ChatPose)>,
    /// Queda por componer el estado final reposado (ya dentro o ya fuera).
    pub(super) settling: bool,
}

impl Shown {
    fn entrance(&self, clock: Instant) -> ChatPose {
        self.since.map_or(ChatPose::RESTED, |since| ChatPose::entering(clock.saturating_duration_since(since)))
    }

    /// La que toca pintar y dónde: la que se va o, en cuanto deja el sitio, la actual.
    fn shown(&self, clock: Instant) -> Option<(Arc<TwitchAlert>, ChatPose)> {
        if let Some((alert, since, from)) = &self.leaving
            && let Some(pose) = from.leaving(clock.saturating_duration_since(*since))
        {
            return Some((alert.clone(), pose));
        }
        self.current.as_ref().map(|alert| (alert.clone(), self.entrance(clock)))
    }

    pub(super) fn animating(&self, clock: Instant) -> bool {
        match &self.current {
            Some(_) => self.since.is_some_and(|since| clock < since + CHAT_ENTRANCE),
            None => self.leaving.as_ref().is_some_and(|(_, since, _)| clock < *since + CHAT_EXIT),
        }
    }

    fn set(&mut self, alert: Option<Arc<TwitchAlert>>, clock: Instant) {
        if self.current == alert {
            return;
        }
        // La misma alerta con su foto ya descargada no vuelve a entrar.
        let same = matches!((&self.current, &alert), (Some(old), Some(new)) if old.key == new.key);
        if !same {
            let pose = self.entrance(clock);
            if let Some(old) = self.current.take().filter(|_| pose.opacity > 0.0) {
                self.leaving = Some((old, clock, pose));
            }
            let free = self.leaving.as_ref().map_or(clock, |(_, since, _)| clock.max(*since + CHAT_EXIT));
            self.since = alert.is_some().then_some(free);
            self.settling = true;
        }
        self.current = alert;
    }
}

impl Compositor {
    /// Muestra (o quita) una alerta en las fuentes «Alertas de Twitch».
    pub fn set_twitch_alert(&mut self, alert: Option<Arc<TwitchAlert>>) {
        self.alert.set(alert, self.clock);
    }

    /// Las capas de la alerta de prueba del último `compose` (y las olvida):
    /// sólo van al preview, nunca a un destino ni a la grabación.
    pub fn take_twitch_layers(&mut self) -> Option<TwitchLayers> {
        let layers = std::mem::take(&mut self.twitch_layers);
        (!layers.is_empty()).then_some(TwitchLayers { layers, preview_only: true })
    }

    /// Hay una alerta que pintar (o que se está yendo).
    #[cfg(test)]
    pub fn shows_twitch_alert(&self) -> bool {
        self.alert.shown(self.clock).is_some()
    }

    /// La que se ve es la de prueba: el preview necesita sus capas encima.
    pub fn shows_test_alert(&self) -> bool {
        self.alert.shown(self.clock).is_some_and(|(alert, _)| alert.test)
    }

    /// Prepara las capas de la alerta en `on_top` (las de una prueba, aparte).
    pub(super) fn compose_twitch_alerts(&mut self, source: &Source, style: &TwitchAlertStyle, on_top: &mut Vec<Layer>) {
        let shown = self.alert.shown(self.clock).filter(|(alert, _)| alert.test || style.shows(alert.event));
        let Some((alert, pose)) = shown else {
            // Ya se ha ido (o no había): sobra su tarjeta.
            self.cache.borrow_mut().remove(&source.id);
            return;
        };
        let wrap = source.w.max(160.0);
        let drawing = Instant::now();
        let mut drawn = false;
        let image = self.cached(source, ImageDetail::TwitchAlert(alert.clone(), wrap), |_| {
            drawn = true;
            rasterize_card(&alert_card(&alert, style, wrap)?)
        });
        // Lo que tarda en dibujarse no se descuenta de su entrada: no la empieza a saltos.
        if drawn && let Some(since) = &mut self.alert.since {
            *since += drawing.elapsed();
        }
        let Some(frame) = image else { return };
        let (iw, ih) = (frame.buffer.width() as f32, frame.buffer.height() as f32);
        if iw < 1.0 || ih < 1.0 {
            return;
        }
        self.note_size(source.id, (iw, ih));
        // Centrada en su rectángulo; si no cabe, se reduce.
        let fit = (source.w / iw).min(source.h / ih).min(1.0);
        let (w, h) = (iw * fit, ih * fit);
        let x = source.x + (source.w - w) / 2.0;
        let y = source.y + (source.h - h) / 2.0 + pose.drop * (h * 0.4).clamp(16.0, 64.0);
        let opacity = source.opacity * pose.opacity;
        let size = style.size.clamp(8.0, 400.0) * fit;
        let radius = (size as f64 * CHAT_RADIUS) as f32;
        let blur = (size * 0.6).clamp(6.0, 48.0);
        let out = if alert.test { &mut self.twitch_layers } else { on_top };
        out.push(Layer {
            content: LayerContent::Color(0),
            x: x - blur * 1.5,
            y: y - blur * 1.5 + blur * 0.45,
            w: w + blur * 3.0,
            h: h + blur * 3.0,
            opacity: opacity * style.bg_opacity.clamp(0.0, 1.0),
            region: FULL_REGION,
            fx: LayerFx {
                shape: Some(Shape { w, h, radius, border: 0.0, border_rgb: 0 }),
                shadow: Some((blur, 0.45)),
                ..LayerFx::default()
            },
        });
        out.push(Layer {
            content: LayerContent::Frame(LayerFrame::Raster(frame)),
            x,
            y,
            w,
            h,
            opacity,
            region: FULL_REGION,
            fx: LayerFx::default(),
        });
    }
}

fn alert_font(font: CountdownFont, size: f32, weight: u16) -> Font {
    let family = match font {
        CountdownFont::System => platform::text::Family::System,
        CountdownFont::Rounded => platform::text::Family::Rounded,
        CountdownFont::Serif => platform::text::Family::Serif,
        CountdownFont::Mono => platform::text::Family::Mono,
    };
    Font { family, size, weight, tabular: false }
}

/// Tarjeta de la alerta: la foto del autor (o un círculo de su color con su
/// inicial), su nombre y qué ha hecho, y debajo su mensaje partido en líneas de
/// como mucho `max_width` píxeles.
fn alert_card(alert: &TwitchAlert, style: &TwitchAlertStyle, max_width: f32) -> Option<platform::text::Card> {
    let size = style.size.clamp(8.0, 400.0);
    let (pad_x, pad_y) = ((size * 0.7).round(), (size * 0.6).round());
    let avatar = (size * 1.9).round();
    let (beside, below) = ((size * 0.45).round(), (size * 0.4).round());
    let text_size = size * 0.72;
    let text_font = alert_font(style.font, text_size, 500);
    // Twitch a veces no manda el nombre: la alerta sale igual.
    let name = Some(alert.name.trim()).filter(|name| !name.is_empty()).unwrap_or(crate::i18n::tr("Anónimo", "Anonymous"));
    let name_block = Block::new(name, alert_font(style.font, size, 700), style.rgb)?;
    let icon = match alert.event {
        TwitchAlertEvent::Subscription | TwitchAlertEvent::Resubscription => "⭐",
        TwitchAlertEvent::Gift => "🎁",
    };
    let title = Some(alert.title.trim())
        .filter(|title| !title.is_empty())
        .and_then(|title| Block::new(&format!("{icon} {title}"), alert_font(style.font, size * 0.62, 600), style.rgb));
    let (title_w, title_h) = title.as_ref().map_or((0.0, 0.0), |t| (t.w, t.h));
    let header_h = avatar.max(name_block.h + title_h);
    let header_w = avatar + beside + name_block.w.max(title_w);
    let (text, emotes) = if style.message { rich_text(&alert.text, &alert.emotes) } else { Default::default() };
    let inner = (max_width - pad_x * 2.0).max(size * 4.0);
    let lines = chat_lines(&text, text_size, inner, |word| Block::new(word, text_font, style.rgb));
    let lines_w = lines.iter().map(|line| line.width).fold(0.0, f32::max);
    let lines_h: f32 = lines.iter().map(|line| line.height).sum();
    let spacing = if lines.is_empty() { 0.0 } else { below };
    let (w, h) = ((header_w.max(lines_w) + pad_x * 2.0).ceil(), (header_h + spacing + lines_h + pad_y * 2.0).ceil());
    let alpha = style.bg_opacity.clamp(0.0, 1.0);
    let mut card = CardDraft::new((w, h));
    card.fills.push(Fill { x: 0.0, y: 0.0, w, h, rgb: style.bg_rgb, alpha, radius: (size as f64 * CHAT_RADIUS) as f32 });
    let circle_top = pad_y + ((header_h - avatar) / 2.0).round();
    let circle = Fill { x: pad_x, y: circle_top, w: avatar, h: avatar, rgb: alert.color, alpha: 1.0, radius: avatar / 2.0 };
    card.fills.push(circle);
    match alert.avatar.clone().filter(|bytes| platform::text::image_size(bytes).is_some()) {
        Some(bytes) => {
            card.images.push(CardImage { bytes, x: pad_x, y: circle_top, w: avatar, h: avatar, radius: avatar / 2.0 })
        }
        None => {
            let initial = chat_initial(name)
                .and_then(|letter| Block::new(&letter, alert_font(CountdownFont::System, size * 0.95, 700), CHAT_BACKGROUND));
            if let Some(letter) = initial {
                let (x, y) = (pad_x + ((avatar - letter.w) / 2.0).round(), circle_top + ((avatar - letter.h) / 2.0).round());
                card.texts.push(letter.at(x, y));
            }
        }
    }
    // Nombre y título, juntos y centrados junto al círculo.
    let left = pad_x + avatar + beside;
    let top = pad_y + ((header_h - name_block.h - title_h) / 2.0).round();
    let name_h = name_block.h;
    card.texts.push(name_block.at(left, top));
    if let Some(title) = title {
        card.texts.push(title.at(left, top + name_h));
    }
    card.add_lines(lines, emotes, pad_x, pad_y + header_h + spacing);
    card.finish()
}

/// Tamaño de la tarjeta de una alerta (para pruebas).
#[cfg(test)]
pub fn alert_size(alert: &TwitchAlert, style: &TwitchAlertStyle, max_width: f32) -> Option<(u32, u32)> {
    alert_card(alert, style, max_width).map(|card| (card.width, card.height))
}

/// Textos de la tarjeta de una alerta (para pruebas).
#[cfg(test)]
fn alert_texts(alert: &TwitchAlert, style: &TwitchAlertStyle) -> Vec<String> {
    alert_card(alert, style, 800.0).map(|card| card.texts.into_iter().map(|t| t.text).collect()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Scene;
    use std::time::Duration;

    fn alert(key: u64) -> Arc<TwitchAlert> {
        Arc::new(TwitchAlert {
            key,
            name: "midudev".into(),
            color: 0xFF4500,
            title: "Suscripción de nivel 1 · 5 meses".into(),
            text: "¡Gracias por los directos!".into(),
            ..Default::default()
        })
    }

    fn scene() -> Scene {
        let mut scene = Scene::new("Prueba");
        scene.sources.push(Source::new("Color", SourceKind::Color { rgb: 0x202020 }, (1920, 1080)));
        let kind = SourceKind::TwitchAlerts(TwitchAlertStyle::default());
        scene.sources.push(Source::new("Alertas", kind, (1920, 1080)));
        scene
    }

    fn compositor() -> Compositor {
        let mut comp = Compositor::new(GpuResources::prepare().expect("GPU"));
        comp.set_canvas(1920, 1080);
        comp
    }

    fn png(w: u32, h: u32) -> Arc<[u8]> {
        let image = image::RgbaImage::from_pixel(w, h, image::Rgba([40, 200, 120, 255]));
        let mut out = std::io::Cursor::new(Vec::new());
        image.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner().into()
    }

    #[test]
    fn alerts_are_in_the_common_frame() {
        let mut comp = compositor();
        let scene = scene();
        let start = Instant::now();
        comp.set_clock(start);
        assert_eq!(comp.compose(&scene, |_| None).len(), 1, "sin alerta, sólo el color");

        comp.set_twitch_alert(Some(alert(1)));
        assert!(comp.animating(), "entra animada");
        assert!(comp.needs_chat_settle());
        comp.set_clock(start + Duration::from_secs(1));
        let layers = comp.compose(&scene, |_| None);
        assert_eq!(layers.len(), 3, "color, sombra y tarjeta");
        assert!(comp.take_twitch_layers().is_none(), "nada aparte: va a todos los destinos");
        assert!(!comp.shows_test_alert());
        assert!(comp.render(&layers, Target::Program).is_some());

        // Al quitarla sale animada y después ya no se pinta.
        comp.set_twitch_alert(None);
        assert!(comp.shows_twitch_alert());
        comp.set_clock(start + Duration::from_secs(3));
        assert_eq!(comp.compose(&scene, |_| None).len(), 1);
        assert!(!comp.shows_twitch_alert());
        assert!(!comp.animating() && !comp.needs_chat_settle());
    }

    #[test]
    fn test_alerts_are_preview_only_and_ignore_the_filters() {
        let mut comp = compositor();
        let mut scene = scene();
        let SourceKind::TwitchAlerts(style) = &mut scene.sources[1].kind else { unreachable!() };
        style.subscriptions = false;
        let start = Instant::now();
        comp.set_clock(start);
        comp.set_twitch_alert(Some(alert(1)));
        comp.set_clock(start + Duration::from_secs(1));
        assert_eq!(comp.compose(&scene, |_| None).len(), 1, "esta fuente no muestra suscripciones");
        assert!(comp.take_twitch_layers().is_none());

        comp.set_twitch_alert(Some(Arc::new(TwitchAlert { test: true, ..(*alert(2)).clone() })));
        comp.set_clock(start + Duration::from_secs(2));
        assert_eq!(comp.compose(&scene, |_| None).len(), 1, "la prueba no entra en la imagen común");
        let preview = comp.take_twitch_layers().expect("la prueba sí se ve en el preview");
        assert!(preview.preview_only);
        assert!(comp.shows_test_alert());
        assert_eq!(preview.layers.len(), 2);
        assert!(comp.take_twitch_layers().is_none(), "se toman una vez");
    }

    #[test]
    fn alert_stays_above_later_sources() {
        let mut comp = compositor();
        let mut scene = scene();
        let alerts = scene.sources.remove(1);
        scene.sources.insert(0, alerts);
        let start = Instant::now();
        comp.set_clock(start);
        comp.set_twitch_alert(Some(alert(1)));
        comp.set_clock(start + Duration::from_secs(1));
        let layers = comp.compose(&scene, |_| None);
        assert_eq!(layers.len(), 3);
        assert!(matches!(layers[0].content, LayerContent::Color(0x202020)), "el color queda debajo");
        assert!(matches!(layers[2].content, LayerContent::Frame(LayerFrame::Raster(_))), "la tarjeta, encima de todo");
    }

    #[test]
    fn card_grows_with_the_message() {
        let style = TwitchAlertStyle::default();
        let (w, h) = alert_size(&alert(1), &style, 800.0).expect("tarjeta");
        assert!(w > 200 && w <= 800, "{w}");
        let quiet = TwitchAlertStyle { message: false, ..style.clone() };
        let (_, short) = alert_size(&alert(1), &quiet, 800.0).unwrap();
        assert!(short < h, "sin mensaje es más baja: {short} vs {h}");
        let long = TwitchAlert {
            text: "Un mensaje muy largo que no cabe en una sola línea de la tarjeta de la alerta".repeat(2),
            ..(*alert(1)).clone()
        };
        let (lw, lh) = alert_size(&long, &style, 800.0).unwrap();
        assert!(lw <= 800 && lh > h, "se parte en líneas: {lw}×{lh}");
        let spam = TwitchAlert { text: "a".repeat(400), ..(*alert(1)).clone() };
        let (sw, _) = alert_size(&spam, &style, 800.0).expect("una palabra enorme se parte");
        assert!(sw <= 800, "{sw}");
    }

    #[test]
    fn alert_without_avatar_draws_the_initial() {
        let style = TwitchAlertStyle::default();
        let texts = alert_texts(&alert(1), &style);
        assert_eq!(texts.first().map(String::as_str), Some("M"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "⭐ Suscripción de nivel 1 · 5 meses"), "{texts:?}");
        let gift = TwitchAlert { event: TwitchAlertEvent::Gift, title: "Regala 5 suscripciones".into(), ..(*alert(1)).clone() };
        assert!(alert_texts(&gift, &style).iter().any(|t| t == "🎁 Regala 5 suscripciones"));
        // Con foto, sin inicial; una foto que no se puede leer vuelve a la inicial.
        let photo = TwitchAlert { avatar: Some(png(64, 64)), ..(*alert(1)).clone() };
        assert_ne!(alert_texts(&photo, &style).first().map(String::as_str), Some("M"));
        let card = alert_card(&photo, &style, 800.0).unwrap();
        assert_eq!(card.images.len(), 1);
        assert_eq!(card.images[0].radius * 2.0, card.images[0].w, "en círculo");
        let broken = TwitchAlert { avatar: Some(Arc::from(&b"nope"[..])), ..(*alert(1)).clone() };
        assert_eq!(alert_texts(&broken, &style).first().map(String::as_str), Some("M"));
        // Un nombre sin letras usa su primer carácter.
        let symbols = TwitchAlert { name: "__".into(), ..(*alert(1)).clone() };
        assert_eq!(alert_texts(&symbols, &style).first().map(String::as_str), Some("_"));
        // Sin nombre (Twitch a veces no lo manda), la alerta sale igual, como anónima.
        let empty = TwitchAlert { name: "  ".into(), ..(*alert(1)).clone() };
        let texts = alert_texts(&empty, &style);
        assert!(texts.iter().any(|t| t == crate::i18n::tr("Anónimo", "Anonymous")), "{texts:?}");
    }

    #[test]
    fn emotes_are_images_and_missing_ones_leave_a_gap() {
        let style = TwitchAlertStyle::default();
        let text = "hola Kappa adiós PogChamp fin".to_string();
        let kappa = text.find("Kappa").unwrap();
        let pog = text.find("PogChamp").unwrap();
        let emotes = vec![(kappa..kappa + 5, png(28, 28)), (pog..pog + 8, Arc::from(&[][..]))];
        let with = TwitchAlert { text, emotes, ..(*alert(1)).clone() };
        let card = alert_card(&with, &style, 800.0).expect("tarjeta");
        assert_eq!(card.images.len(), 1, "sólo el que ha llegado; el otro es un hueco");
        let texts: Vec<_> = card.texts.iter().map(|t| t.text.as_str()).collect();
        assert!(!texts.iter().any(|t| t.contains("Kappa") || t.contains("PogChamp")), "{texts:?}");
        // Un emote ilegible se queda como texto.
        let broken = TwitchAlert { emotes: vec![(kappa..kappa + 5, Arc::from(&b"nope"[..]))], ..with.clone() };
        let card = alert_card(&broken, &style, 800.0).unwrap();
        assert!(card.images.is_empty());
        assert!(card.texts.iter().any(|t| t.text.contains("Kappa")));
        // Un rango fuera del texto no rompe nada.
        let wrong = TwitchAlert { emotes: vec![(500..505, png(28, 28))], ..with };
        assert!(alert_card(&wrong, &style, 800.0).is_some());
    }
}
