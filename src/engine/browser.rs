//! Fuente de navegador (página web). Pendiente en Windows (fase 3: WebView2);
//! por ahora la fuente se dibuja vacía y lo avisa en el log. La versión de
//! macOS (WKWebView) está en upstream (`src/engine/browser.rs`).

use super::capture::FrameSlot;
use crate::config::BrowserSource;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Página web capturada mientras existe.
pub struct BrowserCapture {
    _private: (),
}

impl BrowserCapture {
    /// `active`: hay alguien consumiendo frames (preview visible o emisión).
    pub fn start(source: &BrowserSource, slot: Arc<FrameSlot>, active: Arc<AtomicBool>) -> Self {
        let _ = (slot, active);
        super::not_yet_on_windows("navegador", host_of(&source.url));
        Self { _private: () }
    }
}

/// Sólo el servidor de una URL: las de los overlays llevan su clave en la ruta
/// o en los parámetros, y el registro no debe guardarla.
fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next().unwrap_or_default()
}

/// JavaScript que añade `css` a la página como hoja de estilos.
#[allow(dead_code)]
fn css_script(css: &str) -> String {
    let literal = serde_json::to_string(css).unwrap_or_else(|_| "\"\"".into());
    format!(
        "(function(){{var s=document.createElement('style');s.textContent={literal};\
         (document.head||document.documentElement).appendChild(s);}})();"
    )
}

#[cfg(test)]
mod tests {
    use super::{css_script, host_of};

    #[test]
    fn logs_never_keep_an_overlay_key() {
        assert_eq!(host_of("https://streamlabs.com/alert-box/v3/SECRET?x=1"), "streamlabs.com");
        assert_eq!(host_of("file:///Users/me/chat.html"), "");
        assert_eq!(host_of("localhost:3000/overlay#k"), "localhost:3000");
    }

    #[test]
    fn css_is_escaped_as_a_js_string() {
        let js = css_script("body { content: \"</style>\" }\n");
        assert!(js.contains(r#"s.textContent="body { content: \"</style>\" }\n""#), "{js}");
    }
}
