//! Naming Store applications from their packages: what is kept between
//! lookups and what is read ahead, without any Windows in it.
//!
//! The frame of a Store application is named from its package manifest
//! (see [`crate::redaction::manifest_executable`]) until the application's
//! own window is in it. Until that name is known the frame is not judged
//! and, after [`crate::redaction::NO_FOREGROUND_GRACE`], black. The first
//! lookup in a process pays for loading the shell's property store and the
//! package APIs and for reading the manifest from a cold disk, which on a
//! hosted runner was measured at up to 445 ms: longer than the grace.
//!
//! So the manifests are read before a frame is in front, whenever that can
//! be done:
//!
//! - [`ManifestCache`] keeps what each package's manifest says about each
//!   application, per package full name (which includes the version, so it
//!   never goes stale). A read made ahead of time fills it exactly like a
//!   read a window waits for; only a read made ahead that fails is not
//!   remembered, so that it never holds up the lookup a window waits for.
//! - [`ReadAhead`] keeps track of frames that were shown but not in front
//!   yet: each is looked at until its AppUserModelID is there (for at most
//!   [`READ_AHEAD_WAIT`]), and its package is then read once for that id.
//!
//! None of this decides anything. The window in front is still named only
//! by the lookup made for it, from its own AppUserModelID read at that
//! moment and the family's packages registered at that moment; what was
//! read ahead only makes the manifest part of that lookup a lookup in
//! memory. A frame that cannot be named is unresolved, as before.

use crate::redaction::{choose_package_executable, manifest_executable};
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A package manifest that could not be read for a window waiting for it
/// is not read again for this long (the identify thread looks at a frame
/// every few milliseconds). Meanwhile the window stays unresolved.
pub const MANIFEST_RETRY_AFTER: Duration = Duration::from_secs(5);

/// A frame that was shown without an AppUserModelID is looked at again for
/// this long: the frame host sets the id right after it shows the frame.
pub const READ_AHEAD_WAIT: Duration = Duration::from_secs(2);

/// Frames remembered as read ahead before the list is started afresh. A
/// frame forgotten this way is at worst read ahead once more, from memory.
const READ_AHEAD_REMEMBERED: usize = 256;

/// Who wants a package's manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestUse {
    /// The window in front waits for the answer.
    Decide,
    /// Read before any window needs it. A read that fails is not
    /// remembered, so the window that later needs it reads it itself.
    ReadAhead,
}

/// What the manifest of one package says about one application.
#[derive(Debug, Clone)]
enum ManifestAnswer {
    /// The executable it names, or that it names none (a resource
    /// package, an application hosted by another program). A package
    /// full name includes the version, so this never goes stale: an update
    /// is another package.
    Read(Option<String>),
    /// The manifest could not be read, at this time. Asked again after
    /// [`MANIFEST_RETRY_AFTER`].
    Failed(Instant),
}

/// How one lookup went, for the log.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManifestLookup {
    /// The executable's file name (see [`choose_package_executable`]);
    /// `None` leaves the window unresolved.
    pub exe: Option<String>,
    /// Manifests this lookup had to read (0: all were known already).
    pub read: u32,
    /// Time spent reading and parsing them, in microseconds.
    pub read_us: u64,
}

/// What the manifests of packages say about their applications, kept for
/// the life of the process. Shared by the threads that look applications
/// up; the lock is never held while a manifest is read.
#[derive(Debug, Default)]
pub struct ManifestCache {
    /// By (package full name, application id in lower case).
    known: Mutex<HashMap<(String, String), ManifestAnswer>>,
}

impl ManifestCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn get(&self, key: &(String, String)) -> Option<ManifestAnswer> {
        self.known
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(key)
            .cloned()
    }

    fn put(&self, key: (String, String), answer: ManifestAnswer) {
        self.known
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key, answer);
    }

    /// The executable of the application `app` (the part after `!` of an
    /// AppUserModelID), from the manifests of `packages`, its family's
    /// packages as (full name, install folder). Each manifest is read with
    /// `read` (its folder in, the text of its `AppxManifest.xml` out, or
    /// `None` when it cannot be read) only if this application in that
    /// package was not looked up before. With [`ManifestUse::Decide`] a
    /// manifest that cannot be read is not read again for
    /// [`MANIFEST_RETRY_AFTER`] after `now`, and meanwhile there is no
    /// answer; one that failed recently gives no answer to a read ahead
    /// either. Without every manifest there is no answer: the choice could
    /// be wrong.
    pub fn executable(
        &self,
        packages: &[(String, String)],
        app: &str,
        why: ManifestUse,
        now: Instant,
        mut read: impl FnMut(&str) -> Option<String>,
    ) -> ManifestLookup {
        let app_key = app.to_ascii_lowercase();
        let mut out = ManifestLookup::default();
        let mut answers: Vec<(&str, Option<String>)> = Vec::with_capacity(packages.len());
        for (full_name, folder) in packages {
            let key = (full_name.clone(), app_key.clone());
            let exe = match self.get(&key) {
                Some(ManifestAnswer::Read(exe)) => exe,
                Some(ManifestAnswer::Failed(at))
                    if now.saturating_duration_since(at) < MANIFEST_RETRY_AFTER =>
                {
                    return out;
                }
                _ => {
                    let started = Instant::now();
                    let xml = read(folder);
                    let exe = xml.as_deref().map(|xml| manifest_executable(xml, app));
                    out.read += 1;
                    out.read_us += started.elapsed().as_micros() as u64;
                    match exe {
                        Some(exe) => {
                            self.put(key, ManifestAnswer::Read(exe.clone()));
                            exe
                        }
                        None => {
                            if why == ManifestUse::Decide {
                                self.put(key, ManifestAnswer::Failed(now));
                            }
                            return out;
                        }
                    }
                }
            };
            answers.push((full_name, exe));
        }
        out.exe = choose_package_executable(answers.iter().map(|(n, e)| (*n, e.as_deref())));
        out
    }
}

/// Frames to read the packages of ahead of time: shown, but perhaps not
/// in front yet. `K` identifies a window (its handle).
#[derive(Debug)]
pub struct ReadAhead<K> {
    /// Frames to look at, and when each was first shown.
    waiting: Vec<(K, Instant)>,
    /// The AppUserModelID each frame was read ahead for.
    done: HashMap<K, String>,
}

impl<K> Default for ReadAhead<K> {
    fn default() -> Self {
        Self {
            waiting: Vec::new(),
            done: HashMap::new(),
        }
    }
}

impl<K: Copy + Eq + Hash> ReadAhead<K> {
    pub fn new() -> Self {
        Self::default()
    }

    /// A frame was created or shown at `now`.
    pub fn shown(&mut self, frame: K, now: Instant) {
        if !self.waiting.iter().any(|(k, _)| *k == frame) {
            self.waiting.push((frame, now));
        }
    }

    /// Whether frames are waiting to be looked at.
    pub fn is_waiting(&self) -> bool {
        !self.waiting.is_empty()
    }

    /// The frames to look at now. Each is to be answered with
    /// [`ReadAhead::looked`].
    pub fn due(&self) -> Vec<K> {
        self.waiting.iter().map(|(k, _)| *k).collect()
    }

    /// What a look at `frame` at `now` found: its AppUserModelID, or none
    /// yet. True when its package is to be read ahead now: it has an id
    /// that it was not read ahead for already. A frame without an id is
    /// looked at again until [`READ_AHEAD_WAIT`] after it was shown.
    pub fn looked(&mut self, frame: K, app_id: Option<&str>, now: Instant) -> bool {
        let Some(at) = self.waiting.iter().position(|(k, _)| *k == frame) else {
            return false;
        };
        let Some(id) = app_id.filter(|id| !id.is_empty()) else {
            let since = self.waiting[at].1;
            if now.saturating_duration_since(since) >= READ_AHEAD_WAIT {
                self.waiting.swap_remove(at);
            }
            return false;
        };
        self.waiting.swap_remove(at);
        if self.done.get(&frame).is_some_and(|d| d == id) {
            return false;
        }
        if self.done.len() >= READ_AHEAD_REMEMBERED {
            self.done.clear();
        }
        self.done.insert(frame, id.to_string());
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const NEW: &str = "Contoso.Notes_2.1.0.0_x64__8wekyb3d8bbwe";
    const OLD: &str = "Contoso.Notes_2.0.0.0_x64__8wekyb3d8bbwe";

    fn manifest(exe: &str) -> String {
        format!(
            "<Package><Applications><Application Id=\"App\" Executable=\"{exe}\"/></Applications></Package>"
        )
    }

    fn packages(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(n, f)| (n.to_string(), f.to_string()))
            .collect()
    }

    /// A file system of manifests by folder, counting the reads.
    struct Disk {
        files: RefCell<HashMap<String, String>>,
        reads: RefCell<u32>,
    }

    impl Disk {
        fn new(files: &[(&str, String)]) -> Self {
            Self {
                files: RefCell::new(
                    files
                        .iter()
                        .map(|(f, x)| (f.to_string(), x.clone()))
                        .collect(),
                ),
                reads: RefCell::new(0),
            }
        }

        fn read(&self, folder: &str) -> Option<String> {
            *self.reads.borrow_mut() += 1;
            self.files.borrow().get(folder).cloned()
        }

        fn reads(&self) -> u32 {
            *self.reads.borrow()
        }
    }

    #[test]
    fn a_manifest_is_read_once_per_package_and_application() {
        let cache = ManifestCache::new();
        let disk = Disk::new(&[("C:\\new", manifest("Notes.exe"))]);
        let pk = packages(&[(NEW, "C:\\new")]);
        let now = Instant::now();
        let first = cache.executable(&pk, "App", ManifestUse::Decide, now, |f| disk.read(f));
        assert_eq!(first.exe.as_deref(), Some("Notes.exe"));
        assert_eq!(first.read, 1);
        // The application id is matched without regard to case, like the
        // manifest's.
        let again = cache.executable(&pk, "app", ManifestUse::Decide, now, |f| disk.read(f));
        assert_eq!(again.exe.as_deref(), Some("Notes.exe"));
        assert_eq!(again.read, 0);
        assert_eq!(disk.reads(), 1);
    }

    #[test]
    fn what_was_read_ahead_answers_the_lookup_from_memory() {
        let cache = ManifestCache::new();
        let disk = Disk::new(&[("C:\\new", manifest("Notes.exe"))]);
        let pk = packages(&[(NEW, "C:\\new")]);
        let now = Instant::now();
        let ahead = cache.executable(&pk, "App", ManifestUse::ReadAhead, now, |f| disk.read(f));
        assert_eq!(ahead.exe.as_deref(), Some("Notes.exe"));
        let decided = cache.executable(&pk, "App", ManifestUse::Decide, now, |_| {
            panic!("read again although it was read ahead")
        });
        // The same answer a lookup without the read ahead gives.
        assert_eq!(decided.exe, ahead.exe);
        assert_eq!(decided.read, 0);
    }

    #[test]
    fn an_update_is_read_afresh_and_the_newest_package_decides() {
        let cache = ManifestCache::new();
        let disk = Disk::new(&[
            ("C:\\old", manifest("Notes.exe")),
            ("C:\\new", manifest("NotesApp.exe")),
        ]);
        let now = Instant::now();
        let before = cache.executable(
            &packages(&[(OLD, "C:\\old")]),
            "App",
            ManifestUse::ReadAhead,
            now,
            |f| disk.read(f),
        );
        assert_eq!(before.exe.as_deref(), Some("Notes.exe"));
        // The update is being installed: both are registered.
        let both = cache.executable(
            &packages(&[(OLD, "C:\\old"), (NEW, "C:\\new")]),
            "App",
            ManifestUse::Decide,
            now,
            |f| disk.read(f),
        );
        assert_eq!(both.exe.as_deref(), Some("NotesApp.exe"));
        assert_eq!(both.read, 1, "only the new package's manifest is read");
    }

    #[test]
    fn a_failed_read_for_a_window_waits_before_it_is_read_again() {
        let cache = ManifestCache::new();
        let disk = Disk::new(&[]);
        let pk = packages(&[(NEW, "C:\\new")]);
        let now = Instant::now();
        let failed = cache.executable(&pk, "App", ManifestUse::Decide, now, |f| disk.read(f));
        assert_eq!(failed.exe, None);
        disk.files
            .borrow_mut()
            .insert("C:\\new".into(), manifest("Notes.exe"));
        // Within the wait: not read, no answer, for a window or ahead.
        let soon = now + Duration::from_secs(1);
        for why in [ManifestUse::Decide, ManifestUse::ReadAhead] {
            let r = cache.executable(&pk, "App", why, soon, |f| disk.read(f));
            assert_eq!(r.exe, None);
        }
        assert_eq!(disk.reads(), 1);
        let later = now + MANIFEST_RETRY_AFTER;
        let r = cache.executable(&pk, "App", ManifestUse::Decide, later, |f| disk.read(f));
        assert_eq!(r.exe.as_deref(), Some("Notes.exe"));
    }

    #[test]
    fn a_failed_read_ahead_does_not_hold_up_the_window() {
        let cache = ManifestCache::new();
        let disk = Disk::new(&[]);
        let pk = packages(&[(NEW, "C:\\new")]);
        let now = Instant::now();
        let ahead = cache.executable(&pk, "App", ManifestUse::ReadAhead, now, |f| disk.read(f));
        assert_eq!(ahead.exe, None);
        disk.files
            .borrow_mut()
            .insert("C:\\new".into(), manifest("Notes.exe"));
        let r = cache.executable(&pk, "App", ManifestUse::Decide, now, |f| disk.read(f));
        assert_eq!(r.exe.as_deref(), Some("Notes.exe"));
    }

    #[test]
    fn without_every_manifest_there_is_no_answer() {
        let cache = ManifestCache::new();
        // The newest package's manifest cannot be read: the older one must
        // not decide on its own.
        let disk = Disk::new(&[("C:\\old", manifest("Notes.exe"))]);
        let pk = packages(&[(OLD, "C:\\old"), (NEW, "C:\\new")]);
        for why in [ManifestUse::ReadAhead, ManifestUse::Decide] {
            let r = cache.executable(&pk, "App", why, Instant::now(), |f| disk.read(f));
            assert_eq!(r.exe, None);
        }
        // Packages that disagree at the newest version: no answer either.
        let disk = Disk::new(&[
            ("C:\\a", manifest("Notes.exe")),
            ("C:\\b", manifest("Other.exe")),
        ]);
        let arm = "Contoso.Notes_2.1.0.0_arm64__8wekyb3d8bbwe";
        let pk = packages(&[(NEW, "C:\\a"), (arm, "C:\\b")]);
        let r = cache.executable(&pk, "App", ManifestUse::Decide, Instant::now(), |f| {
            disk.read(f)
        });
        assert_eq!(r.exe, None);
    }

    #[test]
    fn a_package_without_the_application_names_nothing() {
        let cache = ManifestCache::new();
        let disk = Disk::new(&[("C:\\new", manifest("Notes.exe"))]);
        let pk = packages(&[(NEW, "C:\\new")]);
        let r = cache.executable(&pk, "Other", ManifestUse::Decide, Instant::now(), |f| {
            disk.read(f)
        });
        assert_eq!(r.exe, None);
        // Remembered as such: not read again.
        let r = cache.executable(&pk, "Other", ManifestUse::Decide, Instant::now(), |f| {
            disk.read(f)
        });
        assert_eq!((r.exe, r.read), (None, 0));
        assert_eq!(
            cache
                .executable(&[], "App", ManifestUse::Decide, Instant::now(), |_| None)
                .exe,
            None
        );
    }

    #[test]
    fn a_shown_frame_is_read_ahead_once_its_id_is_there() {
        let mut ahead = ReadAhead::new();
        let t0 = Instant::now();
        ahead.shown(1, t0);
        // Shown again (created, then shown): one entry.
        ahead.shown(1, t0);
        assert_eq!(ahead.due(), vec![1]);
        assert!(!ahead.looked(1, None, t0 + Duration::from_millis(10)));
        assert!(ahead.is_waiting(), "no id yet: looked at again");
        assert!(ahead.looked(1, Some("Contoso.Notes_8wekyb3d8bbwe!App"), t0));
        assert!(!ahead.is_waiting());
        // Shown again with the same id: nothing to read.
        ahead.shown(1, t0);
        assert!(!ahead.looked(1, Some("Contoso.Notes_8wekyb3d8bbwe!App"), t0));
        // The frame host reused the frame for another application.
        ahead.shown(1, t0);
        assert!(ahead.looked(1, Some("Contoso.Mail_8wekyb3d8bbwe!App"), t0));
        // A frame that was never shown is not read ahead.
        assert!(!ahead.looked(2, Some("Contoso.Mail_8wekyb3d8bbwe!App"), t0));
    }

    #[test]
    fn a_frame_without_an_id_is_given_up_after_a_while() {
        let mut ahead = ReadAhead::new();
        let t0 = Instant::now();
        ahead.shown(7, t0);
        assert!(!ahead.looked(7, Some(""), t0 + READ_AHEAD_WAIT / 2));
        assert!(ahead.is_waiting());
        assert!(!ahead.looked(7, None, t0 + READ_AHEAD_WAIT));
        assert!(!ahead.is_waiting());
    }

    #[test]
    fn the_list_of_frames_read_ahead_stays_bounded() {
        let mut ahead = ReadAhead::new();
        let t0 = Instant::now();
        for frame in 0..(READ_AHEAD_REMEMBERED * 3) {
            ahead.shown(frame, t0);
            assert!(ahead.looked(frame, Some("Contoso.Notes_8wekyb3d8bbwe!App"), t0));
        }
        assert!(ahead.done.len() <= READ_AHEAD_REMEMBERED);
    }
}
