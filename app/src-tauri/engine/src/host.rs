//! The facts about the machine the engine acts on, behind a trait so the
//! engine's decisions are tested with a host the test controls. The real
//! one asks Windows through `segcap_capture::host`.

use segcap_uploader::proxy::{AutoProxy, SystemProxy};
use std::path::Path;
use std::sync::Arc;

/// What the engine asks the machine. Every answer may be "unknown".
pub trait Host: Send + Sync + 'static {
    /// Bytes free for this user on the volume that holds `dir`. `None`
    /// when the volume does not say.
    fn free_space(&self, dir: &Path) -> Option<u64>;
    /// Makes "start with Windows" match `wanted` for this executable.
    /// The error is a sentence for the user.
    fn set_autostart(&self, wanted: bool) -> Result<(), String>;
    /// The proxy settings of the signed-in user, and the system's way of
    /// evaluating a setup script, if it has one. What they mean is
    /// decided in `segcap_uploader::proxy`.
    fn proxy(&self) -> (SystemProxy, Option<AutoProxy>) {
        (SystemProxy::default(), None)
    }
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

    fn proxy(&self) -> (SystemProxy, Option<AutoProxy>) {
        let user = segcap_capture::host::proxy::user_settings();
        let system = SystemProxy {
            proxy: user.proxy,
            bypass: user.bypass,
            pac_url: user.pac_url,
            auto_detect: user.auto_detect,
        };
        // Only Windows can evaluate a setup script.
        let auto: Option<AutoProxy> = if cfg!(windows) {
            let pac = system.pac_url.clone();
            let detect = system.auto_detect;
            Some(Arc::new(move |url: &str| {
                segcap_capture::host::proxy::auto_proxy_for(url, pac.as_deref(), detect)
            }))
        } else {
            None
        };
        (system, auto)
    }
}
