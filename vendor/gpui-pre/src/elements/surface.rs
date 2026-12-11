use crate::{
    App, Bounds, Element, ElementId, GlobalElementId, InspectorElementId, IntoElement, LayoutId,
    ObjectFit, Pixels, Style, StyleRefinement, Styled, Window,
};
#[cfg(any(target_os = "macos", target_os = "ios"))]
use objc2_core_foundation::CFRetained;
#[cfg(any(target_os = "macos", target_os = "ios"))]
use objc2_core_video::{CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetWidth};
use refineable::Refineable;

/// A source of a surface's content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SurfaceSource {
    /// A CoreVideo image buffer
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    Surface(CFRetained<CVPixelBuffer>),
    /// Onda: una textura Direct3D 11 compartida (ver `SharedTexture`).
    #[cfg(target_os = "windows")]
    D3D11(crate::SharedTexture),
}

#[cfg(target_os = "windows")]
impl From<crate::SharedTexture> for SurfaceSource {
    fn from(value: crate::SharedTexture) -> Self {
        SurfaceSource::D3D11(value)
    }
}

/// Onda: estado de las superficies compartidas en esta ventana (Windows). El
/// renderer lo actualiza al abrir cada textura: si nunca ha podido abrir una
/// (otra GPU, driver sin soporte), la app debe usar otra ruta.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SharedSurfaceStatus {
    /// Todavía no se ha dibujado ninguna.
    Unknown,
    /// Al menos una se abrió y se dibujó.
    Working,
    /// Ninguna se pudo abrir.
    Failed,
}

static SHARED_SURFACES: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Onda: ver [`SharedSurfaceStatus`].
pub fn shared_surface_status() -> SharedSurfaceStatus {
    match SHARED_SURFACES.load(std::sync::atomic::Ordering::Relaxed) {
        1 => SharedSurfaceStatus::Working,
        2 => SharedSurfaceStatus::Failed,
        _ => SharedSurfaceStatus::Unknown,
    }
}

/// Onda: lo llama el renderer al abrir una textura compartida. Un fallo tras
/// haber funcionado (un handle viejo) no cambia el estado.
#[doc(hidden)]
pub fn report_shared_surface(opened: bool) {
    use std::sync::atomic::Ordering;
    if opened {
        SHARED_SURFACES.store(1, Ordering::Relaxed);
    } else {
        let _ = SHARED_SURFACES.compare_exchange(0, 2, Ordering::Relaxed, Ordering::Relaxed);
    }
}

/// Onda: vuelve a `Unknown` (pruebas y reintentos de la app).
#[doc(hidden)]
pub fn reset_shared_surface_status() {
    SHARED_SURFACES.store(0, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
impl From<CFRetained<CVPixelBuffer>> for SurfaceSource {
    fn from(value: CFRetained<CVPixelBuffer>) -> Self {
        SurfaceSource::Surface(value)
    }
}

/// A surface element.
pub struct Surface {
    source: SurfaceSource,
    object_fit: ObjectFit,
    style: StyleRefinement,
}

/// Create a new surface element.
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "windows"))]
pub fn surface(source: impl Into<SurfaceSource>) -> Surface {
    Surface {
        source: source.into(),
        object_fit: ObjectFit::Contain,
        style: Default::default(),
    }
}

impl Surface {
    /// Set the object fit for the image.
    pub fn object_fit(mut self, object_fit: ObjectFit) -> Self {
        self.object_fit = object_fit;
        self
    }
}

impl Element for Surface {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.refine(&self.style);
        let layout_id = window.request_layout(style, [], cx);
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        #[cfg_attr(
            not(any(target_os = "macos", target_os = "ios", target_os = "windows")),
            allow(unused_variables)
        )]
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        _: &mut Self::PrepaintState,
        #[cfg_attr(
            not(any(target_os = "macos", target_os = "ios", target_os = "windows")),
            allow(unused_variables)
        )]
        window: &mut Window,
        _: &mut App,
    ) {
        match &self.source {
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            SurfaceSource::Surface(surface) => {
                let size = crate::size(
                    CVPixelBufferGetWidth(surface).into(),
                    CVPixelBufferGetHeight(surface).into(),
                );
                let new_bounds = self.object_fit.get_bounds(bounds, size);
                // TODO: Add support for corner_radii
                window.paint_surface(new_bounds, surface.clone());
            }
            #[cfg(target_os = "windows")]
            SurfaceSource::D3D11(texture) => {
                let size = crate::size(texture.width.into(), texture.height.into());
                let new_bounds = self.object_fit.get_bounds(bounds, size);
                window.paint_surface(new_bounds, *texture);
            }
            #[allow(unreachable_patterns)]
            _ => {}
        }
    }
}

impl IntoElement for Surface {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Styled for Surface {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}
