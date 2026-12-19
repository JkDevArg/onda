// SPDX-License-Identifier: GPL-3.0-only
// Copyright © 2026 Miguel Ángel Durán (midudev). Additional terms under
// section 7 of the license (attribution, trademarks): see NOTICE.md.
//! Onda: alternativa nativa a OBS para Windows, basada en Midulive de midudev.
//! Todo el código `unsafe` (FFI con las APIs del sistema) vive en
//! `crates/platform`, tras APIs seguras.
#![forbid(unsafe_code)]
/// Nombre del producto (el fork no puede llamarse Midulive: ver NOTICE.md).
pub const APP_NAME: &str = "Onda";

#[macro_use]
mod i18n;
mod config;
mod engine;
mod logging;
mod oauth;
mod obs_import;
mod selftest;
mod twitch;
mod youtube;
mod kick;
mod ui;

fn main() {
    // Agrupa las ventanas bajo el ícono de Onda en la barra de tareas.
    platform::process::set_app_id("Onda.Onda");
    logging::init();
    // Un directo no puede ir al ritmo de un proceso en segundo plano: con la
    // ventana tapada o minimizada Windows 11 aplicaría EcoQoS e ignoraría el reloj
    // de 1 ms que necesita el codificador de hardware (ver `FineTimer`).
    platform::process::disable_power_throttling();
    log::info!("Onda {} · {} · {}", env!("CARGO_PKG_VERSION"), platform::process::os_version(), platform::process::cpu_name());
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--import-obs") {
        std::process::exit(obs_import::cli(&args));
    }
    if args.iter().any(|a| a == "--kick-capture") {
        std::process::exit(kick::capture::cli(&args));
    }
    if args.iter().any(|a| a == "--selftest") {
        // En Windows no hace falta un run loop en el hilo principal: la prueba
        // corre aquí mismo y el proceso sale con su código.
        std::process::exit(selftest::run(&args));
    }
    ui::run();
}
