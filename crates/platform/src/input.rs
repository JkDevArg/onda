// SPDX-License-Identifier: GPL-3.0-only
//! Botones extra del ratón en todo el sistema. No es meta del port (ver el
//! diseño): el gancho existe para no tocar la UI, pero nunca dispara.

/// ¿Hay gancho global de botones del ratón? En Windows, no (la UI lo dice).
pub const SUPPORTED: bool = false;

/// Primer botón "extra" (los de upstream empiezan en 2).
pub const FIRST_EXTRA_BUTTON: i64 = 2;

/// Gancho global de botones del ratón. En Windows no hace nada.
pub struct MouseButtonHook {
    _private: (),
}

impl MouseButtonHook {
    pub fn start(_on_press: impl Fn(i64) + Send + 'static) -> Self {
        MouseButtonHook { _private: () }
    }

    pub fn set_buttons(&self, _buttons: impl IntoIterator<Item = i64>) {}

    pub fn set_learning(&self, _on: bool) {}
}

/// En Windows no hace falta un permiso de accesibilidad.
pub fn has_permission() -> bool {
    true
}
