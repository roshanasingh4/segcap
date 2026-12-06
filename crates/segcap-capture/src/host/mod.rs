//! What the tray app needs from the machine around a recording, apart from
//! the capture pipeline itself: how much room the data volume has left, and
//! (in the sibling modules) the other facts and services of Windows a
//! recorder that runs for hours has to respect.
//!
//! Each module keeps its decisions in plain functions that are tested on
//! every platform, and its Windows calls in a `win` submodule behind
//! `#[cfg(windows)]`. On other platforms the entry points exist and answer
//! "unknown" or "unsupported", so the app builds and its tests run on
//! Linux CI.

pub mod autostart;
pub mod conditions;
pub mod disk;
pub mod priority;
pub mod proxy;
pub mod session_end;
pub mod window;
