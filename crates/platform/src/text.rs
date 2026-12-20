// SPDX-License-Identifier: GPL-3.0-only
//! Texto con DirectWrite y Direct2D: mide líneas y pinta «tarjetas» (rellenos
//! redondeados, imágenes y textos encima) en un bitmap WIC en memoria, BGRA
//! premultiplicado. Es el papel del `CGContext` de la versión de macOS: el texto
//! cambia poco y el compositor guarda el resultado en su caché, así que no hace
//! falta pintarlo en la GPU ni competir con el compositor por el dispositivo.

use std::sync::OnceLock;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, D2D1_FACTORY_OPTIONS, D2D1_FACTORY_TYPE_MULTI_THREADED,
    D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT,
    D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory,
    ID2D1Factory,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_FEATURE, DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES, DWRITE_FONT_STRETCH_NORMAL,
    DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT, DWRITE_TEXT_METRICS, DWRITE_TEXT_RANGE, DWRITE_WORD_WRAPPING_NO_WRAP,
    DWriteCreateFactory, IDWriteFactory, IDWriteTextLayout,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Direct2D::ID2D1RenderTarget;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmapFrameDecode, IWICImagingFactory,
    WICBitmapCacheOnLoad, WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeMedianCut,
    WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoIncrementMTAUsage};
use windows::core::{BOOL, HSTRING, PCWSTR, w};
use windows_numerics::{Matrix3x2, Vector2};

/// Lado máximo de una tarjeta, en píxeles.
const MAX_SIDE: u32 = 16384;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    System,
    Rounded,
    Serif,
    Mono,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Font {
    pub family: Family,
    /// En píxeles (DIP a 96 ppp).
    pub size: f32,
    /// 400 normal, 600 seminegrita, 700 negrita, 900 negra.
    pub weight: u16,
    /// Cifras de ancho fijo (OpenType `tnum`).
    pub tabular: bool,
}

/// Rectángulo redondeado relleno de un color sRGB (0xRRGGBB) con opacidad.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fill {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub rgb: u32,
    pub alpha: f32,
    pub radius: f32,
}

/// Una línea de texto con la esquina superior izquierda de su caja en (`x`, `y`).
#[derive(Clone, Debug, PartialEq)]
pub struct TextRun {
    pub text: String,
    pub font: Font,
    pub rgb: u32,
    pub x: f32,
    pub y: f32,
}

/// Una imagen (PNG, JPEG, GIF, WebP… lo que lea WIC; de una animada, su primer
/// cuadro) estirada al rectángulo y recortada a sus esquinas redondeadas: con
/// `radius` igual a medio lado, un círculo. Si no se puede leer, no se pinta.
#[derive(Clone, Debug, PartialEq)]
pub struct CardImage {
    pub bytes: std::sync::Arc<[u8]>,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub radius: f32,
}

/// Lo que se pinta: primero los rellenos, en orden; encima las imágenes y, por
/// último, los textos.
#[derive(Clone, Debug, PartialEq)]
pub struct Card {
    pub width: u32,
    pub height: u32,
    pub fills: Vec<Fill>,
    pub images: Vec<CardImage>,
    pub texts: Vec<TextRun>,
}

struct Factories {
    write: IDWriteFactory,
    d2d: ID2D1Factory,
    wic: IWICImagingFactory,
    mono: PCWSTR,
}

// SAFETY: la fábrica de DirectWrite es compartida (DWRITE_FACTORY_TYPE_SHARED) y la
// de Direct2D multihilo, las dos seguras entre hilos; la de WIC es libre de hilos
// (CLSID_WICImagingFactory es «Both»). `mono` apunta a un literal estático.
unsafe impl Send for Factories {}
unsafe impl Sync for Factories {}

fn factories() -> Option<&'static Factories> {
    static FACTORIES: OnceLock<Option<Factories>> = OnceLock::new();
    FACTORIES
        .get_or_init(|| {
            // SAFETY: inicializaciones COM sin punteros prestados; el MTA implícito
            // queda activo hasta salir (como en `mf::startup`).
            unsafe {
                let _ = CoIncrementMTAUsage();
                let write: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
                    .map_err(|e| log::warn!("DirectWrite: {e}"))
                    .ok()?;
                let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_MULTI_THREADED, Some(&D2D1_FACTORY_OPTIONS::default()))
                    .map_err(|e| log::warn!("Direct2D: {e}"))
                    .ok()?;
                let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| log::warn!("WIC: {e}"))
                    .ok()?;
                let mono = if has_family(&write, w!("Cascadia Mono")) { w!("Cascadia Mono") } else { w!("Consolas") };
                Some(Factories { write, d2d, wic, mono })
            }
        })
        .as_ref()
}

/// La familia está instalada.
fn has_family(write: &IDWriteFactory, name: PCWSTR) -> bool {
    // SAFETY: punteros de salida locales; `name` es un literal terminado en cero.
    unsafe {
        let mut collection = None;
        if write.GetSystemFontCollection(&mut collection, false).is_err() {
            return false;
        }
        let Some(collection) = collection else { return false };
        let (mut index, mut exists) = (0u32, BOOL(0));
        collection.FindFamilyName(name, &mut index, &mut exists).is_ok() && exists.as_bool()
    }
}

fn family_name(factories: &Factories, family: Family) -> PCWSTR {
    match family {
        Family::System | Family::Rounded => w!("Segoe UI"),
        Family::Serif => w!("Cambria"),
        Family::Mono => factories.mono,
    }
}

/// Una línea de `text` sin ajuste, con su tipografía.
fn layout(factories: &Factories, text: &str, font: &Font) -> Option<IDWriteTextLayout> {
    if text.is_empty() || !font.size.is_finite() {
        return None;
    }
    let size = font.size.clamp(1.0, 4000.0);
    let wide: Vec<u16> = text.encode_utf16().collect();
    // SAFETY: cadenas UTF-16 vivas durante las llamadas; punteros COM válidos.
    unsafe {
        let format = factories
            .write
            .CreateTextFormat(
                family_name(factories, font.family),
                None,
                DWRITE_FONT_WEIGHT(i32::from(font.weight.clamp(1, 999))),
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                &HSTRING::from("es-pe"),
            )
            .ok()?;
        format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP).ok()?;
        let layout = factories.write.CreateTextLayout(&wide, &format, f32::MAX, f32::MAX).ok()?;
        if font.tabular {
            let typography = factories.write.CreateTypography().ok()?;
            typography
                .AddFontFeature(DWRITE_FONT_FEATURE { nameTag: DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES, parameter: 1 })
                .ok()?;
            layout
                .SetTypography(&typography, DWRITE_TEXT_RANGE { startPosition: 0, length: wide.len() as u32 })
                .ok()?;
        }
        Some(layout)
    }
}

fn metrics(layout: &IDWriteTextLayout) -> Option<(f32, f32)> {
    let mut m = DWRITE_TEXT_METRICS::default();
    // SAFETY: puntero de salida local.
    unsafe { layout.GetMetrics(&mut m) }.ok()?;
    (m.widthIncludingTrailingWhitespace.is_finite() && m.height.is_finite())
        .then_some((m.widthIncludingTrailingWhitespace, m.height))
}

/// Caja de una línea de `text` con `font`: ancho (con los espacios del final) y alto.
pub fn measure(text: &str, font: &Font) -> Option<(f32, f32)> {
    let factories = factories()?;
    metrics(&layout(factories, text, font)?)
}

fn color(rgb: u32, alpha: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: ((rgb >> 16) & 0xFF) as f32 / 255.0,
        g: ((rgb >> 8) & 0xFF) as f32 / 255.0,
        b: (rgb & 0xFF) as f32 / 255.0,
        a: alpha.clamp(0.0, 1.0),
    }
}

/// Primer cuadro de una imagen en memoria.
fn decode(factories: &Factories, bytes: &[u8]) -> Option<IWICBitmapFrameDecode> {
    if bytes.is_empty() {
        return None;
    }
    // SAFETY: el stream lee de `bytes`, que vive más que el decodificador: este
    // sólo se usa dentro de las llamadas de quien lo pide, con `bytes` prestado.
    unsafe {
        let stream = factories.wic.CreateStream().ok()?;
        stream.InitializeFromMemory(bytes).ok()?;
        let decoder = factories.wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand).ok()?;
        decoder.GetFrame(0).ok()
    }
}

/// Ancho y alto de una imagen en memoria; `None` si WIC no la puede leer.
pub fn image_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let frame = decode(factories()?, bytes)?;
    let (mut w, mut h) = (0, 0);
    // SAFETY: punteros de salida locales.
    unsafe { frame.GetSize(&mut w, &mut h) }.ok()?;
    (w > 0 && h > 0).then_some((w, h))
}

/// Pinta `image` en `target`: escalada con WIC (Fant, la de más calidad al
/// reducir) a su tamaño final y rellenando su rectángulo redondeado.
fn draw_image(factories: &Factories, target: &ID2D1RenderTarget, image: &CardImage) -> Option<()> {
    let (w, h) = (image.w.round(), image.h.round());
    if !(w >= 1.0 && h >= 1.0 && w <= MAX_SIDE as f32 && h <= MAX_SIDE as f32) || !image.x.is_finite() || !image.y.is_finite() {
        return None;
    }
    let frame = decode(factories, &image.bytes)?;
    // SAFETY: llamadas COM sobre objetos válidos; `image.bytes` vive durante toda
    // la función, que es cuando se leen los píxeles (al crear el bitmap de D2D).
    unsafe {
        let scaler = factories.wic.CreateBitmapScaler().ok()?;
        scaler.Initialize(&frame, w as u32, h as u32, WICBitmapInterpolationModeFant).ok()?;
        let converter = factories.wic.CreateFormatConverter().ok()?;
        converter
            .Initialize(&scaler, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeMedianCut)
            .ok()?;
        let bitmap = target.CreateBitmapFromWicBitmap(&converter, None).ok()?;
        let brush = target.CreateBitmapBrush(&bitmap, None, None).ok()?;
        brush.SetTransform(&Matrix3x2::translation(image.x, image.y));
        let radius = image.radius.clamp(0.0, w.min(h) / 2.0);
        let rect = D2D_RECT_F { left: image.x, top: image.y, right: image.x + w, bottom: image.y + h };
        target.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect, radiusX: radius, radiusY: radius }, &brush);
    }
    Some(())
}

/// Pinta `card` y devuelve sus píxeles BGRA premultiplicados (`width × height × 4`,
/// fila a fila desde arriba). `None` si algún lado es 0 o pasa de 16384.
pub fn rasterize(card: &Card) -> Option<Vec<u8>> {
    let (w, h) = (card.width, card.height);
    if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE {
        return None;
    }
    let factories = factories()?;
    // SAFETY: llamadas COM sobre objetos válidos; `pixels` mide exactamente
    // `stride × h` bytes, lo que pide `CopyPixels`.
    unsafe {
        let bitmap = factories.wic.CreateBitmap(w, h, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad).ok()?;
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        let target = factories.d2d.CreateWicBitmapRenderTarget(&bitmap, &props).ok()?;
        target.BeginDraw();
        target.Clear(Some(&color(0, 0.0)));
        target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        for fill in &card.fills {
            let brush = target.CreateSolidColorBrush(&color(fill.rgb, fill.alpha), None).ok()?;
            let radius = fill.radius.clamp(0.0, fill.w.min(fill.h).max(0.0) / 2.0);
            let rect = D2D_RECT_F { left: fill.x, top: fill.y, right: fill.x + fill.w, bottom: fill.y + fill.h };
            target.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect, radiusX: radius, radiusY: radius }, &brush);
        }
        for image in &card.images {
            draw_image(factories, &target, image);
        }
        for run in &card.texts {
            let Some(text) = layout(factories, &run.text, &run.font) else { continue };
            let brush = target.CreateSolidColorBrush(&color(run.rgb, 1.0), None).ok()?;
            target.DrawTextLayout(
                Vector2 { X: run.x, Y: run.y },
                &text,
                &brush,
                D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
            );
        }
        target.EndDraw(None, None).map_err(|e| log::warn!("Direct2D EndDraw: {e}")).ok()?;
        let stride = w * 4;
        let mut pixels = vec![0u8; (stride * h) as usize];
        bitmap.CopyPixels(std::ptr::null(), stride, &mut pixels).ok()?;
        Some(pixels)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn font(family: Family, size: f32, tabular: bool) -> Font {
        Font { family, size, weight: 700, tabular }
    }

    #[test]
    fn measure_grows_with_size_and_length() {
        let small = measure("Hola", &font(Family::System, 40.0, false)).unwrap();
        let big = measure("Hola", &font(Family::System, 80.0, false)).unwrap();
        assert!(big.0 > small.0 && big.1 > small.1, "{small:?} {big:?}");
        let longer = measure("Hola mundo", &font(Family::System, 40.0, false)).unwrap();
        assert!(longer.0 > small.0, "{small:?} {longer:?}");
        assert_eq!(measure("", &font(Family::System, 40.0, false)), None);
    }

    #[test]
    fn tabular_digits_have_the_same_width() {
        for family in [Family::System, Family::Mono, Family::Serif] {
            let f = font(family, 60.0, true);
            let (ones, eights) = (measure("111", &f).unwrap(), measure("888", &f).unwrap());
            assert!((ones.0 - eights.0).abs() <= 0.5, "{family:?}: {ones:?} {eights:?}");
        }
    }

    fn alpha(pixels: &[u8], width: u32, x: u32, y: u32) -> u8 {
        pixels[((y * width + x) * 4 + 3) as usize]
    }

    #[test]
    fn rasterize_draws_ink_inside_the_card() {
        let f = font(Family::System, 80.0, false);
        let (w, h) = measure("Onda", &f).unwrap();
        let card = Card {
            width: 400,
            height: 160,
            fills: Vec::new(),
            images: Vec::new(),
            texts: vec![TextRun { text: "Onda".into(), font: f, rgb: 0xFFFFFF, x: 0.0, y: 0.0 }],
        };
        let pixels = rasterize(&card).unwrap();
        assert_eq!(pixels.len(), 400 * 160 * 4);
        assert!(pixels.chunks_exact(4).any(|p| p[3] > 200), "sin tinta");
        let (bw, bh) = ((w.ceil() as u32 + 2).min(400), (h.ceil() as u32 + 2).min(160));
        for y in 0..160 {
            for x in 0..400 {
                if x >= bw || y >= bh {
                    assert_eq!(alpha(&pixels, 400, x, y), 0, "tinta fuera de la caja en {x},{y}");
                }
            }
        }
    }

    #[test]
    fn fill_is_premultiplied_with_its_color() {
        let card = Card {
            width: 40,
            height: 20,
            fills: vec![Fill { x: 0.0, y: 0.0, w: 40.0, h: 20.0, rgb: 0x336699, alpha: 0.5, radius: 4.0 }],
            images: Vec::new(),
            texts: Vec::new(),
        };
        let pixels = rasterize(&card).unwrap();
        let i = ((10 * 40 + 20) * 4) as usize;
        let want = [0x4C, 0x33, 0x19, 0x80];
        for (got, want) in pixels[i..i + 4].iter().zip(want) {
            assert!((*got as i32 - want).abs() <= 2, "{:?}", &pixels[i..i + 4]);
        }
        // La esquina queda fuera del radio: transparente.
        assert_eq!(alpha(&pixels, 40, 0, 0), 0);
    }

    fn png(w: u32, h: u32, rgba: [u8; 4]) -> std::sync::Arc<[u8]> {
        let image = image::RgbaImage::from_pixel(w, h, image::Rgba(rgba));
        let mut out = std::io::Cursor::new(Vec::new());
        image.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner().into()
    }

    #[test]
    fn image_size_reads_png() {
        assert_eq!(image_size(&png(8, 5, [255, 0, 0, 255])), Some((8, 5)));
        assert_eq!(image_size(b"nope"), None);
        assert_eq!(image_size(&[]), None);
    }

    #[test]
    fn image_is_clipped_to_a_circle() {
        let image = CardImage { bytes: png(8, 8, [255, 0, 0, 255]), x: 10.0, y: 10.0, w: 40.0, h: 40.0, radius: 20.0 };
        let card = Card { width: 60, height: 60, fills: Vec::new(), images: vec![image], texts: Vec::new() };
        let pixels = rasterize(&card).unwrap();
        let at = |x: u32, y: u32| &pixels[((y * 60 + x) * 4) as usize..((y * 60 + x) * 4 + 4) as usize];
        // BGRA: rojo opaco en el centro.
        let center = at(30, 30);
        assert!(center[2] > 240 && center[1] < 10 && center[0] < 10 && center[3] > 240, "{center:?}");
        // La esquina del cuadrado queda fuera del círculo; fuera del rectángulo, nada.
        assert_eq!(at(11, 11)[3], 0);
        assert_eq!(at(5, 30)[3], 0);
    }

    #[test]
    fn unreadable_image_is_skipped() {
        let broken = CardImage { bytes: std::sync::Arc::from(&b"nope"[..]), x: 0.0, y: 0.0, w: 20.0, h: 20.0, radius: 0.0 };
        let empty = CardImage { bytes: std::sync::Arc::from(&[][..]), ..broken.clone() };
        let card = Card { width: 20, height: 20, fills: Vec::new(), images: vec![broken, empty], texts: Vec::new() };
        let pixels = rasterize(&card).expect("la tarjeta se dibuja igual");
        assert!(pixels.chunks_exact(4).all(|p| p[3] == 0));
    }

    #[test]
    fn oversized_or_empty_cards_are_none() {
        let empty = Card { width: 0, height: 10, fills: Vec::new(), images: Vec::new(), texts: Vec::new() };
        let huge = Card { width: 20000, height: 10, fills: Vec::new(), images: Vec::new(), texts: Vec::new() };
        assert!(rasterize(&empty).is_none());
        assert!(rasterize(&huge).is_none());
    }

    #[test]
    fn emoji_falls_back_to_a_font_with_glyphs() {
        let f = font(Family::System, 60.0, false);
        let (plain, _) = measure("Hola ", &f).unwrap();
        let (w, h) = measure("Hola 🎉", &f).unwrap();
        assert!(w > plain + 10.0, "el emoji no ocupa sitio: {plain} {w}");
        let (cw, ch) = (w.ceil() as u32 + 4, h.ceil() as u32 + 4);
        let card = Card {
            width: cw,
            height: ch,
            fills: Vec::new(),
            images: Vec::new(),
            texts: vec![TextRun { text: "Hola 🎉".into(), font: f, rgb: 0xFFFFFF, x: 0.0, y: 0.0 }],
        };
        let pixels = rasterize(&card).unwrap();
        let start = plain.ceil() as u32 + 2;
        let ink = (0..ch).any(|y| (start..cw).any(|x| alpha(&pixels, cw, x, y) > 128));
        assert!(ink, "el emoji no se dibujó");
    }
}
