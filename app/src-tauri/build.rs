fn main() {
    // Baked into the app by `option_env!` in src/updater.rs. A release
    // build sets them (docs/release.md); a local build sets none and gets
    // an app that does not update itself.
    for var in [
        "SEGCAP_CHANNEL",
        "SEGCAP_UPDATER_PUBKEY",
        "SEGCAP_UPDATE_ENDPOINT",
        "SEGCAP_BUILD_SHA",
    ] {
        println!("cargo:rerun-if-env-changed={var}");
    }
    // A misspelt channel would silently build an app that never updates.
    if let Ok(channel) = std::env::var("SEGCAP_CHANNEL") {
        if !matches!(channel.trim(), "" | "canary" | "dev" | "stable") {
            panic!("SEGCAP_CHANNEL must be canary, dev or stable, not {channel:?}");
        }
    }
    tauri_build::build()
}
