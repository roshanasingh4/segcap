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
//! Asking the package service which packages a family has took 1 to 25 ms
//! even with the manifest in memory, the longer times while the system
//! was starting the very application whose frame had come to the front.
//!
//! So the manifests are read before a frame is in front, whenever that can
//! be done:
//!
//! - [`ManifestCache`] keeps what each package's manifest says about each
//!   application, per package full name (which includes the version, so it
//!   never goes stale). A manifest read ahead of time, for a frame that
//!   was shown or for every package registered when the recording starts
//!   ([`ManifestCache::remember_package`]), fills it exactly like a read a
//!   window waits for; only a read made ahead that fails is not
//!   remembered, so that it never holds up the lookup a window waits for.
//! - [`ReadAhead`] keeps track of frames that were shown but not in front
//!   yet: each is looked at until its AppUserModelID is there (for at most
//!   [`READ_AHEAD_WAIT`]), and its package is then read once for that id.
//!
//! - [`FrameAnswers`] keeps what such a lookup named for a frame, for the
//!   AppUserModelID the frame had then, for [`FRAME_ANSWER_FRESH`].
//!
//! The rules are not changed by any of this. The frame in front is named
//! by the same lookup as before (its AppUserModelID, the family's packages
//! registered, the newest package's manifest), made for the same frame
//! with the same AppUserModelID, only up to [`FRAME_ANSWER_FRESH`] earlier.
//! The AppUserModelID is always read again when the frame is in front. A
//! frame that cannot be named is unresolved, as before, and once the
//! application's own window is in the frame its process decides.

use crate::redaction::{choose_package_executable, manifest_applications, manifest_executable};
use std::collections::{HashMap, HashSet};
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
    known: Mutex<Known>,
}

#[derive(Debug, Default)]
struct Known {
    /// By (package full name, application id in lower case).
    answers: HashMap<(String, String), ManifestAnswer>,
    /// Packages whose manifest was read.
    packages: HashSet<String>,
}

impl ManifestCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn known(&self) -> std::sync::MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn get(&self, key: &(String, String)) -> Option<ManifestAnswer> {
        self.known().answers.get(key).cloned()
    }

    fn put(&self, key: (String, String), answer: ManifestAnswer) {
        self.known().answers.insert(key, answer);
    }

    /// Remember what the manifest `xml` of the package `full_name` says
    /// about every application in it (see [`manifest_applications`]), the
    /// same answers [`ManifestCache::executable`] would read from it. An
    /// answer read before is kept; one that failed is replaced.
    pub fn remember_package(&self, full_name: &str, xml: &str) {
        let apps = manifest_applications(xml);
        let mut known = self.known();
        known.packages.insert(full_name.to_string());
        for (id, exe) in apps {
            let key = (full_name.to_string(), id.to_ascii_lowercase());
            if !matches!(known.answers.get(&key), Some(ManifestAnswer::Read(_))) {
                known.answers.insert(key, ManifestAnswer::Read(exe));
            }
        }
    }

    /// Whether the manifest of the package `full_name` was read already.
    pub fn package_known(&self, full_name: &str) -> bool {
        self.known().packages.contains(full_name)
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
                    let exe = xml.as_deref().map(|xml| {
                        self.remember_package(full_name, xml);
                        manifest_executable(xml, app)
                    });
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
/// in front yet. `K` identifies a window (its handle). A frame that is
/// created and then shown is looked up once; one shown again later (the
/// frame host reuses frames) is looked up again, so that what is kept for
/// it in [`FrameAnswers`] is fresh.
#[derive(Debug)]
pub struct ReadAhead<K> {
    /// Frames to look at, and when each was first shown.
    waiting: Vec<(K, Instant)>,
}

impl<K> Default for ReadAhead<K> {
    fn default() -> Self {
        Self {
            waiting: Vec::new(),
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
    /// yet. True when its package is to be read ahead now: it has an id.
    /// A frame without an id is looked at again until [`READ_AHEAD_WAIT`]
    /// after it was shown.
    pub fn looked(&mut self, frame: K, app_id: Option<&str>, now: Instant) -> bool {
        let Some(at) = self.waiting.iter().position(|(k, _)| *k == frame) else {
            return false;
        };
        if app_id.is_none_or(str::is_empty) {
            let since = self.waiting[at].1;
            if now.saturating_duration_since(since) >= READ_AHEAD_WAIT {
                self.waiting.swap_remove(at);
            }
            return false;
        }
        self.waiting.swap_remove(at);
        true
    }
}

/// Whether the package full name
/// (`Name_Version_Architecture_ResourceId_PublisherId`) is that of a
/// resource package (language, scale), which has no applications: its
/// manifest is not worth reading ahead. A name of another form is not.
pub fn is_resource_package(full_name: &str) -> bool {
    let parts: Vec<&str> = full_name.split('_').collect();
    parts.len() == 5 && !parts[3].is_empty()
}

/// A frame's package lookup made ahead of time is used for the frame in
/// front for this long after the packages were queried. The frame host
/// shows a frame some tens of milliseconds before it brings it to the
/// front (50 to 70 ms on a hosted runner); a frame that comes to the front
/// later than this is looked up afresh.
pub const FRAME_ANSWER_FRESH: Duration = Duration::from_secs(2);

/// Frames with an answer kept at most; older answers are dropped first.
const FRAME_ANSWERS_KEPT: usize = 64;

/// The executables that lookups made ahead of time named for frames, each
/// for the AppUserModelID the frame had then. `K` identifies a window (its
/// handle).
///
/// The lookup a window waits for has two parts that can be slow while the
/// system starts an application: asking the package service which
/// packages the family has, and reading their manifests. Made when the
/// frame is shown it is the same lookup, made a moment earlier, before the
/// application's start keeps the package service busy. Only an answer
/// that named an executable is kept, only for the same frame with the
/// same AppUserModelID, and only for [`FRAME_ANSWER_FRESH`].
#[derive(Debug)]
pub struct FrameAnswers<K> {
    answers: HashMap<K, (String, String, Instant)>,
}

impl<K> Default for FrameAnswers<K> {
    fn default() -> Self {
        Self {
            answers: HashMap::new(),
        }
    }
}

impl<K: Copy + Eq + Hash> FrameAnswers<K> {
    pub fn new() -> Self {
        Self::default()
    }

    /// A lookup for `frame` with `app_id`, whose packages were queried at
    /// `at`, named `exe` (or nothing: then nothing is kept for it, and an
    /// older answer for the frame is dropped).
    pub fn put(&mut self, frame: K, app_id: &str, exe: Option<&str>, at: Instant) {
        let Some(exe) = exe.filter(|e| !e.is_empty()) else {
            self.answers.remove(&frame);
            return;
        };
        if self.answers.len() >= FRAME_ANSWERS_KEPT && !self.answers.contains_key(&frame) {
            let oldest = self
                .answers
                .iter()
                .min_by_key(|(_, (_, _, at))| *at)
                .map(|(k, _)| *k);
            if let Some(k) = oldest {
                self.answers.remove(&k);
            }
        }
        self.answers
            .insert(frame, (app_id.to_string(), exe.to_string(), at));
    }

    /// The executable named ahead of time for `frame`, if it was named for
    /// this very `app_id` and not longer than [`FRAME_ANSWER_FRESH`] before
    /// `now`.
    pub fn get(&self, frame: K, app_id: &str, now: Instant) -> Option<String> {
        let (id, exe, at) = self.answers.get(&frame)?;
        (id == app_id && now.saturating_duration_since(*at) < FRAME_ANSWER_FRESH)
            .then(|| exe.clone())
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
        // Created, then shown: one entry.
        ahead.shown(1, t0);
        assert_eq!(ahead.due(), vec![1]);
        assert!(!ahead.looked(1, None, t0 + Duration::from_millis(10)));
        assert!(ahead.is_waiting(), "no id yet: looked at again");
        assert!(ahead.looked(1, Some("Contoso.Notes_8wekyb3d8bbwe!App"), t0));
        assert!(!ahead.is_waiting());
        // Shown again later (a reused frame): looked up again.
        ahead.shown(1, t0);
        assert!(ahead.looked(1, Some("Contoso.Mail_8wekyb3d8bbwe!App"), t0));
        // A frame that was not shown is not read ahead.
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
    fn a_frame_answer_counts_only_for_the_same_frame_and_id_while_fresh() {
        let mut answers = FrameAnswers::new();
        let t0 = Instant::now();
        let notes = "Contoso.Notes_8wekyb3d8bbwe!App";
        let mail = "Contoso.Mail_8wekyb3d8bbwe!App";
        answers.put(1, notes, Some("Notes.exe"), t0);
        assert_eq!(answers.get(1, notes, t0).as_deref(), Some("Notes.exe"));
        let late = t0 + FRAME_ANSWER_FRESH;
        assert_eq!(
            answers
                .get(1, notes, late - Duration::from_millis(1))
                .as_deref(),
            Some("Notes.exe")
        );
        // Too old: looked up afresh.
        assert_eq!(answers.get(1, notes, late), None);
        // The frame shows another application now.
        assert_eq!(answers.get(1, mail, t0), None);
        // Another frame.
        assert_eq!(answers.get(2, notes, t0), None);
        // A lookup that named nothing drops what was there.
        answers.put(1, notes, None, t0);
        assert_eq!(answers.get(1, notes, t0), None);
        answers.put(1, notes, Some(""), t0);
        assert_eq!(answers.get(1, notes, t0), None);
    }

    #[test]
    fn frame_answers_stay_bounded_and_drop_the_oldest() {
        let mut answers = FrameAnswers::new();
        let t0 = Instant::now();
        let id = "Contoso.Notes_8wekyb3d8bbwe!App";
        for frame in 0..(FRAME_ANSWERS_KEPT * 2) {
            answers.put(
                frame,
                id,
                Some("Notes.exe"),
                t0 + Duration::from_millis(frame as u64),
            );
        }
        assert_eq!(answers.answers.len(), FRAME_ANSWERS_KEPT);
        let now = t0 + Duration::from_millis(FRAME_ANSWERS_KEPT as u64 * 2);
        assert_eq!(answers.get(0, id, now), None);
        assert!(answers.get(FRAME_ANSWERS_KEPT * 2 - 1, id, now).is_some());
    }

    #[test]
    fn a_package_read_ahead_answers_every_application_in_it() {
        let cache = ManifestCache::new();
        let xml = "<Package><Applications>\
            <Application Id=\"App\" Executable=\"Notes.exe\"/>\
            <Application Id=\"Sync\" Executable=\"sync\\NotesSync.exe\"/>\
            <Application Id=\"Widget\"/>\
            </Applications></Package>";
        assert!(!cache.package_known(NEW));
        cache.remember_package(NEW, xml);
        assert!(cache.package_known(NEW));
        let pk = packages(&[(NEW, "C:\\new")]);
        for (app, exe) in [
            ("App", Some("Notes.exe")),
            ("sync", Some("NotesSync.exe")),
            ("Widget", None),
        ] {
            let r = cache.executable(&pk, app, ManifestUse::Decide, Instant::now(), |_| {
                panic!("read again although the package was read ahead")
            });
            assert_eq!((r.exe.as_deref(), r.read), (exe, 0), "{app}");
            // The same answer as from the manifest itself.
            assert_eq!(r.exe, manifest_executable(xml, app));
        }
        // An application the manifest does not have is looked for in it.
        let disk = Disk::new(&[("C:\\new", xml.to_string())]);
        let r = cache.executable(&pk, "Other", ManifestUse::Decide, Instant::now(), |f| {
            disk.read(f)
        });
        assert_eq!((r.exe, r.read), (None, 1));
    }

    #[test]
    fn a_lookup_remembers_the_other_applications_of_the_package() {
        let cache = ManifestCache::new();
        let xml = "<Applications><Application Id=\"App\" Executable=\"Notes.exe\"/>\
            <Application Id=\"Sync\" Executable=\"NotesSync.exe\"/></Applications>";
        let disk = Disk::new(&[("C:\\new", xml.to_string())]);
        let pk = packages(&[(NEW, "C:\\new")]);
        let r = cache.executable(&pk, "App", ManifestUse::Decide, Instant::now(), |f| {
            disk.read(f)
        });
        assert_eq!(r.exe.as_deref(), Some("Notes.exe"));
        assert!(cache.package_known(NEW));
        let r = cache.executable(&pk, "Sync", ManifestUse::Decide, Instant::now(), |f| {
            disk.read(f)
        });
        assert_eq!((r.exe.as_deref(), r.read), (Some("NotesSync.exe"), 0));
    }

    #[test]
    fn resource_packages_are_told_apart_by_their_name() {
        assert!(is_resource_package(
            "Contoso.Notes_2.1.0.0_neutral_split.scale-125_8wekyb3d8bbwe"
        ));
        assert!(!is_resource_package(NEW));
        assert!(!is_resource_package("Contoso.Notes_8wekyb3d8bbwe"));
        assert!(!is_resource_package(""));
    }
}
