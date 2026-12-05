//! segcap-core: platform-neutral heart of segcap.
//!
//! - [`model`]: wire and storage types shared by client and server
//! - [`media`]: encoded samples and track configs
//! - [`fmp4`]: fragmented MP4 writer and parser (salvage + verification)
//! - [`journal`]: SQLite journal of sessions, segments and upload parts
//! - [`segmenter`]: samples in, sealed segment files out
//! - [`recovery`]: repair state after a crash or power loss

pub mod fmp4;
pub mod journal;
pub mod media;
pub mod model;
pub mod recovery;
pub mod segmenter;
