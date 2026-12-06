//! segcap-core: platform-neutral heart of segcap.
//!
//! - [`model`]: wire and storage types shared by client and server
//! - [`media`]: encoded samples and track configs
//! - [`codec`]: H.264 SPS / access unit and ADTS helpers
//! - [`events`]: integrity facts about input events files (JSON Lines)
//! - [`fmp4`]: fragmented MP4 writer and parser (salvage + verification)
//! - [`journal`]: SQLite journal of sessions, segments and upload parts
//! - [`segmenter`]: samples in, sealed segment files out
//! - [`recovery`]: repair state after a crash or power loss
//! - [`redaction`]: capture-time privacy rules and how a window is judged by them
//! - [`export`]: package a session as a training dataset (`docs/dataset.md`)
//! - [`actions`]: reduce an export's raw input events to actions
//! - [`episodes`]: cut an export into episodes of continuous work
//! - [`steps`]: the export's Parquet table of actions
//! - [`fsutil`]: hashing and durability helpers
//! - [`instance`]: single-instance lock for a data directory
//! - [`sim`]: feeds elementary stream files through the segmenter (simulator, tests)
//!
//! The recorder (`segcap-capture`) feeds samples into a
//! [`segmenter::Segmenter`], which seals segment files and records them in
//! the [`journal::Journal`]; [`recovery`] runs before the next recording
//! and salvages or tombstones what a crash left unsealed. The binary
//! `segcap-sim` runs the same segmenter, journal and recovery from H.264
//! and AAC files on any platform, and exports datasets.

pub mod actions;
pub mod codec;
pub mod episodes;
pub mod events;
pub mod export;
pub mod fmp4;
pub mod fsutil;
pub mod instance;
pub mod journal;
pub mod media;
pub mod model;
pub mod recovery;
pub mod redaction;
pub mod segmenter;
pub mod sim;
pub mod steps;
