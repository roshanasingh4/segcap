//! Keeping the recorder's own window out of the recording.
//!
//! The recorder window shows the timecode, the segment strip and the
//! settings of the very recording it is part of. Captured, it would put
//! frames into the dataset that show no editing work at all, and a click
//! on "Stop" would be the last thing every session shows. Windows 10
//! version 2004 (build 19041) and later can leave a window out of every
//! capture: `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)`. The
//! window stays visible to the user; in the video the desktop behind it is
//! recorded as if the window were not there. Both capture paths honour it
//! (Windows.Graphics.Capture and Desktop Duplication).
//!
//! On older builds the flag does not exist. The only affinity they know,
//! `WDA_MONITOR`, would paint a black rectangle into the video where the
//! window is, which is worse for a dataset than the window itself, so
//! nothing is set there and the window is recorded like any other. The
//! app says so ([`SelfCapture::Visible`]).
//!
//! The affinity belongs to one top-level window. The tray menu is a
//! popup of its own that the system owns; it is recorded on every build.

use serde::{Deserialize, Serialize};

/// The first Windows build that knows `WDA_EXCLUDEFROMCAPTURE`
/// (Windows 10 version 2004).
pub const EXCLUDE_FROM_CAPTURE_BUILD: u32 = 19041;

/// Whether the recorder window can show up in a recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelfCapture {
    /// The window is left out of every capture.
    Excluded,
    /// This Windows build cannot leave a window out: it is recorded like
    /// any other window while it is open.
    Visible,
    /// The build can, but the call failed: the window is recorded.
    Failed,
    /// Not Windows: nothing is captured here at all.
    Unsupported,
}

/// Whether a Windows build can leave a window out of captures. An
/// unknown build is treated as too old: nothing is claimed that was not
/// seen to work.
pub fn can_exclude(build: Option<u32>) -> bool {
    build.is_some_and(|b| b >= EXCLUDE_FROM_CAPTURE_BUILD)
}

/// What to report for a window after trying to exclude it. `applied` is
/// the result of the call, `None` when it was not made.
pub fn outcome(build: Option<u32>, applied: Option<bool>) -> SelfCapture {
    match (can_exclude(build), applied) {
        (false, _) => SelfCapture::Visible,
        (true, Some(true)) => SelfCapture::Excluded,
        (true, _) => SelfCapture::Failed,
    }
}

/// Leaves the top-level window `hwnd` out of every screen capture, where
/// this Windows can. Call it for each window when it is created, before
/// it is shown. `hwnd` is the raw window handle.
pub fn exclude_from_capture(hwnd: isize) -> SelfCapture {
    imp::exclude_from_capture(hwnd)
}

/// The running Windows build number (19045, 22631, ...). `None` on other
/// platforms or when the system does not say.
pub fn windows_build() -> Option<u32> {
    imp::windows_build()
}

#[cfg(windows)]
mod imp {
    use super::{can_exclude, outcome, SelfCapture};
    use windows::Wdk::System::SystemServices::RtlGetVersion;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE,
    };

    pub fn windows_build() -> Option<u32> {
        let mut v = OSVERSIONINFOW {
            dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32,
            ..Default::default()
        };
        // SAFETY: `v` is a properly sized OSVERSIONINFOW that the call
        // fills in. RtlGetVersion is not subject to the manifest based
        // version lie of GetVersionEx.
        let status = unsafe { RtlGetVersion(&mut v) };
        status.is_ok().then_some(v.dwBuildNumber)
    }

    pub fn exclude_from_capture(hwnd: isize) -> SelfCapture {
        let build = windows_build();
        if !can_exclude(build) {
            return outcome(build, None);
        }
        // SAFETY: the affinity of a window handle that is not (or no
        // longer) a window of this process is refused with an error.
        let applied = unsafe {
            SetWindowDisplayAffinity(HWND(hwnd as *mut core::ffi::c_void), WDA_EXCLUDEFROMCAPTURE)
        };
        if let Err(e) = &applied {
            tracing::warn!(error = %e, "SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) failed; the recorder window can appear in recordings");
        }
        outcome(build, Some(applied.is_ok()))
    }
}

#[cfg(not(windows))]
mod imp {
    use super::SelfCapture;

    pub fn windows_build() -> Option<u32> {
        None
    }

    pub fn exclude_from_capture(_hwnd: isize) -> SelfCapture {
        SelfCapture::Unsupported
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusion_starts_with_windows_10_2004() {
        // 1903, 1909: no flag.
        assert!(!can_exclude(Some(18362)));
        assert!(!can_exclude(Some(18363)));
        // 2004 and everything after, Windows 11 included.
        assert!(can_exclude(Some(19041)));
        assert!(can_exclude(Some(19045)));
        assert!(can_exclude(Some(22631)));
        assert!(can_exclude(Some(26100)));
        assert!(!can_exclude(None));
    }

    #[test]
    fn the_outcome_never_claims_more_than_was_done() {
        assert_eq!(outcome(Some(22631), Some(true)), SelfCapture::Excluded);
        assert_eq!(outcome(Some(22631), Some(false)), SelfCapture::Failed);
        assert_eq!(outcome(Some(22631), None), SelfCapture::Failed);
        // An old build is told apart from a failure: there the fallback
        // is by design.
        assert_eq!(outcome(Some(18363), None), SelfCapture::Visible);
        assert_eq!(outcome(Some(18363), Some(true)), SelfCapture::Visible);
        assert_eq!(outcome(None, Some(true)), SelfCapture::Visible);
        assert_eq!(
            serde_json::to_string(&SelfCapture::Excluded).unwrap(),
            "\"excluded\""
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn other_platforms_say_unsupported() {
        assert_eq!(exclude_from_capture(0), SelfCapture::Unsupported);
        assert_eq!(windows_build(), None);
    }
}
