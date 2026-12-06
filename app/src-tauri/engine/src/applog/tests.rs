use super::*;
use std::sync::Mutex;
use tracing_subscriber::layer::SubscriberExt;

fn test_scrubber() -> Scrubber {
    Scrubber::new([
        (
            r"C:\Users\Anna Example".to_string(),
            "%USERPROFILE%".to_string(),
        ),
        (
            r"C:\Users\Anna Example\AppData\Local".to_string(),
            "%LOCALAPPDATA%".to_string(),
        ),
    ])
}

/// What `f` logs, as the file has it.
fn logged(dir: &Path, f: impl FnOnce()) -> String {
    logged_with(dir, "trace", f)
}

fn logged_with(dir: &Path, filter: &str, f: impl FnOnce()) -> String {
    let file = RotatingFile::open(&log_path(dir), MAX_FILE_BYTES, KEEP_FILES).unwrap();
    let (layer, handle) = AppLog::start(file, QUEUE_LINES, test_scrubber());
    let subscriber = tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new(filter))
        .with(layer);
    tracing::subscriber::with_default(subscriber, f);
    assert!(handle.flush(Duration::from_secs(10)));
    std::fs::read_to_string(log_path(dir)).unwrap()
}

#[test]
fn lines_have_time_level_target_message_and_fields() {
    let dir = tempfile::tempdir().unwrap();
    let text = logged(dir.path(), || {
        tracing::info!(target: "segcap_capture::pipeline", index = 3, reason = "requested", "recorder stopped");
    });
    let line = text.lines().next().unwrap();
    assert!(
        line.contains(" INFO segcap_capture::pipeline: recorder stopped"),
        "{line}"
    );
    assert!(line.ends_with(" index=3 reason=requested"), "{line}");
    // An RFC 3339 time in UTC first.
    assert!(
        line[..20].contains('T') && line.split(' ').next().unwrap().ends_with('Z'),
        "{line}"
    );
}

#[derive(Debug)]
#[allow(dead_code)]
struct Focus {
    title: &'static str,
    exe: &'static str,
}

/// Only the fields on the list are written; every other one is withheld,
/// whatever its name says, whatever its type, and a value that is a
/// structure is not even formatted.
#[test]
fn only_allowed_fields_are_written() {
    let dir = tempfile::tempdir().unwrap();
    let text = logged(dir.path(), || {
        tracing::info!(
            target: "segcap_capture::redact_win",
            title = "Vault of Anna - 1Password",
            window_title = "Bank statement.pdf",
            exe = "1Password.exe",
            app = %"KeePass.exe",
            application = "Signal.exe",
            executable = "Telegram.exe",
            image_path = r"C:\Tools\Tor Browser\firefox.exe",
            name = "Diary",
            keycode = 0x41,
            vk = 0x42,
            key = ?"A",
            apikey = "sk-123456",
            typed = "hunter2",
            device = "Anna's AirPods",
            token = "dev-token-123",
            focus = ?Focus { title: "Inbox (3)", exe: "Thunderbird.exe" },
            focus.app = "Outlook.exe",
            reason = "blocked_app",
            lasted_ms = 540,
            "focus"
        );
    });
    for secret in [
        "Vault of Anna",
        "Bank statement",
        "1Password",
        "KeePass",
        "Signal",
        "Telegram",
        "Tor Browser",
        "Diary",
        "65",
        "66",
        "sk-123456",
        "hunter2",
        "AirPods",
        "dev-token-123",
        "Inbox",
        "Thunderbird",
        "Outlook",
    ] {
        let body = text.split_once(": focus").unwrap().1;
        assert!(!body.contains(secret), "{secret:?} is in the log: {text}");
    }
    for name in [
        "title",
        "window_title",
        "exe",
        "app",
        "application",
        "executable",
        "image_path",
        "name",
        "keycode",
        "vk",
        "key",
        "apikey",
        "typed",
        "device",
        "token",
        "focus",
        "focus.app",
    ] {
        assert!(
            text.contains(&format!(" {name}={WITHHELD}")),
            "{name}: {text}"
        );
    }
    assert!(text.contains("reason=blocked_app"), "{text}");
    assert!(text.contains("lasted_ms=540"), "{text}");
}

#[test]
fn the_list_of_allowed_fields_is_sorted_and_holds_nothing_private() {
    assert!(ALLOWED_FIELDS.windows(2).all(|w| w[0] < w[1]));
    for name in [
        "title",
        "window_title",
        "exe",
        "app",
        "application",
        "executable",
        "process",
        "class",
        "name",
        "key",
        "keycode",
        "vk",
        "scan",
        "char",
        "text",
        "typed",
        "device",
        "token",
        "apikey",
        "password",
        "panic",
        "message",
    ] {
        assert!(!field_allowed(name), "{name}");
    }
    for name in ["reason", "scope", "cause", "lasted_ms", "session", "error"] {
        assert!(field_allowed(name), "{name}");
    }
}

/// A library's message can hold anything (an address with a token in
/// it, a file name): it is not written. Its allowed fields are.
#[test]
fn messages_of_other_libraries_are_withheld() {
    let dir = tempfile::tempdir().unwrap();
    let text = logged(dir.path(), || {
        tracing::warn!(target: "reqwest::connect", code = 7, "connecting to https://example.invalid/?token=abc123");
        tracing::warn!(target: "segcap_uploader::client", "connection refused");
    });
    assert!(!text.contains("abc123"), "{text}");
    assert!(!text.contains("example.invalid"), "{text}");
    assert!(
        text.contains("reqwest::connect: [message withheld] code=7"),
        "{text}"
    );
    assert!(
        text.contains("segcap_uploader::client: connection refused"),
        "{text}"
    );
}

/// By default segcap's own crates log at INFO and everything else at
/// WARN.
#[test]
fn the_default_filter_is_info_for_segcap_and_warn_for_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let text = logged_with(dir.path(), DEFAULT_FILTER, || {
        tracing::info!(target: "segcap_capture::pipeline", "segcap info");
        tracing::debug!(target: "segcap_capture::pipeline", "segcap debug");
        tracing::info!(target: "segcap_app_engine::real", "engine info");
        tracing::info!(target: "segcap_app_lib", "shell info");
        tracing::info!(target: "tauri::manager", "toolkit info");
        tracing::warn!(target: "tauri::manager", "toolkit warn");
    });
    assert!(text.contains("segcap info"), "{text}");
    assert!(text.contains("engine info"), "{text}");
    assert!(text.contains("shell info"), "{text}");
    assert!(!text.contains("segcap debug"), "{text}");
    assert_eq!(text.matches("tauri::manager").count(), 1, "{text}");
    assert!(text.contains(" WARN tauri::manager"), "{text}");
}

/// The user's name does not reach the log through a path: the profile
/// folders are written as variables, any other user's folder as
/// `[user]`, in values and in messages.
#[test]
fn paths_do_not_name_the_user() {
    let s = test_scrubber();
    for (text, want) in [
        (
            r"C:\Users\Anna Example\AppData\Local\segcap-data",
            r"%LOCALAPPDATA%\segcap-data",
        ),
        (
            r"c:\users\anna example\Documents\x.mp4",
            r"%USERPROFILE%\Documents\x.mp4",
        ),
        (r"C:\Users\Anna Example", "%USERPROFILE%"),
        (r"C:\Users\bob\file", r"C:\Users\[user]\file"),
        (r"C:\Users\Anna Examples\file", r"C:\Users\[user]\file"),
        (r"C:\\Users\\bob\\x", r"C:\\Users\\[user]\\x"),
        (r"\\?\C:\Users\Bob Smith\x", r"\\?\C:\Users\[user]\x"),
        ("/home/carol/x", "/home/[user]/x"),
        ("/Users/dave", "/Users/[user]"),
        (r"%USERPROFILE%\x", r"%USERPROFILE%\x"),
        (
            "open \"C:\\Users\\eve\" failed",
            "open \"C:\\Users\\[user]\" failed",
        ),
        ("D:\\segcap-data\\logs", "D:\\segcap-data\\logs"),
    ] {
        assert_eq!(s.scrub(text), want, "{text}");
    }
    let dir = tempfile::tempdir().unwrap();
    let text = logged(dir.path(), || {
        tracing::info!(
            target: "segcap_app_engine::real",
            data_dir = %r"C:\Users\Anna Example\AppData\Local\segcap-data",
            error = %r"open C:\Users\frank\x: denied",
            "recording started"
        );
    });
    assert!(!text.contains("Anna"), "{text}");
    assert!(!text.contains("frank"), "{text}");
    assert!(
        text.contains(r"data_dir=%LOCALAPPDATA%\segcap-data"),
        "{text}"
    );
}

/// A panic's message is not written, where it happened is.
#[test]
fn a_panic_is_logged_without_its_message() {
    let dir = tempfile::tempdir().unwrap();
    let text = logged(dir.path(), || {
        log_panic(r"crates\segcap-capture\src\video.rs:42");
    });
    assert!(
        text.contains(r"panic at=crates\segcap-capture\src\video.rs:42"),
        "{text}"
    );
    // The hook takes nothing else from the panic: see `init`.
    let source = include_str!("../applog.rs");
    let hook = source
        .split("std::panic::set_hook")
        .nth(1)
        .unwrap()
        .split("Ok(path)")
        .next()
        .unwrap();
    assert!(!hook.contains("payload"), "{hook}");
}

/// The recorder's own redaction lines, through this log, with a program
/// on the built-in list in front: the reason, the scope, the cause and
/// the duration are there; its name, its title, the key typed into it and
/// the window before it are not.
#[test]
fn redaction_lines_say_why_and_how_long_and_nothing_about_the_window() {
    use segcap_capture::redaction::{Foreground, Redactor};
    use segcap_core::model::HNS_PER_MS as MS;
    use segcap_core::redaction::{RedactionRules, WindowInfo};
    let dir = tempfile::tempdir().unwrap();
    let editor = || Foreground::Window(WindowInfo::new("Resolve.exe", "Project Nightingale"));
    let text = logged(dir.path(), || {
        let mut r = Redactor::new(RedactionRules::default(), true, true);
        let mut out = Vec::new();
        r.observe_foreground(0, editor(), true, &mut out);
        let vault = WindowInfo::new("1Password.exe", "Vault of Anna Example");
        r.observe_foreground(100 * MS, Foreground::Window(vault), true, &mut out);
        r.key(150 * MS, 0x51, true, &mut out);
        r.observe_foreground(600 * MS, editor(), true, &mut out);
        assert!(r.video_resumed(640 * MS, 640 * MS, &mut out));
        // No window in front for longer than the grace.
        r.observe_foreground(1000 * MS, Foreground::None, true, &mut out);
        r.observe_foreground(1300 * MS, Foreground::None, false, &mut out);
        r.observe_foreground(1400 * MS, editor(), true, &mut out);
        assert!(r.video_resumed(1450 * MS, 1450 * MS, &mut out));
    });
    let lines: Vec<&str> = text.lines().collect();
    let find = |needle: &str| lines.iter().find(|l| l.contains(needle)).copied();
    let started = find("redaction started reason=blocked_app").expect(&text);
    assert!(started.contains("scope=all"), "{started}");
    let ended = find("redaction ended reason=blocked_app").expect(&text);
    assert!(ended.contains("lasted_ms=540"), "{ended}");
    let unknown = find("redaction started reason=unknown_app").expect(&text);
    assert!(unknown.contains("cause=no_foreground_window"), "{unknown}");
    assert!(find("redaction ended reason=unknown_app")
        .expect(&text)
        .contains("lasted_ms=150"));
    for private in [
        "1Password",
        "Vault of Anna",
        "Resolve",
        "Nightingale",
        "0x51",
    ] {
        assert!(!text.contains(private), "{private:?} is in the log: {text}");
    }
}

#[test]
fn a_line_stays_one_line_and_is_cut_when_too_long() {
    let dir = tempfile::tempdir().unwrap();
    let long = "x".repeat(MAX_LINE_CHARS * 2);
    let text = logged(dir.path(), || {
        tracing::warn!(target: "segcap_core::x", error = %"first\nsecond", "two\nlines");
        tracing::warn!(target: "segcap_core::x", error = %long, "long");
    });
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    // A value with a line break in it is quoted and escaped.
    assert!(lines[0].contains("two lines"), "{}", lines[0]);
    assert!(
        lines[0].contains(r#"error="first\nsecond""#),
        "{}",
        lines[0]
    );
    assert!(lines[1].chars().count() <= MAX_LINE_CHARS + 6);
    assert!(lines[1].ends_with("[cut]"));
}

/// The log files in `dir`: name and size.
fn files_in(dir: &Path) -> Vec<(String, u64)> {
    let mut v: Vec<(String, u64)> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().to_string_lossy().into_owned(),
                e.metadata().unwrap().len(),
            )
        })
        .collect();
    v.sort();
    v
}

#[test]
fn the_file_is_rotated_by_size_and_old_files_are_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let path = log_path(dir.path());
    let mut f = RotatingFile::open(&path, 100, 3).unwrap();
    for i in 0..40 {
        f.write_line(&format!("line {i:02} ................"))
            .unwrap();
    }
    let current = std::fs::read_to_string(&path).unwrap();
    assert!(current.len() <= 100, "{}", current.len());
    assert!(current.contains("line 39"));
    let first = std::fs::read_to_string(older(&path, 1)).unwrap();
    assert!(first.len() <= 100);
    assert!(older(&path, 2).exists());
    assert!(!older(&path, 3).exists(), "only three files are kept");
    // Every line is whole, in one file or another, and the newest are
    // kept, in order.
    let all: String = [older(&path, 2), older(&path, 1), path.clone()]
        .iter()
        .map(|p| std::fs::read_to_string(p).unwrap())
        .collect();
    assert!(all
        .lines()
        .all(|l| l.starts_with("line ") && l.ends_with('.')));
    let numbers: Vec<u32> = all.lines().map(|l| l[5..7].parse().unwrap()).collect();
    assert!(numbers.windows(2).all(|w| w[1] == w[0] + 1), "{numbers:?}");
    assert_eq!(*numbers.last().unwrap(), 39);
    let files = files_in(path.parent().unwrap());
    assert_eq!(files.len(), 3, "{files:?}");
    assert!(files.iter().map(|f| f.1).sum::<u64>() <= 300);
}

#[test]
fn an_existing_log_is_appended_to() {
    let dir = tempfile::tempdir().unwrap();
    let path = log_path(dir.path());
    RotatingFile::open(&path, 1000, 2)
        .unwrap()
        .write_line("one")
        .unwrap();
    RotatingFile::open(&path, 1000, 2)
        .unwrap()
        .write_line("two")
        .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
}

/// The current file cannot be renamed (another program holds it open
/// without letting it be): it is emptied instead, and the older files are
/// neither moved nor deleted.
#[test]
fn a_current_file_that_cannot_be_renamed_is_emptied_and_history_stays() {
    let dir = tempfile::tempdir().unwrap();
    let path = log_path(dir.path());
    let mut f = RotatingFile::open(&path, 100, 3).unwrap();
    for i in 0..12 {
        f.write_line(&format!("old {i:02} ....................."))
            .unwrap();
    }
    let one = std::fs::read_to_string(older(&path, 1)).unwrap();
    let two = std::fs::read_to_string(older(&path, 2)).unwrap();
    let current = path.clone();
    f.set_faults(move |op, p| op == FileOp::Rename && p == current);
    for i in 0..10_000 {
        f.write_line(&format!("new {i:05} ...................."))
            .unwrap();
    }
    assert_eq!(std::fs::read_to_string(older(&path, 1)).unwrap(), one);
    assert_eq!(std::fs::read_to_string(older(&path, 2)).unwrap(), two);
    let now = std::fs::read_to_string(&path).unwrap();
    assert!(now.len() <= 100, "{}", now.len());
    assert!(now.contains("new 09999"), "{now}");
    let files = files_in(path.parent().unwrap());
    assert_eq!(files.len(), 3, "{files:?}");
}

/// Any file operation may fail at any time: there are never more files
/// than kept, none is larger than the limit, and lines are written for as
/// long as it can be done.
#[test]
fn failing_file_operations_never_break_the_size_limit() {
    for seed in 1..=40u64 {
        let dir = tempfile::tempdir().unwrap();
        let path = log_path(dir.path());
        let (max, keep) = (120u64, 3usize);
        let mut f = RotatingFile::open(&path, max, keep).unwrap();
        // A small deterministic generator: every operation fails with a
        // chance that depends on the seed.
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let chance = seed % 5 + 1;
        f.set_faults(move |_, _| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % 10 < chance
        });
        let mut written = 0;
        for i in 0..3000 {
            if f.write_line(&format!("line {i:05} {}", ".".repeat(i % 50)))
                .is_ok()
            {
                written += 1;
            }
            let files = files_in(path.parent().unwrap());
            assert!(files.len() <= keep, "seed {seed}, line {i}: {files:?}");
            assert!(
                files.iter().all(|(_, len)| *len <= max),
                "seed {seed}, line {i}: {files:?}"
            );
        }
        assert!(written > 0, "seed {seed}");
    }
}

#[test]
fn a_line_longer_than_a_file_is_cut_to_fit() {
    let dir = tempfile::tempdir().unwrap();
    let path = log_path(dir.path());
    let mut f = RotatingFile::open(&path, 50, 2).unwrap();
    f.write_line(&"é".repeat(100)).unwrap();
    f.write_line("short").unwrap();
    for (_, len) in files_in(path.parent().unwrap()) {
        assert!(len <= 50, "{len}");
    }
}

/// A sink that does not return until it is let go, like a disk that
/// stalls.
struct Stalled {
    gate: Arc<Mutex<()>>,
    lines: Arc<Mutex<Vec<String>>>,
}

impl LineSink for Stalled {
    fn write_line(&mut self, line: &str) -> std::io::Result<()> {
        drop(self.gate.lock().unwrap());
        self.lines.lock().unwrap().push(line.to_string());
        Ok(())
    }
}

/// Logging never waits for the disk: with the writer stuck, events are
/// logged at once, the ones that do not fit are dropped and counted, and
/// the count is written once the writer can go on.
#[test]
fn a_stalled_disk_does_not_hold_up_the_threads_that_log() {
    let gate = Arc::new(Mutex::new(()));
    let lines = Arc::new(Mutex::new(Vec::new()));
    let held = gate.lock().unwrap();
    let sink = Stalled {
        gate: gate.clone(),
        lines: lines.clone(),
    };
    let (layer, handle) = AppLog::start(sink, 16, Scrubber::default());
    let subscriber = tracing_subscriber::registry().with(layer);
    let started = std::time::Instant::now();
    tracing::subscriber::with_default(subscriber, || {
        for i in 0..10_000 {
            tracing::info!(target: "segcap_capture::redaction", index = i, "redaction started");
        }
    });
    let took = started.elapsed();
    assert!(took < Duration::from_secs(5), "{took:?}");
    let dropped = handle.dropped();
    assert!(dropped > 9_000, "{dropped}");
    drop(held);
    assert!(handle.flush(Duration::from_secs(10)));
    // The count is written after the next line or within a second.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let report = lines
            .lock()
            .unwrap()
            .iter()
            .find(|l| l.contains("dropped_lines="))
            .cloned();
        if let Some(r) = report {
            assert!(r.contains("log lines were dropped"), "{r}");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no count of dropped lines"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Quit, an update and a panic flush the log. With the disk stalled and
/// the queue full, the flush gives up at its timeout instead of waiting
/// for room.
#[test]
fn a_flush_never_waits_longer_than_its_timeout() {
    let gate = Arc::new(Mutex::new(()));
    let lines = Arc::new(Mutex::new(Vec::new()));
    let held = gate.lock().unwrap();
    let sink = Stalled {
        gate: gate.clone(),
        lines: lines.clone(),
    };
    let (layer, handle) = AppLog::start(sink, 4, Scrubber::default());
    let subscriber = tracing_subscriber::registry().with(layer);
    tracing::subscriber::with_default(subscriber, || {
        for i in 0..100 {
            tracing::info!(target: "segcap_capture::redaction", index = i, "redaction started");
        }
    });
    assert!(handle.dropped() > 0, "the queue never filled");
    for timeout in [Duration::ZERO, Duration::from_millis(300)] {
        let started = std::time::Instant::now();
        assert!(!handle.flush(timeout));
        let took = started.elapsed();
        assert!(
            took < timeout + Duration::from_millis(500),
            "{timeout:?}: {took:?}"
        );
    }
    drop(held);
    assert!(handle.flush(Duration::from_secs(10)));
}

/// A sink that flushes the log it writes for, as a panic on the writer
/// thread would.
struct FlushesItself {
    handle: Arc<OnceLock<LogHandle>>,
    took: Arc<Mutex<Option<(bool, Duration)>>>,
}

impl LineSink for FlushesItself {
    fn write_line(&mut self, _line: &str) -> std::io::Result<()> {
        if let Some(h) = self.handle.get() {
            let started = std::time::Instant::now();
            let done = h.flush(Duration::from_secs(30));
            *self.took.lock().unwrap() = Some((done, started.elapsed()));
        }
        Ok(())
    }
}

#[test]
fn the_writer_thread_never_waits_for_itself() {
    let handle = Arc::new(OnceLock::new());
    let took = Arc::new(Mutex::new(None));
    let sink = FlushesItself {
        handle: handle.clone(),
        took: took.clone(),
    };
    let (layer, h) = AppLog::start(sink, 16, Scrubber::default());
    let _ = handle.set(h.clone());
    let subscriber = tracing_subscriber::registry().with(layer);
    tracing::subscriber::with_default(subscriber, || {
        tracing::error!(target: "segcap_app_engine::applog", at = "x.rs:1", "panic");
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some((done, t)) = *took.lock().unwrap() {
            assert!(!done);
            assert!(t < Duration::from_millis(100), "{t:?}");
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the writer is stuck");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(h.flush(Duration::from_secs(10)));
}

/// The calls to `tracing` macros in a source file: the text between the
/// parentheses, and the line.
fn log_calls(src: &str) -> Vec<(usize, String)> {
    let mut calls = Vec::new();
    for level in ["trace", "debug", "info", "warn", "error", "event"] {
        let needle = format!("tracing::{level}!(");
        let mut from = 0;
        while let Some(at) = src[from..].find(&needle) {
            let start = from + at + needle.len();
            let end = start + closing(&src[start..]);
            calls.push((src[..start].lines().count(), src[start..end].to_string()));
            from = end;
        }
    }
    calls
}

/// Where the parenthesis that is open at the start of `s` closes, past
/// strings, raw strings and character literals.
fn closing(s: &str) -> usize {
    let b = s.as_bytes();
    let (mut i, mut depth) = (0, 1);
    while i < b.len() {
        match b[i] {
            b'"' => i = string_end(s, i),
            b'r' if b.get(i + 1).is_some_and(|c| *c == b'"' || *c == b'#')
                && (i == 0 || !b[i - 1].is_ascii_alphanumeric() && b[i - 1] != b'_') =>
            {
                i = raw_string_end(s, i)
            }
            b'\'' if b.get(i + 2) == Some(&b'\'') => i += 3,
            b'\'' if b.get(i + 1) == Some(&b'\\') => {
                i += s[i + 2..].find('\'').map_or(s.len(), |e| e + 3)
            }
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1
            }
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
                i += 1
            }
            _ => i += 1,
        }
    }
    s.len()
}

fn string_end(s: &str, start: usize) -> usize {
    let b = s.as_bytes();
    let mut i = start + 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'"' => return i + 1,
            _ => i += 1,
        }
    }
    s.len()
}

fn raw_string_end(s: &str, start: usize) -> usize {
    let hashes = s[start + 1..].bytes().take_while(|c| *c == b'#').count();
    let close = format!("\"{}", "#".repeat(hashes));
    let body = start + 1 + hashes + 1;
    s[body..]
        .find(&close)
        .map_or(s.len(), |e| body + e + close.len())
}

/// The arguments of a call, split at the commas outside any nesting.
fn arguments(body: &str) -> Vec<String> {
    let mut args = Vec::new();
    let b = body.as_bytes();
    let (mut i, mut depth, mut from) = (0, 0, 0);
    while i < b.len() {
        match b[i] {
            b'"' => i = string_end(body, i),
            b'r' if b.get(i + 1).is_some_and(|c| *c == b'"' || *c == b'#')
                && (i == 0 || !b[i - 1].is_ascii_alphanumeric() && b[i - 1] != b'_') =>
            {
                i = raw_string_end(body, i)
            }
            b'\'' if b.get(i + 2) == Some(&b'\'') => i += 3,
            b'\'' if b.get(i + 1) == Some(&b'\\') => {
                i += body[i + 2..].find('\'').map_or(body.len(), |e| e + 3)
            }
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1
            }
            b')' | b']' | b'}' => {
                depth -= 1;
                i += 1
            }
            b',' if depth == 0 => {
                args.push(body[from..i].trim().to_string());
                i += 1;
                from = i
            }
            _ => i += 1,
        }
    }
    args.push(body[from..].trim().to_string());
    args.retain(|a| !a.is_empty());
    args
}

/// The field name of an argument that is a field.
fn field_name(arg: &str) -> String {
    let b = arg.as_bytes();
    let eq = (0..b.len()).find(|&i| {
        b[i] == b'='
            && b.get(i + 1) != Some(&b'=')
            && b.get(i + 1) != Some(&b'>')
            && i > 0
            && !matches!(b[i - 1], b'=' | b'!' | b'<' | b'>')
    });
    let name = match eq {
        Some(i) => &arg[..i],
        None => arg,
    };
    name.trim()
        .trim_start_matches(['%', '?'])
        .trim()
        .to_string()
}

/// Fields that the sources log and this file withholds on purpose.
const KNOWN_WITHHELD: &[&str] = &[
    "app",
    "device",
    "exe",
    "key",
    "title",
    "token",
    "typed",
    "vk",
    "window_title",
];

/// Every log call in segcap's sources: its message is fixed text (no
/// value is formatted into it, so nothing can reach the log that way),
/// and every field it logs is either written ([`ALLOWED_FIELDS`]) or
/// known to be withheld. A new field has to be put on one of the two
/// lists, which is when it is decided.
#[test]
fn messages_in_the_sources_are_fixed_text() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    // Each folder with the fewest log calls it must have: a folder that
    // is not read (moved, renamed, its calls written another way) fails
    // here instead of passing with nothing checked.
    let folders = [
        (root.join("src"), 5),
        // The app shell logs through the engine today; it is read all the same.
        (root.join("../src"), 0),
        (root.join("../../../crates/segcap-capture/src"), 120),
        (root.join("../../../crates/segcap-core/src"), 20),
        (root.join("../../../crates/segcap-uploader/src"), 35),
    ];
    let mut problems = Vec::new();
    let mut seen = vec![0usize; folders.len()];
    let mut stack: Vec<(usize, PathBuf)> = folders
        .iter()
        .enumerate()
        .map(|(i, (dir, _))| (i, dir.clone()))
        .collect();
    while let Some((at, dir)) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
            let p = entry.unwrap().path();
            if p.is_dir() {
                stack.push((at, p));
                continue;
            }
            // Test code logs nowhere near the app's log; this file logs
            // what must be withheld on purpose.
            if p.extension().is_none_or(|e| e != "rs") || p.ends_with("applog/tests.rs") {
                continue;
            }
            let src = std::fs::read_to_string(&p).unwrap();
            let file = p.display().to_string();
            for (line, item) in use_items(&src) {
                if let Some(why) = import_problem(&item) {
                    problems.push(format!("{file}:{line}: {why}"));
                }
            }
            for (line, body) in log_calls(&src) {
                seen[at] += 1;
                let mut message = None;
                for arg in arguments(&body) {
                    let is_literal =
                        arg.starts_with('"') || arg.starts_with("r\"") || arg.starts_with("r#");
                    if message.is_some() {
                        problems.push(format!("{file}:{line}: formats `{arg}` into its message"));
                        break;
                    }
                    if is_literal {
                        let fixed = arg.replace("{{", "").replace("}}", "");
                        if fixed.contains('{') {
                            problems.push(format!(
                                "{file}:{line}: formats a value into its message {arg}"
                            ));
                        }
                        message = Some(arg);
                        continue;
                    }
                    if ["target:", "parent:", "name:"]
                        .iter()
                        .any(|p| arg.starts_with(p))
                        || arg.starts_with("Level::")
                        || arg.starts_with("tracing::Level::")
                    {
                        continue;
                    }
                    let name = field_name(&arg);
                    if !field_allowed(&name) && !KNOWN_WITHHELD.contains(&name.as_str()) {
                        problems.push(format!(
                            "{file}:{line}: logs the field `{name}`, which is on neither list in applog.rs"
                        ));
                    }
                }
            }
        }
    }
    for ((dir, least), n) in folders.iter().zip(&seen) {
        assert!(
            n >= least,
            "{}: {n} log calls read, expected at least {least}",
            dir.display()
        );
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// `pub `, `pub(crate) ` and the like at the start of an item, dropped.
fn without_visibility(t: &str) -> &str {
    let t = t.trim_start();
    if let Some(rest) = t.strip_prefix("pub") {
        if rest.starts_with(char::is_whitespace) {
            return rest.trim_start();
        }
        if rest.starts_with('(') {
            if let Some(i) = rest.find(')') {
                return rest[i + 1..].trim_start();
            }
        }
    }
    t
}

/// Every `use` and `extern crate` item in a source file, with the line it
/// starts on. An item spread over several lines (rustfmt's layout for a
/// long `use tracing::{...}` list) is joined onto one; comments are left
/// out.
fn use_items(src: &str) -> Vec<(usize, String)> {
    let mut items = Vec::new();
    let mut open: Option<(usize, String)> = None;
    for (n, line) in src.lines().enumerate() {
        let code = line.split("//").next().unwrap_or("").trim();
        if open.is_none() {
            let item = without_visibility(code);
            if item.starts_with("use ") || item.starts_with("extern crate ") {
                open = Some((n + 1, String::new()));
            }
        }
        let Some((start, text)) = open.as_mut() else {
            continue;
        };
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(code);
        if code.contains(';') {
            let start = *start;
            let text = std::mem::take(text);
            open = None;
            for part in text.split(';').map(str::trim).filter(|p| !p.is_empty()) {
                items.push((start, format!("{part};")));
            }
        }
    }
    if let Some(item) = open {
        items.push(item);
    }
    items
}

/// An import (one item from [`use_items`]) that would let a log call
/// escape the scan: a log macro imported by name or with a glob, or
/// `tracing` under another name. Only the `tracing` crate itself counts,
/// not crates whose names start with it (`tracing_subscriber`).
fn import_problem(item: &str) -> Option<String> {
    let t = without_visibility(item.trim());
    let path = t
        .strip_prefix("use ")
        .or_else(|| t.strip_prefix("extern crate "))?
        .trim_start();
    let path = path.strip_prefix("::").unwrap_or(path).trim_start();
    let words: Vec<&str> = t
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
        .collect();
    let first = path
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()
        .unwrap_or("");
    // `use {tracing::info, std::fmt};` names the crate inside a group.
    let tracing_import =
        first == "tracing" || (path.starts_with('{') && words.contains(&"tracing"));
    if !tracing_import {
        return None;
    }
    if t.contains('*') {
        return Some(format!(
            "imports tracing with a glob ({t}); write tracing::...!"
        ));
    }
    if words
        .windows(2)
        .any(|w| (w[0] == "tracing" || w[0] == "self") && w[1] == "as")
    {
        return Some(format!(
            "imports tracing under another name ({t}); write tracing::...!"
        ));
    }
    if ["trace", "debug", "info", "warn", "error", "event"]
        .iter()
        .any(|m| words.contains(m))
    {
        return Some(format!("imports a log macro ({t}); write tracing::...!"));
    }
    None
}

/// The problems [`import_problem`] finds in a whole source file.
fn import_problems(src: &str) -> Vec<String> {
    use_items(src)
        .into_iter()
        .filter_map(|(line, item)| import_problem(&item).map(|why| format!("{line}: {why}")))
        .collect()
}

#[test]
fn imports_that_would_hide_log_calls_are_refused() {
    for bad in [
        "use tracing::*;",
        "use tracing::{*, field};",
        "use tracing::info;",
        "    use tracing::{warn, Level};",
        "use tracing as t;",
        "use ::tracing as t;",
        "pub use tracing as log;",
        "pub(crate) use tracing::debug;",
        "pub(super) use tracing::trace;",
        "use tracing::{self as t, Level};",
        "extern crate tracing as t;",
        "use tracing::{event, Level};",
        "use {tracing::info, std::fmt};",
        // rustfmt's layout for a list too long for one line.
        "use tracing::{\n    debug, error, field, info, instrument, span, trace, warn, Instrument,\n    Level,\n};",
        "use tracing::{\n    // the macros, by name\n    Level,\n    warn,\n};",
        "pub(crate) use tracing::{\n    self as log,\n};",
        "use tracing::{\n    field::*,\n    Level,\n};",
    ] {
        assert!(!import_problems(bad).is_empty(), "{bad}");
    }
    for fine in [
        "use tracing::{Event, Level, Subscriber};",
        "use tracing::field::{Field, Visit};",
        "use tracing_subscriber::layer::SubscriberExt;",
        "use tracing_subscriber::fmt::format::Writer;",
        "use tracing_subscriber::prelude::*;",
        "use tracing_subscriber::{fmt, prelude::*, EnvFilter};",
        "use tracing_appender::{\n    non_blocking::*,\n    rolling,\n};",
        "use tracing::{\n    field::{Field, Visit},\n    Event, Level, Subscriber,\n};",
        "let x = 1; // use tracing::info elsewhere",
        "// use tracing::info;",
    ] {
        assert!(
            import_problems(fine).is_empty(),
            "{fine}: {:?}",
            import_problems(fine)
        );
    }
    // A multi-line item is reported at the line it starts on.
    let src = "use std::fmt;\n\nuse tracing::{\n    info,\n    Level,\n};\n";
    let found = import_problems(src);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].starts_with("3: imports a log macro"), "{found:?}");
}

#[test]
fn the_source_scan_reads_calls_as_the_compiler_does() {
    let src = r##"
        tracing::info!(a = 1, b = %x.y(), "fixed, with a comma");
        tracing::warn!(target: "t", c = ?vec![1, 2], "{} {x}", y);
        tracing::error!(r#"raw "quoted""#);
        tracing::debug!(%why, d = if a == b { 1 } else { 2 }, e = '(', "m");
    "##;
    let calls = log_calls(src);
    assert_eq!(calls.len(), 4);
    let info = calls.iter().find(|c| c.1.starts_with("a = 1")).unwrap();
    assert_eq!(
        arguments(&info.1),
        vec!["a = 1", "b = %x.y()", "\"fixed, with a comma\""]
    );
    let warn = calls.iter().find(|c| c.1.starts_with("target")).unwrap();
    assert_eq!(arguments(&warn.1).len(), 4);
    let debug = calls.iter().find(|c| c.1.starts_with("%why")).unwrap();
    let args = arguments(&debug.1);
    assert_eq!(args.len(), 4, "{args:?}");
    assert_eq!(field_name(&args[0]), "why");
    assert_eq!(field_name(&args[1]), "d");
    assert_eq!(field_name(&args[2]), "e");
}
