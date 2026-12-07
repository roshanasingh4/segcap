//! The app's own log file: what the recorder and the engine report about
//! themselves, kept on disk so that a problem seen once can be looked at
//! afterwards.
//!
//! Where: `logs\segcap.log` in the data folder (by default
//! `%LOCALAPPDATA%\segcap-data\logs\segcap.log`), with up to
//! [`KEEP_FILES`]` - 1` older files next to it (`segcap.1.log` is the
//! newest of them). A file is rotated before the next line would take it
//! past [`MAX_FILE_BYTES`]. Whatever fails on the way (a file another
//! program holds open cannot be renamed), the folder never holds more than
//! [`KEEP_FILES`] log files, each of at most [`MAX_FILE_BYTES`]: see
//! [`RotatingFile`].
//!
//! What: the `tracing` events of segcap's own code at level INFO and above
//! (the recorder `segcap_capture`, the journal and recovery `segcap_core`,
//! the uploader and the engine), and of the libraries the app is built on
//! (the window toolkit, HTTP) at WARN and above. `SEGCAP_LOG` takes a
//! filter such as `debug` or `info,segcap_capture=debug` instead. That is
//! the capture method and encoder chosen, every segment sealed, every gap
//! in the video and its cause, every redaction that starts and ends
//! (reason, scope and, for `unknown_app`, why the window could not be
//! judged), errors, panics, and the start and stop of each recording.
//!
//! What never: keys, characters or text typed, window titles, program
//! names of the windows in front, pointer positions, audio device names,
//! tokens, the user's name. Enforced here, where the lines are written,
//! not left to whoever writes a log call:
//!
//! - Only the fields named in [`ALLOWED_FIELDS`] are written with their
//!   value. Any other field, whatever its name or type, is written as
//!   `[withheld]`.
//! - The message of an event from segcap's own code is fixed text: a test
//!   (`messages_in_the_sources_are_fixed_text`) reads every log call in the
//!   sources and fails on a message with a value formatted into it, and on
//!   a field this file does not know. The message of an event from any
//!   other library is not written at all, since what it holds is not
//!   known.
//! - Paths are written with the user's profile folders as `%USERPROFILE%`,
//!   `%LOCALAPPDATA%` and so on, and any other `\Users\<name>` as
//!   `\Users\[user]` ([`Scrubber`]), in values and messages alike.
//! - A panic is logged with where it happened, not with its message.
//!
//! Logging never waits for the disk: an event becomes a line on the thread
//! that logged it and is handed to a writer thread through a bounded
//! queue. When the queue is full the line is dropped and counted, and the
//! writer says how many were dropped. The input hooks and the capture
//! threads log under the redaction lock; none of them does file I/O. Only
//! [`flush`] waits, at exit and after a panic, and never longer than its
//! timeout.

use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::{FormatTime, SystemTime};
use tracing_subscriber::layer::{Context, Layer};

/// The folder in the data folder that holds the log.
pub const LOG_FOLDER: &str = "logs";
/// The current log file.
pub const LOG_FILE: &str = "segcap.log";
/// A file is rotated before it grows past this.
pub const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// The current file and the older ones kept next to it.
pub const KEEP_FILES: usize = 4;
/// A longer line is cut here (an error chain that quotes a whole file
/// would otherwise fill the log).
pub const MAX_LINE_CHARS: usize = 4000;
/// Lines waiting for the writer thread. Far more than the recorder logs
/// in a second; a disk that stalls for longer loses lines, not time.
pub const QUEUE_LINES: usize = 4096;
/// The environment variable that replaces the default filter.
pub const FILTER_ENV: &str = "SEGCAP_LOG";
/// The default filter: segcap's own crates at INFO, everything else at
/// WARN.
pub const DEFAULT_FILTER: &str = "warn,segcap=info";

/// What is written in place of a withheld value.
pub const WITHHELD: &str = "[withheld]";

/// The fields whose values are written. Every one of them is a number, a
/// state, a reason or a code from segcap itself, a hardware or codec
/// detail, a path (written through the [`Scrubber`]) or an error text
/// (also through it). Sorted, for [`field_allowed`].
///
/// Not here, and so always withheld, among others: `app`, `exe`,
/// `title`, `window_title`, `key`, `vk`, `typed`, `device`, `token`,
/// `panic`.
pub const ALLOWED_FIELDS: &[&str] = &[
    "adapter",
    "adapter_vendor",
    "after_segment",
    "allow_only",
    "answered",
    "app_id_us",
    "asc",
    "asked",
    "asynchronous",
    "at",
    "attempt",
    "attempts",
    "audio",
    "audio_ahead",
    "behind_ms",
    "bitrate",
    "blocked_ms",
    "blocklist_rules",
    "by",
    "candidates",
    "capture_age_hns",
    "capture_method",
    "capture_titles",
    "captured",
    "cause",
    "channels",
    "coalesce_ms",
    "code",
    "colour",
    "converter",
    "cpu",
    "cursor",
    "cursor_in_video",
    "data_dir",
    "delay",
    "detail",
    "dir",
    "discontinuity",
    "dropped",
    "dropped_frames",
    "dropped_lines",
    "dts",
    "duplicated",
    "duration_ms",
    "enabled",
    "encoded",
    "encoder",
    "endpoint",
    "err",
    "error",
    "event",
    "event_id",
    "events",
    "events_now",
    "failures",
    "feature_level",
    "first_bytes",
    "first_frame_ms",
    "first_output_time_hns",
    "focus_poll_ms",
    "foreground_elevated",
    "fps",
    "frames",
    "frames_looked_up",
    "freed",
    "from",
    "hardware",
    "has_app_id",
    "height",
    "held_ms",
    "hresult",
    "id",
    "index",
    "input",
    "input_events",
    "input_logging",
    "input_type",
    "keyframe",
    "kind",
    "last",
    "last_video",
    "lasted_ms",
    "level_idc",
    "local_events",
    "lock_notifications",
    "locked",
    "log",
    "lost",
    "luid",
    "manifest_us",
    "manifests_read",
    "mft_provides_samples",
    "min_update_interval_ms",
    "missed_slots",
    "monitor",
    "monitor_id",
    "monitor_rect",
    "monitors",
    "named",
    "native",
    "notice",
    "offset",
    "omitted",
    "os",
    "out_of_order",
    "output",
    "output_type",
    "overflow",
    "packages",
    "packages_us",
    "part",
    "path",
    "peak_constrained_vbr",
    "pps",
    "primary",
    "priming_frames_dropped",
    "priority",
    "problem",
    "profile",
    "profile_idc",
    "pts",
    "rate",
    "read_ahead",
    "reason",
    "recent_recoveries",
    "rect",
    "restartable",
    "retry",
    "rotation_degrees",
    "salvaged",
    "sample",
    "samples",
    "scope",
    "sealed_bytes",
    "sealed_events",
    "sealed_size",
    "segments",
    "server_events_sha256",
    "server_events_size",
    "server_state",
    "session",
    "size",
    "size_bytes",
    "skipped",
    "slept_ms",
    "software",
    "source",
    "sps",
    "start_hns",
    "state",
    "suppressed",
    "system_memory",
    "t_ms",
    "thread",
    "timeout_s",
    "to",
    "took_ms",
    "took_us",
    "total",
    "track",
    "unnamed",
    "vendor",
    "verdict",
    "version",
    "video_device",
    "wait",
    "what",
    "why",
    "width",
    "windows",
    "written",
];

/// Whether the value of a field with this name is written. Exact names
/// only: anything else is withheld.
pub fn field_allowed(name: &str) -> bool {
    ALLOWED_FIELDS.binary_search(&name).is_ok()
}

/// Rewrites the user's name out of text: the values of the profile
/// folders become `%USERPROFILE%`, `%LOCALAPPDATA%`, ..., and the folder
/// after any other `\Users\` or `/home/` becomes `[user]`.
#[derive(Debug, Clone, Default)]
pub struct Scrubber {
    /// Folder and what is written for it, longest first.
    known: Vec<(String, String)>,
}

/// Where a match of a known folder may end: the end of the text or a
/// character that cannot continue a folder name.
fn ends_name(rest: &str) -> bool {
    rest.chars()
        .next()
        .is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '-' || c == '.'))
}

impl Scrubber {
    /// The folders, each with what is written for it.
    pub fn new(known: impl IntoIterator<Item = (String, String)>) -> Self {
        let mut known: Vec<(String, String)> = known
            .into_iter()
            .map(|(v, n)| (v.trim_end_matches(['\\', '/']).to_string(), n))
            .filter(|(v, _)| v.len() >= 3)
            .collect();
        known.sort_by_key(|k| std::cmp::Reverse(k.0.len()));
        Self { known }
    }

    /// The profile folders of the user running the app.
    pub fn from_env() -> Self {
        Self::new(
            [
                "LOCALAPPDATA",
                "APPDATA",
                "TEMP",
                "TMP",
                "USERPROFILE",
                "HOME",
            ]
            .into_iter()
            .filter_map(|name| {
                let v = std::env::var(name).ok()?;
                Some((v, format!("%{name}%")))
            }),
        )
    }

    pub fn scrub(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut i = 0;
        'outer: while i < text.len() {
            let rest = &text[i..];
            for (value, name) in &self.known {
                let n = value.len();
                if rest.len() >= n
                    && rest.is_char_boundary(n)
                    && rest.as_bytes()[..n].eq_ignore_ascii_case(value.as_bytes())
                    && ends_name(&rest[n..])
                {
                    out.push_str(name);
                    i += n;
                    continue 'outer;
                }
            }
            let c = rest.chars().next().expect("not at the end");
            out.push(c);
            i += c.len_utf8();
        }
        scrub_user_folders(&out)
    }
}

/// The folder after `\Users\`, `/Users/` or `/home/` (any case, also with
/// doubled backslashes as in escaped text) becomes `[user]`, up to the next
/// separator or quote: a name with spaces in it goes as a whole, and so
/// may some text after it.
fn scrub_user_folders(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let hit = ["\\users\\", "/users/", "/home/"]
            .iter()
            .find(|m| lower[i..].starts_with(*m));
        let Some(marker) = hit else {
            let c = text[i..].chars().next().expect("not at the end");
            out.push(c);
            i += c.len_utf8();
            continue;
        };
        out.push_str(&text[i..i + marker.len()]);
        i += marker.len();
        // `C:\\Users\\name` in escaped text.
        while text[i..].starts_with('\\') {
            out.push('\\');
            i += 1;
        }
        let end = text[i..]
            .find(['\\', '/', '"', '\'', '`', '\n'])
            .map_or(text.len(), |e| i + e);
        let name = &text[i..end];
        if name.is_empty() || name == "[user]" || name.starts_with('%') {
            out.push_str(name);
        } else {
            out.push_str("[user]");
        }
        i = end;
    }
    out
}

/// The log file of a data folder.
pub fn log_path(data_dir: &Path) -> PathBuf {
    data_dir.join(LOG_FOLDER).join(LOG_FILE)
}

/// The `n`th older file next to `current` (`segcap.1.log`, ...).
fn older(current: &Path, n: usize) -> PathBuf {
    let stem = current
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "segcap".into());
    current.with_file_name(format!("{stem}.{n}.log"))
}

/// Where the current file is moved first when it is rotated.
fn rotating(current: &Path) -> PathBuf {
    let stem = current
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "segcap".into());
    current.with_file_name(format!("{stem}.rotating.log"))
}

/// A file operation of [`RotatingFile`], for tests that make one fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOp {
    Rename,
    Remove,
    Truncate,
    Open,
}

/// Says whether an operation on a path fails (tests only).
type Faults = Box<dyn FnMut(FileOp, &Path) -> bool + Send>;

/// A log file that is rotated by size. Lines are written whole, one
/// `write` each, and never split across two files.
///
/// Rotation moves the current file aside first (`segcap.rotating.log`);
/// only when that worked are the older files moved up, the oldest one
/// replaced, and the moved file becomes `segcap.1.log`. When the current
/// file cannot be moved (another program holds it open without letting
/// it be renamed) it is emptied instead and the older files stay as they
/// are. When it cannot be emptied either, or a moved file is left over
/// that cannot be removed, nothing more is written: the log is off until
/// the app starts again. Either way there are never more than `keep`
/// files, and each is at most `max_bytes`.
pub struct RotatingFile {
    path: PathBuf,
    max_bytes: u64,
    keep: usize,
    file: Option<File>,
    len: u64,
    /// Nothing more is written (see above).
    off: bool,
    faults: Option<Faults>,
}

impl RotatingFile {
    /// Opens (or creates) `path` for appending, creating its folder.
    pub fn open(path: &Path, max_bytes: u64, keep: usize) -> std::io::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut f = Self {
            path: path.to_path_buf(),
            max_bytes: max_bytes.max(2),
            keep: keep.max(1),
            file: None,
            len: 0,
            off: false,
            faults: None,
        };
        f.reopen()?;
        // A file left from a rotation that did not finish: it is the
        // newest of the older files.
        let left = rotating(path);
        if left.exists() && !f.finish_rotation(&left) {
            f.file = None;
            f.off = true;
        }
        Ok(f)
    }

    fn fails(&mut self, op: FileOp, path: &Path) -> bool {
        self.faults.as_mut().is_some_and(|f| f(op, path))
    }

    fn injected() -> std::io::Error {
        std::io::Error::other("failure injected by a test")
    }

    fn rename(&mut self, from: &Path, to: &Path) -> std::io::Result<()> {
        if self.fails(FileOp::Rename, from) {
            return Err(Self::injected());
        }
        std::fs::rename(from, to)
    }

    fn remove(&mut self, path: &Path) -> std::io::Result<()> {
        if self.fails(FileOp::Remove, path) {
            return Err(Self::injected());
        }
        match std::fs::remove_file(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            r => r,
        }
    }

    fn truncate(&mut self, path: &Path) -> std::io::Result<()> {
        if self.fails(FileOp::Truncate, path) {
            return Err(Self::injected());
        }
        OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(path)
            .map(drop)
    }

    fn reopen(&mut self) -> std::io::Result<()> {
        let path = self.path.clone();
        if self.fails(FileOp::Open, &path) {
            return Err(Self::injected());
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        self.len = file.metadata().map(|m| m.len()).unwrap_or(0);
        self.file = Some(file);
        Ok(())
    }

    /// The moved file `moved` becomes `segcap.1.log`, after the older ones
    /// were moved up (the oldest is replaced). When that cannot be done
    /// it is removed. False when it is still there afterwards.
    fn finish_rotation(&mut self, moved: &Path) -> bool {
        for n in (1..self.keep.saturating_sub(1)).rev() {
            let from = older(&self.path, n);
            if from.exists() {
                // Replaces the next one; when this fails both stay, and
                // `segcap.1.log` is replaced below.
                let _ = self.rename(&from, &older(&self.path, n + 1));
            }
        }
        if self.keep > 1 && self.rename(moved, &older(&self.path, 1)).is_ok() {
            return true;
        }
        self.remove(moved).is_ok()
    }

    /// Makes room for the next line: see the type's text.
    fn rotate(&mut self) {
        self.file = None;
        let moved = rotating(&self.path);
        let path = self.path.clone();
        let done = if moved.exists() && self.remove(&moved).is_err() {
            // A leftover that cannot go takes the place of the current
            // file: no more files may be made.
            false
        } else if self.keep > 1 && self.rename(&path, &moved).is_ok() {
            self.finish_rotation(&moved)
        } else {
            self.truncate(&path).is_ok()
        };
        if !done || self.reopen().is_err() {
            self.file = None;
            self.off = true;
        }
    }

    /// Writes one line (a newline is added), cut to fit one file.
    pub fn write_line(&mut self, line: &str) -> std::io::Result<()> {
        if self.off {
            return Err(std::io::Error::other("the log is off"));
        }
        let mut line = line;
        if line.len() as u64 + 1 > self.max_bytes {
            let mut cut = (self.max_bytes - 1) as usize;
            while !line.is_char_boundary(cut) {
                cut -= 1;
            }
            line = &line[..cut];
        }
        let bytes = line.len() as u64 + 1;
        if self.len > 0 && self.len + bytes > self.max_bytes {
            self.rotate();
            if self.off {
                return Err(std::io::Error::other("the log is off"));
            }
        }
        if self.file.is_none() {
            self.reopen()?;
        }
        let mut buf = String::with_capacity(line.len() + 1);
        buf.push_str(line);
        buf.push('\n');
        let file = self.file.as_mut().expect("opened above");
        file.write_all(buf.as_bytes())?;
        self.len += bytes;
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Makes the file operations given fail (tests).
    pub fn set_faults(&mut self, faults: impl FnMut(FileOp, &Path) -> bool + Send + 'static) {
        self.faults = Some(Box::new(faults));
    }
}

/// Where the writer thread puts lines.
pub trait LineSink: Send + 'static {
    fn write_line(&mut self, line: &str) -> std::io::Result<()>;
}

impl LineSink for RotatingFile {
    fn write_line(&mut self, line: &str) -> std::io::Result<()> {
        RotatingFile::write_line(self, line)
    }
}

/// Collects an event's message and fields, withholding what is not
/// allowed.
struct Line<'a> {
    own: bool,
    scrub: &'a Scrubber,
    message: String,
    fields: String,
}

impl Line<'_> {
    fn push(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            if self.own {
                self.message.push_str(&self.scrub.scrub(value));
            } else {
                self.message.push_str("[message withheld]");
            }
            return;
        }
        let value = if field_allowed(field.name()) {
            self.scrub.scrub(value)
        } else {
            WITHHELD.to_string()
        };
        let quoted = value.is_empty() || value.contains(char::is_whitespace);
        if quoted {
            let _ = write!(self.fields, " {}={:?}", field.name(), value);
        } else {
            let _ = write!(self.fields, " {}={}", field.name(), value);
        }
    }
}

impl Visit for Line<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.push(field, value);
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        // Nothing of a value that is not written is formatted at all.
        if field.name() != "message" && !field_allowed(field.name()) {
            self.push(field, "");
            return;
        }
        let text = if field.name() == "message" {
            format!("{value:?}")
        } else {
            let t = format!("{value:?}");
            // `%x` fields arrive here as their Display text; `?x` strings
            // arrive quoted. Either way one value.
            t.strip_prefix('"')
                .and_then(|t| t.strip_suffix('"'))
                .map(str::to_string)
                .unwrap_or(t)
        };
        self.push(field, &text);
    }
}

/// Whether an event comes from segcap's own code, whose messages are fixed
/// text.
fn own_target(target: &str) -> bool {
    target.starts_with("segcap")
}

/// One log line for an event: time (UTC), level, where from, message and
/// fields, cut at [`MAX_LINE_CHARS`] and kept on one line.
pub fn format_line(
    time: &str,
    level: &Level,
    target: &str,
    event: &Event<'_>,
    scrub: &Scrubber,
) -> String {
    let mut line = Line {
        own: own_target(target),
        scrub,
        message: String::new(),
        fields: String::new(),
    };
    event.record(&mut line);
    let mut out = format!(
        "{time} {level:>5} {target}: {}{}",
        line.message, line.fields
    );
    if out.chars().count() > MAX_LINE_CHARS {
        out = out.chars().take(MAX_LINE_CHARS).collect();
        out.push_str(" [cut]");
    }
    out.replace(['\r', '\n'], " ")
}

fn now() -> String {
    let mut time = String::new();
    let _ = SystemTime.format_time(&mut Writer::new(&mut time));
    time
}

enum Msg {
    Line(String),
    /// Answered once every line before it is written.
    Flush(SyncSender<()>),
}

/// The `tracing` layer that writes the log file through a writer thread.
pub struct AppLog {
    tx: SyncSender<Msg>,
    dropped: Arc<AtomicU64>,
    scrub: Scrubber,
}

/// The writer side of an [`AppLog`].
#[derive(Clone)]
pub struct LogHandle {
    tx: SyncSender<Msg>,
    dropped: Arc<AtomicU64>,
    /// The writer thread, which must never wait for itself.
    writer: Option<std::thread::ThreadId>,
}

impl LogHandle {
    /// Waits up to `timeout` until every line logged before is written,
    /// and never longer: a full queue in front of a stalled disk is waited
    /// for only until then. False when the writer did not get there in
    /// time, and at once when called on the writer thread itself (a panic
    /// there).
    pub fn flush(&self, timeout: Duration) -> bool {
        if self.writer == Some(std::thread::current().id()) {
            return false;
        }
        let deadline = Instant::now() + timeout;
        let (done, wait) = sync_channel(1);
        let mut msg = Msg::Flush(done);
        loop {
            match self.tx.try_send(msg) {
                Ok(()) => break,
                Err(TrySendError::Disconnected(_)) => return false,
                Err(TrySendError::Full(m)) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return false;
                    }
                    msg = m;
                    std::thread::sleep(left.min(Duration::from_millis(5)));
                }
            }
        }
        wait.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .is_ok()
    }

    /// Lines dropped because the queue was full, and not reported yet.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Relaxed)
    }
}

fn run_writer(mut sink: impl LineSink, rx: Receiver<Msg>, dropped: Arc<AtomicU64>) {
    loop {
        let msg = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(m) => Some(m),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        match msg {
            // A log that cannot be written must not take the app down.
            Some(Msg::Line(line)) => {
                let _ = sink.write_line(&line);
            }
            Some(Msg::Flush(done)) => {
                let _ = done.try_send(());
            }
            None => {}
        }
        let lost = dropped.swap(0, Relaxed);
        if lost > 0 {
            let _ = sink.write_line(&format!(
                "{}  WARN segcap_app_engine::applog: log lines were dropped, the log file could not keep up dropped_lines={lost}",
                now()
            ));
        }
    }
}

impl AppLog {
    /// The layer, and a writer thread that puts its lines into `sink`
    /// through a queue of `capacity` lines.
    pub fn start(sink: impl LineSink, capacity: usize, scrub: Scrubber) -> (Self, LogHandle) {
        let (tx, rx) = sync_channel(capacity.max(1));
        let dropped = Arc::new(AtomicU64::new(0));
        let writer_dropped = dropped.clone();
        let spawned = std::thread::Builder::new()
            .name("segcap-log".into())
            .spawn(move || run_writer(sink, rx, writer_dropped));
        let writer = match spawned {
            Ok(h) => Some(h.thread().id()),
            Err(e) => {
                eprintln!("segcap runs without a log file: no writer thread: {e}");
                None
            }
        };
        let handle = LogHandle {
            tx: tx.clone(),
            dropped: dropped.clone(),
            writer,
        };
        (Self { tx, dropped, scrub }, handle)
    }
}

impl<S: Subscriber> Layer<S> for AppLog {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        let line = format_line(&now(), meta.level(), meta.target(), event, &self.scrub);
        match self.tx.try_send(Msg::Line(line)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Relaxed);
            }
            // The writer is gone: nothing to be done.
            Err(TrySendError::Disconnected(_)) => {}
        }
    }
}

/// The filter for the log: `SEGCAP_LOG` if it is set and valid, else
/// [`DEFAULT_FILTER`].
pub fn filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::try_from_env(FILTER_ENV)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(DEFAULT_FILTER))
}

/// The writer of the process's log, once it is set up.
static HANDLE: OnceLock<LogHandle> = OnceLock::new();

/// Starts logging into `logs\segcap.log` under `data_dir` for the rest of
/// the process, and logs panics there too. Returns the file's path. Fails
/// when the file cannot be opened or a logger is installed already; the
/// app then runs without a log file.
pub fn init(data_dir: &Path) -> Result<PathBuf, String> {
    use tracing_subscriber::layer::SubscriberExt;
    let path = log_path(data_dir);
    let scrub = Scrubber::from_env();
    let file = RotatingFile::open(&path, MAX_FILE_BYTES, KEEP_FILES).map_err(|e| {
        format!(
            "the log file {} cannot be opened: {e}",
            scrub.scrub(&path.display().to_string())
        )
    })?;
    let (layer, handle) = AppLog::start(file, QUEUE_LINES, scrub);
    let subscriber = tracing_subscriber::registry().with(filter()).with(layer);
    tracing::subscriber::set_global_default(subscriber)
        .map_err(|e| format!("logging is set up already: {e}"))?;
    let _ = HANDLE.set(handle);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let at = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_default();
        log_panic(&at);
        flush(Duration::from_millis(500));
        previous(info);
    }));
    Ok(path)
}

/// The log line of a panic: where it happened. Its message is not
/// written: it can hold any value.
pub fn log_panic(at: &str) {
    tracing::error!(at = %at, "panic");
}

/// Waits up to `timeout` for the lines logged so far to be written.
pub fn flush(timeout: Duration) -> bool {
    HANDLE.get().is_some_and(|h| h.flush(timeout))
}

/// For the app: the log in the data folder the settings name (read
/// here, before the engine starts, so that what the engine does while it
/// starts is in the log too), falling back to the default data folder when
/// that one cannot be written. A data folder chosen while the app runs
/// gets the log from the next start on. Says in the log which version
/// started. `None` when no log could be opened; the reason went to stderr.
pub fn start_for_app(version: &str) -> Option<PathBuf> {
    let config = crate::store::default_config_dir();
    let (settings, _) = crate::store::load_settings(&config);
    let chosen = crate::real::data_dir_of(&settings.data_dir);
    let default = crate::engine::default_data_dir();
    let result = init(&chosen).or_else(|first| {
        if chosen == default {
            return Err(first);
        }
        init(&default).map_err(|second| format!("{first}; {second}"))
    });
    match result {
        Ok(path) => {
            tracing::info!(
                version,
                os = std::env::consts::OS,
                log = %path.display(),
                "segcap started"
            );
            Some(path)
        }
        Err(e) => {
            eprintln!("segcap runs without a log file: {e}");
            None
        }
    }
}

/// For the app: the last line before the process ends, written before
/// this returns (or after a second at most).
pub fn exiting() {
    tracing::info!("segcap exiting");
    flush(Duration::from_secs(1));
}

#[cfg(test)]
mod tests;
