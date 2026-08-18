//! Optional logcat bridge.
//!
//! LiveKit and libwebrtc are chatty through the `log` crate. Without a logger
//! installed those calls are cheap no-ops, so this is opt-in via
//! `argon_voice_init_logging`.

use std::sync::Once;

static INIT: Once = Once::new();

fn level_filter(level: i32) -> log::LevelFilter {
    match level {
        0 => log::LevelFilter::Off,
        1 => log::LevelFilter::Error,
        2 => log::LevelFilter::Warn,
        3 => log::LevelFilter::Info,
        4 => log::LevelFilter::Debug,
        _ => log::LevelFilter::Trace,
    }
}

#[cfg(target_os = "android")]
pub fn init(level: i32) {
    INIT.call_once(|| {
        android_logger::init_once(
            android_logger::Config::default()
                .with_max_level(level_filter(level))
                .with_tag("argon-voice"),
        );
    });
}

#[cfg(not(target_os = "android"))]
pub fn init(level: i32) {
    INIT.call_once(|| {
        log::set_max_level(level_filter(level));
    });
}
