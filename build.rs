/// Ajustes que se incrustan al compilar (los leen `option_env!`). No van en el
/// código: cada build usa los suyos, del entorno o de `.env.local` (ignorado por git).
const BUILD_SETTINGS: [&str; 3] =
    ["ONDA_TWITCH_CLIENT_ID", "ONDA_YOUTUBE_CLIENT_ID", "ONDA_YOUTUBE_CLIENT_SECRET"];

fn main() {
    let root = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());

    // Ícono y datos de versión de Windows (el manifest lo pone GPUI).
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let dir = root.join("resources/windows");
        println!("cargo:rerun-if-changed={}", dir.join("onda.rc").display());
        println!("cargo:rerun-if-changed={}", dir.join("onda.ico").display());
        let version = std::env::var("CARGO_PKG_VERSION").unwrap();
        let mut parts: Vec<&str> = version.split(['.', '-']).take(3).collect();
        parts.resize(3, "0");
        let commas = format!("{},0", parts.join(","));
        let defines = [("ONDA_VERSION_COMMAS", commas), ("ONDA_VERSION_STR", format!("\"{version}\""))];
        embed_resource::compile(dir.join("onda.rc"), embed_resource::ParamsMacrosAndIncludeDirs(defines.iter().map(|(k, v)| (*k, Some(v.as_str()))), [&dir]))
            .manifest_required()
            .expect("no se pudo compilar resources/windows/onda.rc");
    }

    // Lo que ya viene en el entorno manda sobre `.env.local`. Si el archivo no
    // existe no se vigila (Cargo recompilaría siempre): tras crearlo, `touch build.rs`.
    for key in BUILD_SETTINGS {
        println!("cargo:rerun-if-env-changed={key}");
    }
    let env_file = root.join(".env.local");
    let Ok(text) = std::fs::read_to_string(&env_file) else { return };
    println!("cargo:rerun-if-changed={}", env_file.display());
    for line in text.lines().map(str::trim).filter(|l| !l.starts_with('#')) {
        let Some((key, value)) = line.split_once('=') else { continue };
        let (key, value) = (key.trim(), value.trim().trim_matches('"'));
        if BUILD_SETTINGS.contains(&key) && !value.is_empty() && std::env::var_os(key).is_none() {
            println!("cargo:rustc-env={key}={value}");
        }
    }
}
