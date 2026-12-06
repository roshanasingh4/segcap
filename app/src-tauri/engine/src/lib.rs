//! The engine behind the segcap tray app: everything except the window and
//! the tray. The app crate (`segcap-app`) turns these calls into Tauri
//! commands and events.
//!
//! * [`applog`]: the app's log file.
//! * [`engine`]: the [`engine::Engine`] trait the UI talks to, the types it
//!   exchanges, and the simulated engine.
//! * [`real`]: the production engine (capture, journal, recovery, uploads).
//! * [`store`]: settings, the enrollment record and the device token.
//! * [`binding`]: which server a data folder's recordings belong to.
//! * [`disk`]: the free space floor and the backlog quota.
//! * [`host`]: the facts about the machine the engine acts on.
//! * [`intent`]: whether a recording was meant to be running, across launches.
//! * [`restart`]: when a recording that was interrupted starts again.
//! * [`session_end`]: sealing when Windows ends the session.
//! * [`shell`]: pure helpers for the tray and for quitting.
//! * [`uploads`]: why uploads wait, as the status says it.
//! * [`update`]: update decisions (channel, downgrade refusal, staged
//!   rollout, halt, schedule) and the update state the window shows.
//! * [`update_sig`]: the bundle signature check the release pipeline runs.

pub mod applog;
pub mod binding;
pub mod disk;
pub mod engine;
pub mod host;
pub mod intent;
pub mod real;
pub mod restart;
pub mod session_end;
pub mod shell;
pub mod store;
pub mod update;
pub mod update_sig;
pub mod uploads;
