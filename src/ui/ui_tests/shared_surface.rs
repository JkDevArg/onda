//! La ventana de Windows dibuja la textura compartida del preview (parche de
//! `vendor/gpui-pre-windows`, ver su ONDA.md). Se usa una ventana real oculta:
//! no se muestra ni toma el foco; se renderiza a una imagen sin presentarla.

use gpui_kit::{
    Bounds, ContentMask, PaintSurface, Pixels, Platform, ScaledPixels, Scene, SharedSurfaceStatus, SharedTexture,
    WindowHandle, WindowId, WindowParams, point, px, size,
};

struct Empty;

impl gpui_kit::Render for Empty {
    fn render(&mut self, _: &mut gpui_kit::Window, _: &mut gpui_kit::Context<Self>) -> impl gpui_kit::IntoElement {
        gpui_kit::div()
    }
}

fn hidden_window(platform: &dyn Platform) -> Box<dyn gpui_kit::PlatformWindow> {
    let handle: gpui_kit::AnyWindowHandle = WindowHandle::<Empty>::new(WindowId::from(0xD3D11)).into();
    let bounds: Bounds<Pixels> = Bounds { origin: point(px(-10000.), px(-10000.)), size: size(px(200.), px(100.)) };
    platform
        .open_window(
            handle,
            WindowParams {
                bounds,
                titlebar: None,
                kind: gpui_kit::WindowKind::Normal,
                is_movable: false,
                app_owns_titlebar_drag: false,
                is_resizable: false,
                is_minimizable: false,
                focus: false,
                show: false,
                icon: None,
                display_id: None,
                app_id: None,
                window_min_size: None,
            },
        )
        .expect("ventana oculta")
}

fn scene_with(texture: SharedTexture) -> Scene {
    let bounds: Bounds<ScaledPixels> =
        Bounds { origin: point(ScaledPixels(0.), ScaledPixels(0.)), size: size(ScaledPixels(200.), ScaledPixels(100.)) };
    let mut scene = Scene::default();
    scene.insert_primitive(PaintSurface { order: 0, bounds, content_mask: ContentMask { bounds }, shared_texture: texture });
    scene.finish();
    scene
}

#[test]
#[ignore = "hw"]
fn the_window_paints_the_shared_preview_texture() {
    let platform = gpui_kit::platform::current_platform(false);
    // Lo que haría la app al arrancar: crea el dispositivo Direct3D de las ventanas.
    drop(platform.request_windowing(gpui_kit::WindowingRequest::Windowed(gpui_kit::GraphicalEnvironment::detect())));
    let window = hidden_window(&*platform);

    // El motor publica un frame BGRA de un color en su ring compartido.
    let (w, h) = (64u32, 32u32);
    let bgra: Vec<u8> = [0x33, 0x66, 0xCC, 0xFF].iter().copied().cycle().take((w * h * 4) as usize).collect();
    let frame = platform::cv::PixelBuffer::from_bgra(w, h, &bgra).unwrap();
    let mut ring = platform::shared::SharedRing::new(w, h).unwrap();
    let shared = ring.publish(&frame).unwrap();

    gpui_kit::reset_shared_surface_status();
    let texture = SharedTexture { handle: shared.handle, width: shared.width, height: shared.height };
    let image = window.render_to_image(&scene_with(texture)).expect("render_to_image");
    assert_eq!(gpui_kit::shared_surface_status(), SharedSurfaceStatus::Working);
    // RGBA del color publicado, escalado a toda la superficie.
    for (x, y) in [(10, 10), (100, 50), (190, 90)] {
        let px = image.get_pixel(x, y).0;
        for (got, want) in px.iter().zip([0xCC, 0x66, 0x33, 0xFF]) {
            assert!((i32::from(*got) - want).abs() <= 2, "({x}, {y}): {px:?}");
        }
    }

    // Un handle que no es de ninguna textura: no se dibuja y la app se entera.
    gpui_kit::reset_shared_surface_status();
    let bogus = SharedTexture { handle: 0x1234_5670, width: w, height: h };
    let image = window.render_to_image(&scene_with(bogus)).expect("render_to_image");
    assert_eq!(gpui_kit::shared_surface_status(), SharedSurfaceStatus::Failed);
    assert_ne!(image.get_pixel(100, 50).0, [0xCC, 0x66, 0x33, 0xFF]);
    gpui_kit::reset_shared_surface_status();
}

/// La UI deja la textura compartida si la ventana no puede abrirla, o si tras
/// unos frames pintándola el renderer no ha dicho nada (parche quitado).
#[test]
fn shared_preview_falls_back_when_the_window_cannot_draw_it() {
    use super::super::main_view::{SHARED_PREVIEW_PATIENCE, keeps_shared_preview};
    assert!(!keeps_shared_preview(SharedSurfaceStatus::Failed, 0));
    assert!(keeps_shared_preview(SharedSurfaceStatus::Working, 10 * SHARED_PREVIEW_PATIENCE));
    assert!(keeps_shared_preview(SharedSurfaceStatus::Unknown, SHARED_PREVIEW_PATIENCE - 1));
    assert!(!keeps_shared_preview(SharedSurfaceStatus::Unknown, SHARED_PREVIEW_PATIENCE));
}
