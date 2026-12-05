//! The engine behind the segcap tray app: everything except the window and
//! the tray. The app crate (`segcap-app`) turns these calls into Tauri
//! commands and events.
//!
//! * [`engine`]: the [`engine::Engine`] trait the UI talks to, the types it
//!   exchanges, and the simulated engine.
//! * [`real`]: the production engine (capture, journal, recovery, uploads).
//! * [`store`]: settings, the enrollment record and the device token.
//! * [`binding`]: which server a data folder's recordings belong to.
//! * [`shell`]: pure helpers for the tray and for quitting.

pub mod binding;
pub mod engine;
pub mod real;
pub mod shell;
pub mod store;
