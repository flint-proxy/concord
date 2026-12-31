use serde::Serialize;

const API: u32 = 1;

/// `mihomo` is the key every core of Flint gives its own version under.
#[derive(Serialize)]
pub struct Info {
    build: &'static str,
    api: u32,
    serial: u32,
    line: &'static str,
    mihomo: &'static str,
}

pub fn info() -> Info {
    Info {
        build: option_env!("FLINT_CORE_BUILD").unwrap_or("dev"),
        api: API,
        serial: option_env!("FLINT_CORE_SERIAL")
            .and_then(|serial| serial.parse().ok())
            .unwrap_or(0),
        line: "concord",
        mihomo: option_env!("FLINT_CORE_VERSION").unwrap_or(concord_engine::VERSION),
    }
}

pub fn is_official() -> bool {
    matches!(option_env!("FLINT_CORE_CHANNEL"), Some("release" | "dev"))
}

pub fn is_dev() -> bool {
    option_env!("FLINT_CORE_CHANNEL") == Some("dev")
}
