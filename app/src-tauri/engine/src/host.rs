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
    /// Windows says the connection to the internet is metered. False
    /// when it is not known.
    fn metered(&self) -> bool {
        false
    }
    /// The PC runs on battery. False when it is not known.
    fn on_battery(&self) -> bool {
        false
    }
    /// Lowers the CPU priority of the calling thread: uploading and
    /// hashing stay out of the way of the edit. Never for a thread while
    /// it may run a journal call (see `segcap_capture::host::priority`).
    fn background_thread(&self) {}
    /// Undoes [`Self::background_thread`] on the calling thread.
    fn foreground_thread(&self) {}
    /// Called for each segment file opened to be hashed or uploaded.
    fn background_file(&self, _file: &std::fs::File) {}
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
                use segcap_capture::host::proxy::{auto_proxy_for, AutoProxyAnswer};
                use segcap_uploader::proxy::AutoAnswer;
                match auto_proxy_for(url, pac.as_deref(), detect) {
                    AutoProxyAnswer::Proxy(list) => AutoAnswer::Proxy(list),
                    AutoProxyAnswer::Direct => AutoAnswer::Direct,
                    AutoProxyAnswer::Failed => AutoAnswer::Failed,
                }
            }))
        } else {
            None
        };
        (system, auto)
    }

    fn metered(&self) -> bool {
        use segcap_capture::host::conditions::{network_cost, NetworkCost};
        network_cost() == NetworkCost::Metered
    }

    fn on_battery(&self) -> bool {
        use segcap_capture::host::conditions::{power_source, PowerSource};
        power_source() == PowerSource::Battery
    }

    fn background_thread(&self) {
        segcap_capture::host::priority::lower_current_thread();
    }

    fn foreground_thread(&self) {
        segcap_capture::host::priority::restore_current_thread();
    }

    fn background_file(&self, file: &std::fs::File) {
        segcap_capture::host::priority::low_io_priority(file);
    }
}
