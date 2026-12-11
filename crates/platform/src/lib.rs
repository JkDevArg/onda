// SPDX-License-Identifier: GPL-3.0-only
//! Capa segura sobre las APIs de Windows que usa Onda.
//!
//! Todo el código `unsafe` del proyecto vive en este crate: llamadas FFI y COM
//! (Direct3D 11, Media Foundation, WASAPI, Windows Graphics Capture, Win32).
//! Cada función pública es segura con cualquier argumento y cada bloque
//! `unsafe` explica por qué es correcto. La aplicación (`onda`) declara
//! `#![forbid(unsafe_code)]` y sólo usa estas APIs.

#![deny(unsafe_op_in_unsafe_fn)]

pub mod aac;
pub mod camera;
pub mod capture;
pub mod compose;
pub mod mf;
pub mod cv;
pub mod d3d;
pub mod input;
pub mod media;
pub mod net;
pub mod process;
mod rotate;
pub mod shared;
pub mod text;
pub mod sys;
pub mod wasapi;

/// Equivalente en Windows de `objc2::rc::autoreleasepool`: no hay pool que
/// vaciar, así que sólo ejecuta `f`. Se conserva para no tocar las llamadas.
#[inline]
pub fn with_pool<R>(f: impl FnOnce() -> R) -> R {
    f()
}

/// Ejecuta código llamado desde el sistema (callbacks COM) sin dejar que un
/// pánico cruce el límite FFI: si ocurre, el hook ya lo registró y se devuelve
/// el valor de reserva.
pub(crate) fn from_system_or<R>(default: R, f: impl FnOnce() -> R) -> R {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(default)
}

#[allow(dead_code)]
pub(crate) fn from_system(f: impl FnOnce()) {
    from_system_or((), f);
}
