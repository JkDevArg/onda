//! Piezas de OAuth que comparten YouTube y Kick: PKCE y la vuelta del
//! navegador a un puerto local.

mod loopback;
pub mod pkce;

pub use loopback::{Service, wait_code};
