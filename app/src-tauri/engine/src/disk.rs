//! When the disk says stop: a floor of free space on the data volume and a
//! quota for the segments that have not reached the server yet.
//!
//! A recorder that runs for hours must not be the program that fills the
//! disk of an editing workstation, and must not find out that the disk is
//! full from a failed write in the middle of a segment. So the engine
//! looks at two numbers every couple of seconds while it records:
//!
//! - the free space of the volume that holds the data folder, against a
//!   floor ([`StorageSettings::min_free_gb`]);
//! - the size of the backlog (sealed segments the server has not verified
//!   yet), against a quota ([`StorageSettings::backlog_quota_gb`]).
//!
//! When either is crossed the recording is stopped the way a user's stop
//! stops it: the open segment is sealed, nothing is deleted. The reason is
//! typed ([`DiskBlock`]) and the recording is held, not ended: it starts
//! again, in a new session, once there is room again. "Room again" asks
//! for a little more than "not over the line" ([`DiskLimits::clear`]), so
//! a disk that hovers at the floor does not start and stop the recorder
//! every few seconds.
//!
//! Everything here is arithmetic on numbers the engine supplies.

use serde::{Deserialize, Serialize};

const GIB: u64 = 1 << 30;

/// Smallest floor that can be set: below this Windows itself is in
/// trouble on a system volume.
pub const MIN_FREE_GB_RANGE: std::ops::RangeInclusive<u32> = 1..=1024;
/// Largest quota that can be set. Zero means no quota.
pub const BACKLOG_QUOTA_GB_MAX: u32 = 16 * 1024;

/// The storage part of the settings file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageSettings {
    /// Recording stops while the data volume has less than this many
    /// gibibytes free.
    pub min_free_gb: u32,
    /// Recording stops while segments that have not been verified by the
    /// server take more than this many gibibytes. Zero: no quota (the
    /// floor still applies).
    pub backlog_quota_gb: u32,
}

impl Default for StorageSettings {
    fn default() -> Self {
        Self {
            // Room for Windows, a render cache and a page file to breathe.
            min_free_gb: 5,
            // About three hours of 4K60 at 35 Mbit/s kept on this PC.
            backlog_quota_gb: 50,
        }
    }
}

impl StorageSettings {
    /// Why these settings cannot be used, in the words of the settings
    /// window.
    pub fn validate(&self) -> Result<(), String> {
        if !MIN_FREE_GB_RANGE.contains(&self.min_free_gb) {
            return Err(format!(
                "Free space to keep must be between {} and {} GB.",
                MIN_FREE_GB_RANGE.start(),
                MIN_FREE_GB_RANGE.end()
            ));
        }
        if self.backlog_quota_gb > BACKLOG_QUOTA_GB_MAX {
            return Err(format!(
                "The backlog limit must be at most {BACKLOG_QUOTA_GB_MAX} GB, or 0 for no limit."
            ));
        }
        Ok(())
    }

    pub fn limits(&self) -> DiskLimits {
        DiskLimits {
            floor_bytes: u64::from(self.min_free_gb) * GIB,
            quota_bytes: (self.backlog_quota_gb > 0)
                .then(|| u64::from(self.backlog_quota_gb) * GIB),
        }
    }
}

/// The two lines, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskLimits {
    pub floor_bytes: u64,
    /// `None`: no quota.
    pub quota_bytes: Option<u64>,
}

/// What the disk looks like right now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiskFacts {
    /// Free space of the data volume. `None`: the volume does not say.
    /// Nothing is ever stopped for an unknown number; a disk that is
    /// really full then ends the recording through its write error.
    pub free_bytes: Option<u64>,
    /// Bytes of sealed segments the server has not verified.
    pub backlog_bytes: u64,
}

/// Why the disk keeps the recorder from recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskBlock {
    /// The data volume is under the floor.
    DiskLow,
    /// The backlog is over the quota.
    BacklogFull,
}

impl DiskBlock {
    /// Stable code, used for the `error` event and the status.
    pub fn code(self) -> &'static str {
        match self {
            Self::DiskLow => "disk_low",
            Self::BacklogFull => "backlog_full",
        }
    }

    /// The reason a new session gives for continuing an earlier one, in
    /// its `session_continues` event.
    pub fn continue_reason(self) -> &'static str {
        match self {
            Self::DiskLow => "disk_space",
            Self::BacklogFull => "backlog_quota",
        }
    }

    /// The short label shown while the recording is held.
    pub fn waiting_label(self) -> &'static str {
        match self {
            Self::DiskLow => "Waiting for free disk space",
            Self::BacklogFull => "Waiting for the backlog to upload",
        }
    }

    /// Said once in the new session's status when recording continued.
    pub fn resumed_notice(self) -> &'static str {
        match self {
            Self::DiskLow => "Recording continued in a new session after disk space was freed.",
            Self::BacklogFull => {
                "Recording continued in a new session after the backlog went down."
            }
        }
    }
}

/// How much more than the bare line "there is room again" asks for.
fn floor_margin(floor: u64) -> u64 {
    (floor / 4).max(GIB)
}

impl DiskLimits {
    /// Whether recording has to stop (or may not start) with these facts.
    /// The floor is looked at first: a full disk is the more urgent of the
    /// two and the one the user can do something about at once.
    pub fn verdict(&self, facts: DiskFacts) -> Option<DiskBlock> {
        if facts.free_bytes.is_some_and(|free| free < self.floor_bytes) {
            return Some(DiskBlock::DiskLow);
        }
        if self
            .quota_bytes
            .is_some_and(|quota| facts.backlog_bytes > quota)
        {
            return Some(DiskBlock::BacklogFull);
        }
        None
    }

    /// Whether a recording that was held may start again: no line is
    /// crossed, and there is room to spare. A quarter of the floor (at
    /// least 1 GiB) above the floor, and a tenth of the quota under the
    /// quota. A free space reading that is unknown does not hold anything.
    pub fn clear(&self, facts: DiskFacts) -> bool {
        let space = facts
            .free_bytes
            .is_none_or(|free| free >= self.floor_bytes + floor_margin(self.floor_bytes));
        let backlog = self
            .quota_bytes
            .is_none_or(|quota| facts.backlog_bytes <= quota - quota / 10);
        space && backlog
    }
}

fn gb(bytes: u64) -> String {
    let tenths = bytes.saturating_mul(10) / GIB;
    if tenths.is_multiple_of(10) || tenths >= 1000 {
        format!("{} GB", tenths / 10)
    } else {
        format!("{}.{} GB", tenths / 10, tenths % 10)
    }
}

/// One or two sentences for the user: what happened to the recording and
/// what brings it back. `enrolled` decides what can be said about the
/// backlog: without a server nothing ever uploads it.
pub fn message(block: DiskBlock, limits: DiskLimits, facts: DiskFacts, enrolled: bool) -> String {
    match block {
        DiskBlock::DiskLow => format!(
            "Recording is on hold: the disk with the data folder has {} free, less than the {} segcap keeps free. Everything recorded was kept. Recording continues on its own when there is room again, or change the limit in Settings.",
            facts.free_bytes.map_or_else(|| "little space".to_string(), gb),
            gb(limits.floor_bytes),
        ),
        DiskBlock::BacklogFull => {
            let quota = gb(limits.quota_bytes.unwrap_or(0));
            let held = gb(facts.backlog_bytes);
            if enrolled {
                format!(
                    "Recording is on hold: {held} of recordings wait to be uploaded, more than the limit of {quota}. Everything recorded was kept. Recording continues on its own when uploads have caught up, or raise the limit in Settings."
                )
            } else {
                format!(
                    "Recording is on hold: {held} of recordings are kept on this PC, more than the limit of {quota}. Everything recorded was kept. Connect a server so they can be uploaded, or raise the limit in Settings."
                )
            }
        }
    }
}

/// What a start that the disk refuses is told.
pub fn refusal(block: DiskBlock, limits: DiskLimits, facts: DiskFacts, enrolled: bool) -> String {
    match block {
        DiskBlock::DiskLow => format!(
            "Recording cannot start: the disk with the data folder has {} free, less than the {} segcap keeps free. Free some space, or change the limit in Settings.",
            facts.free_bytes.map_or_else(|| "little space".to_string(), gb),
            gb(limits.floor_bytes),
        ),
        DiskBlock::BacklogFull => format!(
            "Recording cannot start: {} of recordings {}, more than the limit of {}. {}",
            gb(facts.backlog_bytes),
            if enrolled { "wait to be uploaded" } else { "are kept on this PC" },
            gb(limits.quota_bytes.unwrap_or(0)),
            if enrolled {
                "Wait for uploads to catch up, or raise the limit in Settings."
            } else {
                "Connect a server so they can be uploaded, or raise the limit in Settings."
            },
        ),
    }
}

/// The storage part of the status: the two numbers, the two lines, and
/// whether one is crossed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageStatus {
    /// Free space of the data volume; `null` when it is not known.
    pub free_bytes: Option<u64>,
    /// The floor from the settings, in bytes.
    pub min_free_bytes: u64,
    /// The backlog quota from the settings, in bytes; `null` for none.
    pub backlog_quota_bytes: Option<u64>,
    /// Set while the disk holds a recording back or would refuse a start.
    pub blocked: Option<DiskBlock>,
    /// The sentence that goes with `blocked`.
    pub message: Option<String>,
}

impl StorageStatus {
    /// The limits of `settings`, with nothing known about the disk yet.
    pub fn of(settings: &StorageSettings) -> Self {
        let limits = settings.limits();
        Self {
            free_bytes: None,
            min_free_bytes: limits.floor_bytes,
            backlog_quota_bytes: limits.quota_bytes,
            blocked: None,
            message: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(floor_gb: u64, quota_gb: Option<u64>) -> DiskLimits {
        DiskLimits {
            floor_bytes: floor_gb * GIB,
            quota_bytes: quota_gb.map(|q| q * GIB),
        }
    }

    fn facts(free_gb_tenths: Option<u64>, backlog_gb_tenths: u64) -> DiskFacts {
        DiskFacts {
            free_bytes: free_gb_tenths.map(|t| t * GIB / 10),
            backlog_bytes: backlog_gb_tenths * GIB / 10,
        }
    }

    #[test]
    fn the_defaults_are_valid_and_leave_room() {
        let s = StorageSettings::default();
        s.validate().unwrap();
        let l = s.limits();
        assert_eq!(l.floor_bytes, 5 * GIB);
        assert_eq!(l.quota_bytes, Some(50 * GIB));
    }

    #[test]
    fn settings_outside_their_range_are_refused() {
        let ok = StorageSettings::default();
        for bad in [
            StorageSettings {
                min_free_gb: 0,
                ..ok.clone()
            },
            StorageSettings {
                min_free_gb: 1025,
                ..ok.clone()
            },
            StorageSettings {
                backlog_quota_gb: BACKLOG_QUOTA_GB_MAX + 1,
                ..ok.clone()
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
        // Zero is "no quota", not "no backlog allowed".
        let none = StorageSettings {
            backlog_quota_gb: 0,
            ..ok
        };
        none.validate().unwrap();
        assert_eq!(none.limits().quota_bytes, None);
    }

    #[test]
    fn recording_stops_under_the_floor_and_not_at_it() {
        let l = limits(5, None);
        assert_eq!(l.verdict(facts(Some(49), 0)), Some(DiskBlock::DiskLow));
        assert_eq!(l.verdict(facts(Some(50), 0)), None);
        assert_eq!(l.verdict(facts(Some(500), 0)), None);
    }

    #[test]
    fn recording_stops_over_the_quota_and_not_at_it() {
        let l = limits(5, Some(50));
        assert_eq!(l.verdict(facts(Some(500), 500)), None);
        assert_eq!(
            l.verdict(facts(Some(500), 501)),
            Some(DiskBlock::BacklogFull)
        );
        // Without a quota the backlog may grow until the floor says stop.
        assert_eq!(limits(5, None).verdict(facts(Some(500), 100_000)), None);
    }

    #[test]
    fn a_full_disk_is_named_before_a_full_backlog() {
        let l = limits(5, Some(50));
        assert_eq!(l.verdict(facts(Some(10), 900)), Some(DiskBlock::DiskLow));
    }

    #[test]
    fn nothing_is_stopped_for_free_space_that_is_not_known() {
        let l = limits(5, Some(50));
        assert_eq!(l.verdict(facts(None, 0)), None);
        assert!(l.clear(facts(None, 0)));
        // The quota does not depend on the volume answering.
        assert_eq!(l.verdict(facts(None, 501)), Some(DiskBlock::BacklogFull));
    }

    #[test]
    fn room_again_asks_for_more_than_the_bare_line() {
        let l = limits(5, Some(50));
        // At the floor nothing has to stop, but a held recording waits
        // for a quarter more.
        assert_eq!(l.verdict(facts(Some(50), 0)), None);
        assert!(!l.clear(facts(Some(50), 0)));
        assert!(!l.clear(facts(Some(62), 0)));
        assert!(l.clear(facts(Some(63), 0)));
        // A small floor still wants a whole gibibyte of margin.
        let small = limits(1, None);
        assert!(!small.clear(facts(Some(19), 0)));
        assert!(small.clear(facts(Some(20), 0)));
        // The backlog has to be a tenth under the quota.
        assert!(!l.clear(facts(Some(500), 460)));
        assert!(l.clear(facts(Some(500), 450)));
    }

    #[test]
    fn whatever_is_clear_is_never_blocked() {
        // The resume condition implies the run condition, for any numbers:
        // a recording that was let go again is not stopped by the same
        // reading.
        for floor in [1, 5, 40] {
            for quota in [None, Some(1), Some(50)] {
                let l = limits(floor, quota);
                for free in (0..1200).step_by(7).map(Some).chain([None]) {
                    for backlog in (0..700).step_by(9) {
                        let f = facts(free, backlog);
                        if l.clear(f) {
                            assert_eq!(l.verdict(f), None, "{l:?} {f:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn the_messages_say_what_was_kept_and_what_brings_recording_back() {
        let l = limits(5, Some(50));
        let low = message(DiskBlock::DiskLow, l, facts(Some(35), 0), true);
        assert!(low.contains("3.5 GB free"), "{low}");
        assert!(low.contains("less than the 5 GB"), "{low}");
        assert!(low.contains("Everything recorded was kept"), "{low}");
        let full = message(DiskBlock::BacklogFull, l, facts(Some(500), 515), true);
        assert!(
            full.contains("51.5 GB of recordings wait to be uploaded"),
            "{full}"
        );
        assert!(full.contains("limit of 50 GB"), "{full}");
        // Without a server nothing is said to upload.
        let local = message(DiskBlock::BacklogFull, l, facts(Some(500), 515), false);
        assert!(
            local.contains("kept on this PC") && !local.contains("uploads have"),
            "{local}"
        );
        let refused = refusal(DiskBlock::DiskLow, l, facts(Some(35), 0), false);
        assert!(refused.starts_with("Recording cannot start"), "{refused}");
        // No dashes of the long kinds in anything shown.
        for text in [low, full, local, refused] {
            assert!(!text.contains('\u{2014}') && !text.contains('\u{2013}'));
        }
    }

    #[test]
    fn codes_are_stable() {
        assert_eq!(DiskBlock::DiskLow.code(), "disk_low");
        assert_eq!(DiskBlock::BacklogFull.code(), "backlog_full");
        assert_eq!(
            serde_json::to_string(&DiskBlock::BacklogFull).unwrap(),
            "\"backlog_full\""
        );
        // An old settings file without the storage part gets the defaults.
        let s: StorageSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(s, StorageSettings::default());
    }
}
