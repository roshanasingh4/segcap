//! The facts about the machine the engine acts on, behind a trait so the
//! engine's decisions are tested with a host the test controls. The real
//! one asks Windows through `segcap_capture::host`.

use std::path::Path;

/// What the engine asks the machine. Every answer may be "unknown".
pub trait Host: Send + Sync + 'static {
    /// Bytes free for this user on the volume that holds `dir`. `None`
    /// when the volume does not say.
    fn free_space(&self, dir: &Path) -> Option<u64>;
    /// Makes "start with Windows" match `wanted` for this executable.
    /// The error is a sentence for the user.
    fn set_autostart(&self, wanted: bool) -> Result<(), String>;
}

/// The machine the app runs on.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemHost;

impl Host for SystemHost {
    fn free_space(&self, dir: &Path) -> Option<u64> {
        segcap_capture::host::disk::free_space(dir).ok()
    }

    fn set_autostart(&self, wanted: bool) -> Result<(), String> {
        segcap_capture::host::autostart::apply(wanted).map_err(|e| {
            format!(
                "Starting segcap with Windows could not be switched {}: {e}.",
                if wanted { "on" } else { "off" }
            )
        })
    }
}
