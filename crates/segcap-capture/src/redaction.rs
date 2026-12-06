//! Capture-time redaction: the decisions, without any Windows in them.
//!
//! [`Redactor`] is told what the recorder observes (the foreground window,
//! whether the workstation is locked, whether the keyboard focus is in a
//! password field) and answers three questions:
//!
//! - may this video frame be shown, or must it be black ([`Redactor::video_gate`]);
//! - may this key or mouse event be recorded ([`Redactor::key`],
//!   [`Redactor::pointer`]);
//! - which events tell a reader of the recording what was left out
//!   (`redaction_started`, `redaction_ended`, `input_redacted`).
//!
//! The rule everywhere is fail closed: what is not known to be clear is
//! redacted.
//!
//! - Before the first observation nothing is clear.
//! - A foreground window whose application cannot be named is not clear.
//! - A key pressed while it is not known that the focus is outside a
//!   password field is not recorded. "Known" means an answer to a query
//!   that began after the last thing that may have moved the focus (a
//!   click, Tab, Enter, a focus or foreground change), and that is not
//!   older than [`FOCUS_FRESH`]. A query that hangs therefore makes the
//!   focus unknown by itself.
//! - A redaction that blacks the video ends only when the video thread
//!   has a frame that is safe to show: one captured after the foreground
//!   was seen to be clear, or, when the screen has not changed for
//!   [`VIDEO_RESUME_GRACE`], the newest one there is. Until then input and
//!   audio stay redacted too, so the events never claim the video is back
//!   before it is.
//!
//! At most one redaction is open at a time. One that redacts everything
//! (`scope: all`) replaces one that only hides keys (`scope: keys`).
//!
//! Nothing here emits an application name or a window title. The last
//! window that was judged is remembered, in memory only, so that the same
//! window is not judged again for every video frame.
//!
//! The diagnostic log (`tracing`, target `segcap_capture::redaction`)
//! gets one line when a redaction starts and one when it ends: the
//! reason, the scope, for `unknown_app` why the window could not be
//! judged ([`UnknownCause`]), and how long it lasted. Never a program
//! name, a window title, a key or a pointer position: the log is read by
//! people the recording's redactions are also meant for.

use segcap_core::model::{Hns, InputEvent, InputEventKind, HNS_PER_MS, HNS_PER_SEC};
use segcap_core::redaction::{RedactionReason, RedactionRules, RedactionScope, WindowInfo};

/// After the foreground is clear again, how long the video waits for a
/// frame captured since then before it shows the newest frame it has (the
/// screen did not change, so that frame is what is on it).
pub const VIDEO_RESUME_GRACE: Hns = 250 * HNS_PER_MS;
/// After a click, Tab or Enter the application needs a moment to move the
/// focus. A query that starts earlier than this could still see the old
/// control, so none is started; keys in between are not recorded.
pub const FOCUS_SETTLE: Hns = 100 * HNS_PER_MS;
/// An answer about the focus is trusted for this long. The focus is asked
/// about several times within it; when the answers stop (the query hangs),
/// the focus is unknown.
pub const FOCUS_FRESH: Hns = HNS_PER_SEC;
/// Counts of redacted input are written at least this often.
pub const MARKER_WINDOW: Hns = HNS_PER_SEC;
/// While a window is being activated there is for a moment no foreground
/// window at all. That is not news about what is on the screen, so no
/// redaction is started for this long. Nothing new is shown on a guess
/// either: the video repeats the last frame it showed until a window is
/// in front again ([`VideoGate::Hold`]). After this long "no foreground
/// window" counts as unknown.
pub const NO_FOREGROUND_GRACE: Hns = 200 * HNS_PER_MS;
/// Audio captured this long after a redaction ended is still silent: what
/// a blocked application played takes a moment to leave the mixer.
pub const AUDIO_TAIL: Hns = 100 * HNS_PER_MS;
/// A loopback packet without a capture time was captured at most this
/// long before it was read (the length of the capture buffer).
pub const AUDIO_BUFFER: Hns = 200 * HNS_PER_MS;
/// Characters a window title is first read into.
pub const TITLE_BUFFER_START: usize = 512;
/// The largest buffer a title is read into. A title that fills it is
/// treated as cut short (see `WindowInfo::title_cut`).
pub const TITLE_BUFFER_MAX: usize = 32_768;

/// What to make of a window title read into a buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleRead {
    /// The buffer holds the whole title.
    Whole,
    /// The title may be longer than the buffer: read again into one of
    /// this many characters.
    Grow(usize),
    /// The title may be longer than the largest buffer.
    Cut,
}

/// `copied` characters came back from a read into a buffer of `capacity`
/// characters, one of which is taken by the terminator. A read that
/// filled the buffer says nothing about what did not fit.
pub fn title_read(copied: usize, capacity: usize) -> TitleRead {
    if copied + 1 < capacity {
        TitleRead::Whole
    } else if capacity < TITLE_BUFFER_MAX {
        TitleRead::Grow((capacity.max(1) * 4).min(TITLE_BUFFER_MAX))
    } else {
        TitleRead::Cut
    }
}

/// Whether the file name a process reports for its executable may be a
/// short ("8.3") one, `1PASSW~1.EXE`, that has to be looked up in the
/// file system before a rule can be applied to it. Short names always
/// contain a tilde, and hardly any other name does, so the lookup (which
/// can be slow on a network drive) is made for these alone.
pub fn may_be_short_name(file_name: &str) -> bool {
    file_name.contains('~')
}

/// The package family and the application id in an AppUserModelID
/// (`Microsoft.WindowsCalculator_8wekyb3d8bbwe!App`). `None` for an ID
/// that does not name a packaged application.
pub fn split_app_user_model_id(id: &str) -> Option<(&str, &str)> {
    let (family, app) = id.trim().split_once('!')?;
    (!family.is_empty() && !app.is_empty() && !app.contains('!')).then_some((family, app))
}

/// The file name of the executable that the package manifest `xml`
/// (`AppxManifest.xml`) gives for the application `app_id`:
/// `CalculatorApp.exe` for `<Application Id="App"
/// Executable="CalculatorApp.exe" ...>`. `None` when the manifest has no
/// such application or it names no executable (an application hosted by
/// another program).
///
/// This is what a rule names, and what the application's own process
/// reports as its file name once it runs: it lets the window of a Store
/// application be judged from the moment its frame exists, before the
/// application has put anything into it.
pub fn manifest_executable(xml: &str, app_id: &str) -> Option<String> {
    application_tags(xml).find_map(|tag| {
        let id = xml_attribute(tag, "Id")?;
        id.eq_ignore_ascii_case(app_id).then(|| tag_executable(tag))
    })?
}

/// Every application of the package manifest `xml` with what
/// [`manifest_executable`] gives for it, in the order of the manifest: for
/// each id the first application with it is the one that counts, as it
/// is for [`manifest_executable`].
pub fn manifest_applications(xml: &str) -> Vec<(String, Option<String>)> {
    application_tags(xml)
        .filter_map(|tag| Some((xml_attribute(tag, "Id")?, tag_executable(tag))))
        .collect()
}

/// The attributes of every `Application` start tag in `xml`, any namespace
/// prefix, outside comments and CDATA sections.
fn application_tags(xml: &str) -> impl Iterator<Item = &str> {
    let mut rest = xml;
    std::iter::from_fn(move || {
        while let Some(at) = rest.find("<") {
            rest = &rest[at + 1..];
            // Comments and CDATA sections are not markup: an `Application`
            // that was commented out does not count.
            let skipped =
                [("!--", "-->"), ("![CDATA[", "]]>")]
                    .into_iter()
                    .find_map(|(open, close)| {
                        let inner = rest.strip_prefix(open)?;
                        Some(
                            inner
                                .find(close)
                                .map_or("", |end| &inner[end + close.len()..]),
                        )
                    });
            if let Some(after) = skipped {
                rest = after;
                continue;
            }
            // The element name, with any namespace prefix.
            let name_len = rest
                .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
                .unwrap_or(rest.len());
            let name = &rest[..name_len];
            let local = name.rsplit(':').next().unwrap_or(name);
            if local != "Application" {
                continue;
            }
            let tag = &rest[name_len..];
            return Some(&tag[..tag_end(tag)]);
        }
        None
    })
}

/// The first value of the attribute `wanted` in a start tag, not yet
/// unescaped.
fn xml_attribute(tag: &str, wanted: &str) -> Option<String> {
    xml_attributes(tag)
        .find(|(k, _)| *k == wanted)
        .map(|(_, v)| v)
}

/// The file name of the `Executable` of an `Application` start tag.
fn tag_executable(tag: &str) -> Option<String> {
    let exe = xml_unescape(&xml_attribute(tag, "Executable")?);
    let file = exe.rsplit(['\\', '/']).next().unwrap_or(&exe).trim();
    (!file.is_empty()).then(|| file.to_string())
}

/// The version in a package full name
/// (`Microsoft.WindowsCalculator_11.2502.2.0_x64__8wekyb3d8bbwe`), as four
/// numbers to compare. `None` when the name does not have that form.
pub fn package_version(full_name: &str) -> Option<[u16; 4]> {
    let mut parts = full_name.split('_');
    let (_name, version) = (parts.next()?, parts.next()?);
    let mut v = [0u16; 4];
    let mut fields = version.split('.');
    for slot in &mut v {
        *slot = fields.next()?.parse().ok()?;
    }
    fields.next().is_none().then_some(v)
}

/// Which executable an application is, when its family has several
/// packages registered (an update that is being installed, packages for
/// two architectures, resource packages): `candidates` are each package's
/// full name and what its manifest names for the application. The
/// package with the highest version decides; packages without the
/// application (resource packages) are left aside. `None`, so the window
/// stays unresolved, when packages of that version disagree or a version
/// cannot be read: guessing could give a blocked application an allowed
/// name.
pub fn choose_package_executable<'a>(
    candidates: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
) -> Option<String> {
    let mut best: Option<([u16; 4], &str)> = None;
    let mut disagree = false;
    for (full_name, exe) in candidates {
        let Some(exe) = exe else { continue };
        let version = package_version(full_name)?;
        match best {
            Some((v, _)) if v > version => {}
            Some((v, e)) if v == version => disagree |= !e.eq_ignore_ascii_case(exe),
            _ => {
                best = Some((version, exe));
                disagree = false;
            }
        }
    }
    let (_, exe) = best.filter(|_| !disagree)?;
    Some(exe.to_string())
}

/// Where a start tag ends: the first `>` outside a quoted value.
fn tag_end(tag: &str) -> usize {
    let mut quote = None;
    for (i, c) in tag.char_indices() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None, '>') => return i,
            _ => {}
        }
    }
    tag.len()
}

/// The `name="value"` pairs of a start tag, values not yet unescaped.
fn xml_attributes(tag: &str) -> impl Iterator<Item = (&str, String)> {
    let mut rest = tag;
    std::iter::from_fn(move || loop {
        let eq = rest.find('=')?;
        let name = rest[..eq].trim().rsplit(char::is_whitespace).next()?.trim();
        let after = rest[eq + 1..].trim_start();
        let q = after.chars().next()?;
        if q != '"' && q != '\'' {
            rest = after;
            continue;
        }
        let end = after[1..].find(q)?;
        let value = after[1..1 + end].to_string();
        rest = &after[end + 2..];
        return Some((name, value));
    })
}

fn xml_unescape(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Keys tracked as held down; more than a keyboard can report at once.
const MAX_HELD_KEYS: usize = 64;

/// What is known about the foreground window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Foreground<'a> {
    /// There is no foreground window on the recorder's own desktop. Normal
    /// for a moment during a switch (see [`NO_FOREGROUND_GRACE`]).
    None,
    /// There is a foreground window and its application cannot be named.
    Unknown,
    /// There is a foreground window and its application is still being
    /// found out: the frame of a Store application whose content window
    /// does not exist yet, or an executable whose long name is being
    /// looked up. Like [`Foreground::None`], nothing is shown and nothing
    /// is called a redaction for [`NO_FOREGROUND_GRACE`]; after that it is
    /// [`Foreground::Unknown`], whatever the rules are.
    Unresolved,
    /// There has been no foreground window for longer than
    /// [`NO_FOREGROUND_GRACE`], and every window that can be seen on the
    /// screen was judged instead ([`Redactor::judge_on_screen`]): `None`
    /// when all of them may be recorded, else the reason the first one
    /// that may not gives. The shell takes about half a second to bring
    /// some of its flyouts to the front, with no window in front
    /// meanwhile; what is on the screen then is what decides.
    OnScreen(OnScreenVerdict),
    /// The input desktop is not the one the recorder runs on: a UAC
    /// prompt, Ctrl+Alt+Del or the lock screen.
    SecureDesktop,
    Window(WindowInfo<'a>),
}

/// The rules' verdict on the windows that can be seen
/// ([`Redactor::judge_on_screen`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OnScreenVerdict {
    /// `None` when all of them may be recorded.
    pub reason: Option<RedactionReason>,
    /// How many windows were judged. None at all is
    /// [`RedactionReason::UnknownApp`].
    pub windows: usize,
}

impl OnScreenVerdict {
    /// All windows judged, none in the way.
    pub const CLEAR: Self = Self {
        reason: None,
        windows: 1,
    };
}

/// Why the window in front could not be judged, for the diagnostic log.
/// Says nothing about the window itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownCause {
    /// Nothing had been looked at yet.
    NotLookedAt,
    /// There was no foreground window for longer than
    /// [`NO_FOREGROUND_GRACE`].
    NoForegroundWindow,
    /// There was a window whose program was still being found out (a
    /// Store application's frame, a short file name) for longer than
    /// [`NO_FOREGROUND_GRACE`].
    NotIdentifiedYet,
    /// The program behind the window cannot be named (Windows refuses its
    /// executable name).
    NoProgramName,
    /// There was no foreground window, and the program of a window that
    /// could be seen on the screen could not be named.
    UnnamedWindowOnScreen,
    /// There was no foreground window, and no window could be seen on the
    /// screen either.
    NoWindowsOnScreen,
}

impl UnknownCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotLookedAt => "not_looked_at",
            Self::NoForegroundWindow => "no_foreground_window",
            Self::NotIdentifiedYet => "not_identified_yet",
            Self::NoProgramName => "no_program_name",
            Self::UnnamedWindowOnScreen => "unnamed_window_on_screen",
            Self::NoWindowsOnScreen => "no_windows_on_screen",
        }
    }
}

/// What the video thread does with the frame slot it is about to fill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoGate {
    /// Encode the captured frame.
    Show,
    /// There is no foreground window for a moment, or one that cannot be
    /// judged yet (see [`NO_FOREGROUND_GRACE`]): encode again what the previous slot
    /// showed and keep the newest captured frame for when a look at the
    /// foreground has found it clear.
    Hold,
    /// Encode a black frame. With `fresh_after`, the reason for the
    /// redaction is gone since that time: call
    /// [`Redactor::video_resumed`] once a frame captured at or after it is
    /// at hand, or [`VIDEO_RESUME_GRACE`] later with the newest frame.
    Black { fresh_after: Option<Hns> },
}

/// Whether a key or mouse event is written to the event stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputVerdict {
    Record,
    Redact,
}

/// What the audio thread needs to know to decide about a packet by the
/// time it was captured rather than the time it is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioGate {
    /// A redaction of scope `all` is open (or nothing was observed yet).
    pub redacted: bool,
    /// Since when the screen has been clear; `None` while it is not.
    pub clear_since: Option<Hns>,
    /// When this was asked.
    pub now: Hns,
}

impl AudioGate {
    /// Must a packet captured at `start` be silent? `None`: its capture
    /// time is not known, and it is taken to be as old as it can be.
    ///
    /// A packet is recorded only if it was captured after the last
    /// redaction ended, plus [`AUDIO_TAIL`]. When it is read does not
    /// matter: a packet captured inside a redaction and read after it
    /// (the reader was held up) is silent all the same.
    pub fn mutes(&self, start: Option<Hns>) -> bool {
        let start = start.unwrap_or(self.now - AUDIO_BUFFER);
        match self.clear_since {
            Some(since) if !self.redacted => start < since + AUDIO_TAIL,
            _ => true,
        }
    }
}

/// Whether the keyboard focus is in a password field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusState {
    NotSecure,
    Secure,
    Unknown,
}

/// A focus query in flight. Its answer only counts if nothing invalidated
/// the focus state while it ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FocusQuery {
    epoch: u64,
}

/// What is known about the keyboard focus, and since when.
#[derive(Debug, Default)]
struct FocusTracker {
    /// Counts the things that may have moved the focus.
    epoch: u64,
    /// No query may start before this.
    settle_until: Hns,
    /// The last accepted answer: the epoch it belongs to, when it
    /// arrived, and what it said (`None`: the query failed).
    answer: Option<(u64, Hns, Option<bool>)>,
}

impl FocusTracker {
    fn invalidate(&mut self, t: Hns, settle: bool) {
        self.epoch += 1;
        if settle {
            self.settle_until = self.settle_until.max(t + FOCUS_SETTLE);
        }
    }

    fn begin(&self, t: Hns) -> Result<FocusQuery, Hns> {
        if t < self.settle_until {
            Err(self.settle_until)
        } else {
            Ok(FocusQuery { epoch: self.epoch })
        }
    }

    fn answer(&mut self, q: FocusQuery, t: Hns, secure: Option<bool>) {
        if q.epoch == self.epoch {
            self.answer = Some((q.epoch, t, secure));
        }
    }

    fn state(&self, t: Hns) -> FocusState {
        match self.answer {
            Some((epoch, at, Some(secure))) if epoch == self.epoch && t - at <= FOCUS_FRESH => {
                if secure {
                    FocusState::Secure
                } else {
                    FocusState::NotSecure
                }
            }
            _ => FocusState::Unknown,
        }
    }
}

/// Redacted input waiting to be written as one `input_redacted` event.
#[derive(Debug, Clone, Copy)]
struct Marker {
    start: Hns,
    last: Hns,
    keys: u32,
    pointer: u32,
}

fn remove(list: &mut Vec<u32>, vk: u32) -> bool {
    match list.iter().position(|k| *k == vk) {
        Some(at) => {
            list.swap_remove(at);
            true
        }
        None => false,
    }
}

/// Returns true if `vk` was not in the list yet.
fn insert(list: &mut Vec<u32>, vk: u32) -> bool {
    if list.contains(&vk) {
        return false;
    }
    if list.len() >= MAX_HELD_KEYS {
        list.remove(0);
    }
    list.push(vk);
    true
}

/// Keys that usually move the keyboard focus to another control: Tab,
/// Enter and Escape.
pub fn moves_focus(vk: u32) -> bool {
    matches!(vk, 0x09 | 0x0D | 0x1B)
}

/// A window and the verdict of the rules on it.
#[derive(Debug)]
struct Judged {
    exe: String,
    title: String,
    title_cut: bool,
    owner_title: Option<String>,
    verdict: Option<RedactionReason>,
}

impl Judged {
    fn is(&self, w: &WindowInfo<'_>) -> bool {
        self.exe == w.exe
            && self.title == w.title
            && self.title_cut == w.title_cut
            && self.owner_title.as_deref() == w.owner_title
    }
}

/// The redaction state of one recording session. See the module text.
#[derive(Debug)]
pub struct Redactor {
    rules: RedactionRules,
    /// The foreground has been looked at at least once.
    observed: bool,
    locked: bool,
    /// Why the foreground window of the last observation may not be
    /// recorded; `None` if it may.
    app: Option<RedactionReason>,
    /// Since when there has been no foreground window.
    no_foreground_since: Option<Hns>,
    /// There is no foreground window and the grace has not run out: the
    /// last verdict stands, and the video shows nothing new.
    holding: bool,
    /// The last window judged and the verdict on it, valid for the
    /// current rules.
    judged: Option<Judged>,
    /// The open redaction.
    span: Option<RedactionReason>,
    /// When the open redaction started, for the diagnostic log.
    span_start: Hns,
    /// Why the window in front cannot be judged, while that is so.
    unknown: Option<UnknownCause>,
    /// The last time input was counted instead of recorded.
    last_redacted_input: Hns,
    /// Time of the latest event written.
    last_event: Hns,
    /// Since when the screen has been clear (no redaction of scope `all`
    /// open); `None` while one is, or before the first observation.
    clear_since: Option<Hns>,
    /// The open redaction blacks the video and its cause is gone since
    /// this time; it ends when the video thread says it has a frame.
    clearing: Option<Hns>,
    /// A video thread ends redactions of scope `all`. Without one they
    /// end when their cause does.
    video: bool,
    /// Keys are being logged (hooks installed and not paused).
    keys_logging: bool,
    focus: FocusTracker,
    /// Keys whose press was recorded: their release is recorded too.
    clear_down: Vec<u32>,
    /// Keys whose press was redacted: their release is never recorded.
    redacted_down: Vec<u32>,
    marker: Option<Marker>,
    spans: u64,
}

impl Redactor {
    /// `video`: a video thread calls [`Redactor::video_resumed`].
    /// `keys_logging`: key events are being recorded right now.
    pub fn new(rules: RedactionRules, video: bool, keys_logging: bool) -> Self {
        Self {
            rules,
            observed: false,
            locked: false,
            app: None,
            no_foreground_since: None,
            holding: false,
            judged: None,
            span: None,
            span_start: 0,
            unknown: None,
            last_redacted_input: 0,
            last_event: 0,
            clear_since: None,
            clearing: None,
            video,
            keys_logging,
            focus: FocusTracker::default(),
            clear_down: Vec::new(),
            redacted_down: Vec::new(),
            marker: None,
            spans: 0,
        }
    }

    /// The reason of the open redaction, if one is open.
    pub fn active(&self) -> Option<RedactionReason> {
        self.span
    }

    /// Redactions started so far.
    pub fn spans(&self) -> u64 {
        self.spans
    }

    fn all_span(&self) -> bool {
        self.span.is_some_and(|r| r.scope() != RedactionScope::Keys)
    }

    /// True while video must be black, audio silent and no input recorded:
    /// a redaction of scope `all` is open, or nothing has been observed yet.
    pub fn screen_redacted(&self) -> bool {
        !self.observed || self.all_span()
    }

    /// Why the screen may not be recorded right now, if it may not.
    fn screen_target(&self) -> Option<RedactionReason> {
        if self.locked {
            Some(RedactionReason::SecureDesktop)
        } else if !self.observed {
            Some(RedactionReason::UnknownApp)
        } else {
            self.app
        }
    }

    fn start_span(&mut self, reason: RedactionReason, t: Hns, out: &mut Vec<InputEvent>) {
        self.span = Some(reason);
        self.span_start = t;
        self.clearing = None;
        self.spans += 1;
        let cause = match reason {
            RedactionReason::UnknownApp => {
                self.unknown.unwrap_or(UnknownCause::NotLookedAt).as_str()
            }
            _ => "",
        };
        tracing::info!(
            reason = reason.as_str(),
            scope = reason.scope().as_str(),
            cause,
            t_ms = t / HNS_PER_MS,
            "redaction started"
        );
        self.last_event = self.last_event.max(t);
        out.push(InputEvent {
            t_hns: t,
            kind: InputEventKind::RedactionStarted {
                reason,
                scope: reason.scope(),
                continued: false,
            },
        });
    }

    /// Keep `clear_since` in line with the open redaction. `t`: when the
    /// screen became clear, if it just did.
    fn note_screen(&mut self, t: Hns) {
        if self.screen_redacted() {
            self.clear_since = None;
        } else if self.clear_since.is_none() {
            self.clear_since = Some(t);
        }
    }

    fn end_span(&mut self, t: Hns, out: &mut Vec<InputEvent>) {
        self.flush_marker(t, out);
        self.clearing = None;
        if let Some(reason) = self.span.take() {
            tracing::info!(
                reason = reason.as_str(),
                scope = reason.scope().as_str(),
                lasted_ms = (t - self.span_start).max(0) / HNS_PER_MS,
                t_ms = t / HNS_PER_MS,
                "redaction ended"
            );
            self.last_event = self.last_event.max(t);
            out.push(InputEvent {
                t_hns: t,
                kind: InputEventKind::RedactionEnded {
                    reason,
                    scope: reason.scope(),
                },
            });
        }
    }

    fn flush_marker(&mut self, t: Hns, out: &mut Vec<InputEvent>) {
        let Some(m) = self.marker.take() else {
            return;
        };
        if m.keys == 0 && m.pointer == 0 {
            return;
        }
        self.last_event = self.last_event.max(t.max(m.last));
        out.push(InputEvent {
            t_hns: t.max(m.last),
            kind: InputEventKind::InputRedacted {
                start_hns: m.start,
                duration_hns: (m.last - m.start).max(0),
                keys: m.keys,
                pointer: m.pointer,
            },
        });
    }

    fn count(&mut self, t: Hns, keys: u32, pointer: u32) {
        // Counts belong to a redaction a reader can see.
        if self.span.is_none() || !self.keys_logging {
            return;
        }
        self.last_redacted_input = self.last_redacted_input.max(t);
        let m = self.marker.get_or_insert(Marker {
            start: t,
            last: t,
            keys: 0,
            pointer: 0,
        });
        m.last = m.last.max(t);
        m.keys = m.keys.saturating_add(keys);
        m.pointer = m.pointer.saturating_add(pointer);
    }

    /// Bring the open redaction in line with what the screen calls for.
    fn reconcile(&mut self, t: Hns, out: &mut Vec<InputEvent>) {
        self.reconcile_screen(t, out);
        self.note_screen(t);
    }

    fn reconcile_screen(&mut self, t: Hns, out: &mut Vec<InputEvent>) {
        match self.screen_target() {
            Some(want) => {
                // Whatever was about to end does not.
                self.clearing = None;
                if self.span != Some(want) {
                    self.end_span(t, out);
                    self.start_span(want, t, out);
                }
            }
            None if self.all_span() => {
                if !self.video {
                    self.end_span(t, out);
                    self.reconcile_keys(t, out);
                } else if self.clearing.is_none() {
                    self.clearing = Some(t);
                }
            }
            None => self.reconcile_keys(t, out),
        }
    }

    /// Open or close a redaction of scope `keys` as the focus state asks.
    /// Only called while no redaction of scope `all` is open.
    fn reconcile_keys(&mut self, t: Hns, out: &mut Vec<InputEvent>) {
        if !self.keys_logging {
            if self.span.is_some() {
                self.end_span(t, out);
            }
            return;
        }
        match self.focus.state(t) {
            FocusState::Secure => {
                if self.span != Some(RedactionReason::PasswordField) {
                    self.end_span(t, out);
                    self.start_span(RedactionReason::PasswordField, t, out);
                }
            }
            FocusState::NotSecure => {
                if self.span.is_some() {
                    self.end_span(t, out);
                }
            }
            // Nothing is opened for an unknown focus until a key is
            // pressed, and nothing that is open is closed on a guess.
            FocusState::Unknown => {}
        }
    }

    /// The foreground was looked at. `window_changed`: it is another
    /// window than at the previous observation.
    pub fn observe_foreground(
        &mut self,
        t: Hns,
        foreground: Foreground<'_>,
        window_changed: bool,
        out: &mut Vec<InputEvent>,
    ) {
        let first = !self.observed;
        self.observed = true;
        let since = self.no_foreground_since.take();
        self.holding = false;
        if foreground == Foreground::Unresolved {
            // Keys go to a window nobody has judged: until it is, the
            // focus counts as unknown, whatever was answered meanwhile.
            self.focus.invalidate(t, false);
        }
        self.unknown = match foreground {
            Foreground::None => Some(UnknownCause::NoForegroundWindow),
            Foreground::Unresolved => Some(UnknownCause::NotIdentifiedYet),
            Foreground::Unknown => Some(UnknownCause::NoProgramName),
            Foreground::OnScreen(v) if v.windows == 0 => Some(UnknownCause::NoWindowsOnScreen),
            Foreground::OnScreen(_) => Some(UnknownCause::UnnamedWindowOnScreen),
            _ => None,
        };
        self.app = match foreground {
            Foreground::None | Foreground::Unresolved | Foreground::OnScreen(_) => {
                let since = since.unwrap_or(t);
                self.no_foreground_since = Some(since);
                if first || t - since >= NO_FOREGROUND_GRACE {
                    match foreground {
                        Foreground::OnScreen(verdict) if !first => verdict.reason,
                        _ => Some(RedactionReason::UnknownApp),
                    }
                } else {
                    // The verdict on the window that was there stands,
                    // for what was already seen of the screen. Nothing
                    // new is shown until a window is in front.
                    self.holding = true;
                    self.app
                }
            }
            Foreground::Unknown => Some(RedactionReason::UnknownApp),
            Foreground::SecureDesktop => Some(RedactionReason::SecureDesktop),
            Foreground::Window(w) => self.judge(&w),
        };
        if window_changed {
            self.focus.invalidate(t, false);
        }
        self.reconcile(t, out);
    }

    /// There has been no foreground window for longer than
    /// [`NO_FOREGROUND_GRACE`] at `t`: what is on the screen is judged
    /// instead ([`Foreground::OnScreen`]).
    pub fn no_foreground_grace_over(&self, t: Hns) -> bool {
        self.no_foreground_since
            .is_some_and(|since| t - since >= NO_FOREGROUND_GRACE)
    }

    /// The verdict of the rules on every window that can be seen, for
    /// [`Foreground::OnScreen`]: `None` when all of them may be recorded,
    /// else the reason of the first that may not. A window whose program
    /// could not be named (an empty `exe`) is
    /// [`RedactionReason::UnknownApp`], and so is a screen with no window
    /// at all.
    pub fn judge_on_screen<'w>(
        &self,
        windows: impl IntoIterator<Item = WindowInfo<'w>>,
    ) -> OnScreenVerdict {
        let mut judged = 0;
        for w in windows {
            judged += 1;
            if let Some(reason) = self.rules.verdict(Some(&w)) {
                return OnScreenVerdict {
                    reason: Some(reason),
                    windows: judged,
                };
            }
        }
        OnScreenVerdict {
            reason: (judged == 0).then_some(RedactionReason::UnknownApp),
            windows: judged,
        }
    }

    /// The verdict of the rules on a window. The same window is asked
    /// about for every video frame, every audio read and every key, so
    /// the answer for the last one is kept until the window, its title or
    /// the rules change.
    fn judge(&mut self, w: &WindowInfo<'_>) -> Option<RedactionReason> {
        if let Some(j) = self.judged.as_ref().filter(|j| j.is(w)) {
            return j.verdict;
        }
        let verdict = self.rules.verdict(Some(w));
        self.judged = Some(Judged {
            exe: w.exe.to_string(),
            title: w.title.to_string(),
            title_cut: w.title_cut,
            owner_title: w.owner_title.map(str::to_string),
            verdict,
        });
        verdict
    }

    /// The workstation was locked or unlocked.
    pub fn set_locked(&mut self, t: Hns, locked: bool, out: &mut Vec<InputEvent>) {
        if self.locked == locked {
            return;
        }
        self.locked = locked;
        // Key releases do not arrive while locked.
        self.clear_down.clear();
        self.redacted_down.clear();
        self.focus.invalidate(t, false);
        self.reconcile(t, out);
    }

    /// Replace the rules. They take effect at the next
    /// [`Redactor::observe_foreground`], which the caller makes at once.
    pub fn set_rules(&mut self, rules: RedactionRules) {
        self.rules = rules;
        // Judged by the old rules.
        self.judged = None;
    }

    /// Key logging was paused or resumed (or hooks are not installed).
    /// While it is off no redaction of scope `keys` exists: there is
    /// nothing to redact, and saying that a password field has the focus
    /// would be recording something about the person.
    pub fn set_keys_logging(&mut self, t: Hns, on: bool, out: &mut Vec<InputEvent>) {
        if self.keys_logging == on {
            return;
        }
        if !on {
            self.flush_marker(t, out);
            if self.span.is_some() && !self.all_span() {
                self.end_span(t, out);
            }
            self.clear_down.clear();
            self.redacted_down.clear();
        }
        self.keys_logging = on;
        if on {
            // Whatever was known is from before the pause.
            self.focus.invalidate(t, false);
        }
    }

    /// See [`VideoGate`].
    pub fn video_gate(&self) -> VideoGate {
        if !self.observed {
            VideoGate::Black { fresh_after: None }
        } else if self.all_span() {
            VideoGate::Black {
                fresh_after: self.clearing,
            }
        } else if self.holding {
            VideoGate::Hold
        } else {
            VideoGate::Show
        }
    }

    /// See [`AudioGate`].
    pub fn audio_gate(&self, t: Hns) -> AudioGate {
        AudioGate {
            redacted: self.screen_redacted(),
            clear_since: self.clear_since,
            now: t,
        }
    }

    /// The video thread has a frame that is safe to show (see
    /// [`VideoGate::Black`]) and is about to encode it for the slot at
    /// `slot_pts`. Returns true if the frame may be shown: the redaction
    /// ended here, or none is open. False if the cause came back in the
    /// meantime.
    ///
    /// The redaction ends at the slot's time, not at `t`, the later moment
    /// this is called: the frame that is shown lies at `slot_pts` on the
    /// recording's timeline, and no clear frame may sit inside a span
    /// that says the video is black. It never ends before its cause was
    /// seen to be gone, before the last input that was counted instead of
    /// recorded, or before an event that is already written.
    pub fn video_resumed(&mut self, t: Hns, slot_pts: Hns, out: &mut Vec<InputEvent>) -> bool {
        if let (Some(cleared), true) = (self.clearing, self.all_span()) {
            let end = slot_pts
                .max(cleared)
                .max(self.last_redacted_input)
                .max(self.last_event)
                .min(t);
            self.end_span(end, out);
            self.note_screen(end);
            self.reconcile_keys(t, out);
        }
        !self.screen_redacted()
    }

    /// Something may have moved the keyboard focus. With `settle`, it was
    /// the person's own input, which the application has yet to act on.
    pub fn focus_invalidate(&mut self, t: Hns, settle: bool) {
        self.focus.invalidate(t, settle);
    }

    /// Whether anyone needs to know about the focus right now.
    pub fn focus_wanted(&self) -> bool {
        self.keys_logging
    }

    /// Start a focus query. `Err(until)`: not before `until`.
    pub fn focus_begin(&self, t: Hns) -> Result<FocusQuery, Hns> {
        self.focus.begin(t)
    }

    /// The answer to a query: `Some(true)` the focus is in a password
    /// field, `Some(false)` it is known not to be, `None` the query failed.
    pub fn focus_answer(
        &mut self,
        q: FocusQuery,
        t: Hns,
        secure: Option<bool>,
        out: &mut Vec<InputEvent>,
    ) {
        self.focus.answer(q, t, secure);
        if self.observed && !self.all_span() && self.screen_target().is_none() {
            self.reconcile_keys(t, out);
        }
    }

    pub fn focus_state(&self, t: Hns) -> FocusState {
        self.focus.state(t)
    }

    /// A press that is not recorded.
    fn redact_press(&mut self, t: Hns, vk: u32) -> InputVerdict {
        if self.clear_down.contains(&vk) {
            // Still held from a press that was recorded: this is its
            // auto-repeat. Not recorded, and the key stays on the books
            // so that its release is (see `key_verdict`).
            return InputVerdict::Redact;
        }
        // An auto-repeat is the same press.
        if insert(&mut self.redacted_down, vk) {
            self.count(t, 1, 0);
        }
        InputVerdict::Redact
    }

    /// Keys that are no longer held, whatever the books say: `is_down`
    /// reads the keyboard. A release that never reached the recorder (the
    /// hooks were blind, the workstation was locked) would otherwise
    /// leave its key on the books, and the release of a later press of
    /// the same key, made during a redaction, would be recorded.
    pub fn forget_released(&mut self, is_down: impl Fn(u32) -> bool) {
        self.clear_down.retain(|vk| is_down(*vk));
        self.redacted_down.retain(|vk| is_down(*vk));
    }

    /// A key went down or up while keys are being logged.
    pub fn key(&mut self, t: Hns, vk: u32, down: bool, out: &mut Vec<InputEvent>) -> InputVerdict {
        if !self.keys_logging {
            return InputVerdict::Redact;
        }
        let verdict = self.key_verdict(t, vk, down, out);
        if down && moves_focus(vk) {
            // Judged by where the focus was; what follows is judged by
            // where it went, once that is known.
            self.focus.invalidate(t, true);
        }
        verdict
    }

    fn key_verdict(
        &mut self,
        t: Hns,
        vk: u32,
        down: bool,
        out: &mut Vec<InputEvent>,
    ) -> InputVerdict {
        if !down {
            // A release tells nothing its press did not: it follows the
            // press. This keeps a Shift held across a click whole, and
            // keeps the last character of a password from showing up as
            // a release after the focus has moved on. It holds during a
            // redaction of everything as well: a key whose press is in
            // the recording is never left down in it.
            if remove(&mut self.redacted_down, vk) {
                return InputVerdict::Redact;
            }
            if remove(&mut self.clear_down, vk) {
                return InputVerdict::Record;
            }
            // No press on the books: it was made before the recording
            // or before releases were lost (a lock, blind hooks), and
            // may have been one that was not recorded. Dropped.
            return InputVerdict::Redact;
        }
        if self.screen_redacted() {
            return self.redact_press(t, vk);
        }
        match self.focus.state(t) {
            FocusState::NotSecure => {
                remove(&mut self.redacted_down, vk);
                insert(&mut self.clear_down, vk);
                InputVerdict::Record
            }
            FocusState::Secure => {
                self.reconcile_keys(t, out);
                self.redact_press(t, vk)
            }
            FocusState::Unknown => {
                if self.span.is_none() {
                    self.start_span(RedactionReason::UnknownFocus, t, out);
                }
                self.redact_press(t, vk)
            }
        }
    }

    /// A mouse button, wheel or move event while input is being logged.
    /// `counted`: a button press or a wheel step.
    pub fn pointer(&mut self, t: Hns, counted: bool) -> InputVerdict {
        if self.screen_redacted() {
            if counted {
                self.count(t, 0, 1);
            }
            InputVerdict::Redact
        } else {
            InputVerdict::Record
        }
    }

    /// The recording is ending: write the counts not yet written. An
    /// open redaction stays open; a reader treats it as lasting to the end.
    pub fn finish(&mut self, t: Hns, out: &mut Vec<InputEvent>) {
        self.flush_marker(t, out);
    }

    /// Time passed. Writes counts that have waited long enough and
    /// follows the focus state.
    pub fn tick(&mut self, t: Hns, out: &mut Vec<InputEvent>) {
        if self.marker.is_some_and(|m| t - m.start >= MARKER_WINDOW) {
            self.flush_marker(t, out);
        }
        if self.observed && !self.all_span() && self.screen_target().is_none() {
            self.reconcile_keys(t, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use segcap_core::redaction::AppRule;

    const MS: Hns = HNS_PER_MS;
    const SECRET_TITLE: &str = "Vault of Anna - 1Password";

    fn editor() -> Foreground<'static> {
        Foreground::Window(WindowInfo::new("Resolve.exe", "Project 7"))
    }

    fn vault() -> Foreground<'static> {
        Foreground::Window(WindowInfo::new("1Password.exe", SECRET_TITLE))
    }

    fn started(reason: RedactionReason) -> InputEventKind {
        InputEventKind::RedactionStarted {
            reason,
            scope: reason.scope(),
            continued: false,
        }
    }

    fn ended(reason: RedactionReason) -> InputEventKind {
        InputEventKind::RedactionEnded {
            reason,
            scope: reason.scope(),
        }
    }

    fn kinds(out: &[InputEvent]) -> Vec<InputEventKind> {
        out.iter().map(|e| e.kind.clone()).collect()
    }

    /// A redactor that has seen the editor in front and knows the focus
    /// is not in a password field.
    fn clear_redactor(video: bool) -> Redactor {
        let mut r = Redactor::new(RedactionRules::default(), video, true);
        let mut out = Vec::new();
        r.observe_foreground(0, editor(), true, &mut out);
        let q = r.focus_begin(0).unwrap();
        r.focus_answer(q, 0, Some(false), &mut out);
        assert!(out.is_empty());
        assert_eq!(r.video_gate(), VideoGate::Show);
        r
    }

    fn answer(r: &mut Redactor, t: Hns, secure: Option<bool>, out: &mut Vec<InputEvent>) {
        let q = r.focus_begin(t).expect("no settle time is running");
        r.focus_answer(q, t, secure, out);
    }

    #[test]
    fn an_app_user_model_id_names_a_package_family_and_an_application() {
        assert_eq!(
            split_app_user_model_id("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"),
            Some(("Microsoft.WindowsCalculator_8wekyb3d8bbwe", "App"))
        );
        // Desktop programs set IDs of their own, without a package.
        assert_eq!(split_app_user_model_id("Microsoft.Windows.Explorer"), None);
        assert_eq!(split_app_user_model_id("!App"), None);
        assert_eq!(split_app_user_model_id("Family!"), None);
    }

    #[test]
    fn the_manifest_names_the_executable_of_the_application() {
        // Shortened from Calculator's AppxManifest.xml.
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<Package xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10" xmlns:uap="http://schemas.microsoft.com/appx/manifest/uap/windows10" IgnorableNamespaces="uap">
  <Identity Name="Microsoft.WindowsCalculator" Publisher="CN=Microsoft Corporation" Version="11.2502.2.0" ProcessorArchitecture="x64" />
  <Applications>
    <Application Id="Widget" Executable="Helper\Widget.exe" EntryPoint="Widget.App" />
    <Application Id="App" Executable="CalculatorApp.exe" EntryPoint="CalculatorApp.App">
      <uap:VisualElements DisplayName="ms-resource:AppStoreName" Description="x &gt; y" />
    </Application>
  </Applications>
</Package>"#;
        assert_eq!(
            manifest_executable(xml, "App").as_deref(),
            Some("CalculatorApp.exe")
        );
        // A path in the package: the file name is what a rule names.
        assert_eq!(
            manifest_executable(xml, "widget").as_deref(),
            Some("Widget.exe")
        );
        assert_eq!(manifest_executable(xml, "Other"), None);
    }

    #[test]
    fn an_application_without_an_executable_is_not_named() {
        let hosted = r#"<Applications><uap10:Application Id='App' uap10:HostId="Python" uap10:Parameters="app.py"/></Applications>"#;
        assert_eq!(manifest_executable(hosted, "App"), None);
        // Prefixed elements count; quotes of either kind, a `>` inside a
        // value and entities are handled.
        let odd = r#"<m:Application Note="a > b" Id='App' Executable='Tom&amp;Jerry.exe'>"#;
        assert_eq!(
            manifest_executable(odd, "App").as_deref(),
            Some("Tom&Jerry.exe")
        );
        assert_eq!(manifest_executable("", "App"), None);
        assert_eq!(
            manifest_executable("<Application Id=\"App\" Executable=", "App"),
            None
        );
    }

    #[test]
    fn of_several_packages_the_newest_one_names_the_application() {
        let old = "Contoso.Notes_1.9.0.0_x64__abcdefghjkmnp";
        let new = "Contoso.Notes_1.10.0.0_x64__abcdefghjkmnp";
        let arm = "Contoso.Notes_1.10.0.0_arm64__abcdefghjkmnp";
        let res = "Contoso.Notes_1.10.0.0_neutral_split.scale-200_abcdefghjkmnp";
        assert_eq!(package_version(new), Some([1, 10, 0, 0]));
        assert_eq!(package_version("Contoso.Notes"), None);
        assert_eq!(package_version("Contoso.Notes_1.2.3_x64__p"), None);
        // An update renamed the executable: the newer package decides,
        // whatever order the packages come in.
        for order in [
            [(old, Some("Notes.exe")), (new, Some("NotesApp.exe"))],
            [(new, Some("NotesApp.exe")), (old, Some("Notes.exe"))],
        ] {
            assert_eq!(
                choose_package_executable(order).as_deref(),
                Some("NotesApp.exe")
            );
        }
        // Resource packages do not have the application.
        assert_eq!(
            choose_package_executable([(res, None), (new, Some("NotesApp.exe"))]).as_deref(),
            Some("NotesApp.exe")
        );
        // Two packages of the same version that agree, and that do not.
        assert_eq!(
            choose_package_executable([(new, Some("NotesApp.exe")), (arm, Some("notesapp.EXE"))])
                .as_deref(),
            Some("NotesApp.exe")
        );
        assert_eq!(
            choose_package_executable([(new, Some("NotesApp.exe")), (arm, Some("Other.exe"))]),
            None
        );
        // A version that cannot be read, and nothing at all.
        assert_eq!(
            choose_package_executable([("odd", Some("Odd.exe")), (new, Some("NotesApp.exe"))]),
            None
        );
        assert_eq!(choose_package_executable([(res, None)]), None);
    }

    /// An application in a comment or a CDATA section is not one: only the
    /// one in the markup names the executable.
    #[test]
    fn applications_in_comments_do_not_count() {
        let xml = r#"<Applications>
  <!-- <Application Id="App" Executable="Old.exe"> -->
  <![CDATA[ <Application Id="App" Executable="Cdata.exe"> ]]>
  <!--><Application Id="App" Executable="Tricky.exe"/>-->
  <Application Id="App" Executable="New.exe"/>
</Applications>"#;
        assert_eq!(manifest_executable(xml, "App").as_deref(), Some("New.exe"));
        // Only commented out: no application.
        let gone = r#"<!-- <Application Id="App" Executable="Old.exe"/> -->"#;
        assert_eq!(manifest_executable(gone, "App"), None);
        // A comment that never ends hides the rest.
        let open = r#"<!-- <Application Id="App" Executable="Old.exe"/>"#;
        assert_eq!(manifest_executable(open, "App"), None);
    }

    /// Every application of a manifest, each with the executable
    /// `manifest_executable` names for it.
    #[test]
    fn every_application_of_a_manifest_is_listed_as_manifest_executable_names_it() {
        let xml = r#"<Package><Applications>
  <!-- <Application Id="Hidden" Executable="Hidden.exe"/> -->
  <uap:Application Id="App" Executable="bin\Notes.exe" EntryPoint="Windows.FullTrustApplication"/>
  <Application Id="Widget" EntryPoint="Notes.Widget"/>
  <Application Id="Quote" Executable="A&amp;B.exe"/>
  <Application Id="app" Executable="Second.exe"/>
</Applications></Package>"#;
        let apps = manifest_applications(xml);
        let ids: Vec<&str> = apps.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["App", "Widget", "Quote", "app"]);
        assert_eq!(apps[0].1.as_deref(), Some("Notes.exe"));
        assert_eq!(apps[1].1, None);
        assert_eq!(apps[2].1.as_deref(), Some("A&B.exe"));
        // The first application with an id counts, without regard to case.
        for (id, _) in &apps {
            let first = apps
                .iter()
                .find(|(i, _)| i.eq_ignore_ascii_case(id))
                .and_then(|(_, e)| e.clone());
            assert_eq!(manifest_executable(xml, id), first, "{id}");
        }
        assert_eq!(manifest_executable(xml, "Hidden"), None);
        assert!(manifest_applications("").is_empty());
    }

    #[test]
    fn nothing_is_clear_before_the_first_observation() {
        let mut r = Redactor::new(RedactionRules::default(), true, true);
        let mut out = Vec::new();
        assert_eq!(r.video_gate(), VideoGate::Black { fresh_after: None });
        assert!(r.screen_redacted());
        assert_eq!(r.key(1, 65, true, &mut out), InputVerdict::Redact);
        assert_eq!(r.pointer(2, true), InputVerdict::Redact);
        r.tick(3, &mut out);
        // Nothing was started, so nothing is announced or counted.
        assert!(out.is_empty());
        assert_eq!(r.active(), None);

        // A clear first look shows the first frame; nothing to wait for.
        r.observe_foreground(4, editor(), true, &mut out);
        assert!(out.is_empty());
        assert_eq!(r.video_gate(), VideoGate::Show);
        assert!(!r.screen_redacted());
    }

    #[test]
    fn a_blocked_first_look_starts_redacted() {
        let mut r = Redactor::new(RedactionRules::default(), true, true);
        let mut out = Vec::new();
        r.observe_foreground(5, vault(), true, &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::BlockedApp)]);
        assert_eq!(out[0].t_hns, 5);
        assert_eq!(r.video_gate(), VideoGate::Black { fresh_after: None });
    }

    #[test]
    fn a_blocked_app_blacks_the_video_from_the_observation_on() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        r.observe_foreground(100, vault(), true, &mut out);
        // Known at 100: the gate is black for whatever is encoded next.
        assert_eq!(r.video_gate(), VideoGate::Black { fresh_after: None });
        assert!(r.screen_redacted());
        assert_eq!(r.active(), Some(RedactionReason::BlockedApp));
        assert_eq!(kinds(&out), vec![started(RedactionReason::BlockedApp)]);
        assert_eq!(out[0].t_hns, 100);
        // Seeing it again changes nothing.
        r.observe_foreground(200, vault(), false, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(r.spans(), 1);
    }

    #[test]
    fn the_redaction_ends_when_the_video_has_a_frame_not_when_the_cause_goes() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        r.observe_foreground(100, vault(), true, &mut out);
        out.clear();

        // The editor is back in front at 500. The video is still black,
        // and so is everything else: no event says otherwise yet.
        r.observe_foreground(500, editor(), true, &mut out);
        assert!(out.is_empty());
        assert_eq!(
            r.video_gate(),
            VideoGate::Black {
                fresh_after: Some(500)
            }
        );
        assert!(r.screen_redacted());
        assert_eq!(r.key(510, 65, true, &mut out), InputVerdict::Redact);
        // The time the cause went is kept, however often it is looked at.
        r.observe_foreground(600, editor(), false, &mut out);
        assert_eq!(
            r.video_gate(),
            VideoGate::Black {
                fresh_after: Some(500)
            }
        );

        // A frame from after 500 is there at 640.
        assert!(r.video_resumed(640, 640, &mut out));
        assert_eq!(
            kinds(&out),
            vec![
                InputEventKind::InputRedacted {
                    start_hns: 510,
                    duration_hns: 0,
                    keys: 1,
                    pointer: 0
                },
                ended(RedactionReason::BlockedApp)
            ]
        );
        assert_eq!(out[1].t_hns, 640);
        assert_eq!(r.video_gate(), VideoGate::Show);
        assert!(!r.screen_redacted());
    }

    #[test]
    fn a_cause_that_returns_before_the_video_resumed_keeps_the_redaction() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        r.observe_foreground(100, vault(), true, &mut out);
        r.observe_foreground(500, editor(), true, &mut out);
        r.observe_foreground(520, vault(), true, &mut out);
        assert_eq!(out.len(), 1, "one start, nothing else: {out:?}");
        assert_eq!(r.video_gate(), VideoGate::Black { fresh_after: None });
        // The video thread decided on the old answer; it is told no.
        assert!(!r.video_resumed(530, 530, &mut out));
        assert_eq!(out.len(), 1);
        assert_eq!(r.active(), Some(RedactionReason::BlockedApp));
    }

    #[test]
    fn video_resumed_without_a_redaction_is_harmless() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        assert!(r.video_resumed(10, 10, &mut out));
        assert!(out.is_empty());
        let mut unobserved = Redactor::new(RedactionRules::default(), true, true);
        assert!(!unobserved.video_resumed(10, 10, &mut out));
        assert!(out.is_empty());
    }

    #[test]
    fn without_a_video_thread_the_redaction_ends_with_its_cause() {
        let mut r = clear_redactor(false);
        let mut out = Vec::new();
        r.observe_foreground(100, vault(), true, &mut out);
        r.observe_foreground(500, editor(), true, &mut out);
        assert_eq!(
            kinds(&out),
            vec![
                started(RedactionReason::BlockedApp),
                ended(RedactionReason::BlockedApp)
            ]
        );
        assert!(!r.screen_redacted());
    }

    #[test]
    fn an_unknown_foreground_is_redacted_and_says_so() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        r.observe_foreground(100, Foreground::Unknown, true, &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::UnknownApp)]);
        // A window whose process cannot be read is no better.
        let nameless = Foreground::Window(WindowInfo::new("", "Something"));
        r.observe_foreground(110, nameless, true, &mut out);
        assert_eq!(out.len(), 1);
        // Once it is known to be a blocked one, the reason follows.
        r.observe_foreground(120, vault(), true, &mut out);
        assert_eq!(
            kinds(&out[1..]),
            vec![
                ended(RedactionReason::UnknownApp),
                started(RedactionReason::BlockedApp)
            ]
        );
        assert_eq!(r.video_gate(), VideoGate::Black { fresh_after: None });
    }

    #[test]
    fn a_moment_without_a_foreground_window_keeps_the_last_verdict() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        // Mid-switch: nothing is in front for a few frames.
        r.observe_foreground(100 * MS, Foreground::None, true, &mut out);
        r.observe_foreground(150 * MS, Foreground::None, false, &mut out);
        // No redaction starts, but nothing new is shown on the guess
        // that the next window will be a clear one: the video repeats
        // what it showed last.
        assert_eq!(r.video_gate(), VideoGate::Hold);
        assert!(!r.screen_redacted());
        assert!(out.is_empty());
        // The switch ends on a blocked app: black from that observation.
        r.observe_foreground(180 * MS, vault(), true, &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::BlockedApp)]);
        out.clear();
        // Nothing in front while redacted: still redacted.
        r.observe_foreground(200 * MS, Foreground::None, true, &mut out);
        assert!(out.is_empty());
        assert!(r.screen_redacted());
        // Nothing in front for longer than a switch takes: unknown.
        r.observe_foreground(500 * MS, Foreground::None, false, &mut out);
        assert_eq!(
            kinds(&out),
            vec![
                ended(RedactionReason::BlockedApp),
                started(RedactionReason::UnknownApp)
            ]
        );

        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        r.observe_foreground(100 * MS, Foreground::None, true, &mut out);
        r.observe_foreground(299 * MS, Foreground::None, false, &mut out);
        assert!(out.is_empty());
        r.observe_foreground(300 * MS, Foreground::None, false, &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::UnknownApp)]);
        // A window in between starts the wait afresh, and the video
        // shows again as soon as that window is seen to be clear.
        let mut r = clear_redactor(true);
        r.observe_foreground(100 * MS, Foreground::None, true, &mut out);
        assert_eq!(r.video_gate(), VideoGate::Hold);
        r.observe_foreground(200 * MS, editor(), true, &mut out);
        assert_eq!(r.video_gate(), VideoGate::Show);
        out.clear();
        r.observe_foreground(350 * MS, Foreground::None, true, &mut out);
        assert!(out.is_empty());
        assert_eq!(r.video_gate(), VideoGate::Hold);
        // Once the wait is over the hold becomes a redaction.
        r.observe_foreground(550 * MS, Foreground::None, false, &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::UnknownApp)]);
        assert_eq!(r.video_gate(), VideoGate::Black { fresh_after: None });
    }

    /// The shell opening a flyout: no window in front for about half a
    /// second. After the grace the windows on the screen are judged; when
    /// all of them may be recorded nothing is blacked out, when one may
    /// not (or cannot be named) the video is black as before.
    #[test]
    fn without_a_foreground_window_what_is_on_the_screen_decides() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        r.observe_foreground(100 * MS, Foreground::None, true, &mut out);
        assert!(!r.no_foreground_grace_over(299 * MS));
        assert!(r.no_foreground_grace_over(300 * MS));
        let shell = [
            WindowInfo::new("explorer.exe", "Taskbar"),
            WindowInfo::new("ShellExperienceHost.exe", "Notification Centre"),
            WindowInfo::new("Resolve.exe", "Project 7"),
        ];
        let seen = r.judge_on_screen(shell);
        assert_eq!(seen.reason, None);
        r.observe_foreground(300 * MS, Foreground::OnScreen(seen), false, &mut out);
        assert!(out.is_empty(), "{out:?}");
        assert_eq!(r.video_gate(), VideoGate::Show);
        // The flyout takes the front.
        let flyout = WindowInfo::new("ShellExperienceHost.exe", "Notification Centre");
        r.observe_foreground(480 * MS, Foreground::Window(flyout), true, &mut out);
        assert!(out.is_empty());
        assert_eq!(r.video_gate(), VideoGate::Show);

        // A blocked program in sight while nothing is in front.
        let mut r = clear_redactor(true);
        r.observe_foreground(100 * MS, Foreground::None, true, &mut out);
        let with_vault = [
            WindowInfo::new("explorer.exe", "Taskbar"),
            WindowInfo::new("1Password.exe", SECRET_TITLE),
        ];
        let seen = r.judge_on_screen(with_vault);
        assert_eq!(seen.reason, Some(RedactionReason::BlockedApp));
        r.observe_foreground(300 * MS, Foreground::OnScreen(seen), false, &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::BlockedApp)]);
        out.clear();

        // A window on the screen whose program cannot be named, or no
        // window at all: unknown.
        let mut r = clear_redactor(true);
        r.observe_foreground(100 * MS, Foreground::None, true, &mut out);
        let unnamed = [
            WindowInfo::new("explorer.exe", "Taskbar"),
            WindowInfo::new("", ""),
        ];
        let seen = r.judge_on_screen(unnamed);
        assert_eq!(seen.reason, Some(RedactionReason::UnknownApp));
        let nothing = r.judge_on_screen([]);
        assert_eq!(nothing.reason, Some(RedactionReason::UnknownApp));
        assert_eq!(nothing.windows, 0);
        r.observe_foreground(300 * MS, Foreground::OnScreen(seen), false, &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::UnknownApp)]);
        assert_eq!(r.video_gate(), VideoGate::Black { fresh_after: None });
        assert_eq!(r.unknown, Some(UnknownCause::UnnamedWindowOnScreen));
        // The log tells the two apart.
        r.observe_foreground(400 * MS, Foreground::OnScreen(nothing), false, &mut out);
        assert_eq!(r.unknown, Some(UnknownCause::NoWindowsOnScreen));
        assert_eq!(r.video_gate(), VideoGate::Black { fresh_after: None });

        // Within the grace the last frame is held, whatever is seen.
        let mut r = clear_redactor(true);
        out.clear();
        r.observe_foreground(
            100 * MS,
            Foreground::OnScreen(OnScreenVerdict::CLEAR),
            true,
            &mut out,
        );
        assert_eq!(r.video_gate(), VideoGate::Hold);
        assert!(out.is_empty());
        // And a first look with nothing in front is unknown.
        let mut r = Redactor::new(RedactionRules::default(), true, true);
        r.observe_foreground(
            0,
            Foreground::OnScreen(OnScreenVerdict::CLEAR),
            true,
            &mut out,
        );
        assert_eq!(kinds(&out), vec![started(RedactionReason::UnknownApp)]);
    }

    /// The frame of a Store application before its content exists, or an
    /// executable whose long name is not known yet: nothing of it is
    /// shown, and when it stays that way it is an unknown window, with
    /// a blocklist as with an allow list.
    #[test]
    fn a_window_that_cannot_be_judged_yet_is_held_and_then_unknown() {
        for allow_only in [false, true] {
            let mut rules = RedactionRules::default();
            if allow_only {
                rules.allow_only = true;
                // Naming the frame host does not help.
                rules.allowlist = vec![
                    AppRule::parse("Resolve.exe"),
                    AppRule::parse("ApplicationFrameHost.exe"),
                ];
            }
            let mut r = Redactor::new(rules, true, true);
            let mut out = Vec::new();
            r.observe_foreground(0, editor(), true, &mut out);
            let q = r.focus_begin(0).unwrap();
            r.focus_answer(q, 10 * MS, Some(false), &mut out);
            assert_eq!(r.video_gate(), VideoGate::Show);
            assert_eq!(r.key(20 * MS, 0x41, true, &mut out), InputVerdict::Record);
            assert_eq!(r.key(30 * MS, 0x41, false, &mut out), InputVerdict::Record);
            out.clear();

            r.observe_foreground(100 * MS, Foreground::Unresolved, true, &mut out);
            assert_eq!(r.video_gate(), VideoGate::Hold);
            assert!(!r.screen_redacted());
            assert!(out.is_empty());
            // An answer about the focus that arrives now is about a
            // window nobody has judged: a key is not recorded on it.
            if let Ok(q) = r.focus_begin(110 * MS) {
                r.focus_answer(q, 120 * MS, Some(false), &mut out);
            }
            r.observe_foreground(130 * MS, Foreground::Unresolved, false, &mut out);
            assert_eq!(r.key(140 * MS, 0x42, true, &mut out), InputVerdict::Redact);
            assert_eq!(kinds(&out), vec![started(RedactionReason::UnknownFocus)]);
            out.clear();

            r.observe_foreground(299 * MS, Foreground::Unresolved, false, &mut out);
            assert_eq!(r.video_gate(), VideoGate::Hold);
            r.observe_foreground(300 * MS, Foreground::Unresolved, false, &mut out);
            assert_eq!(r.video_gate(), VideoGate::Black { fresh_after: None });
            assert!(r.screen_redacted());
            // (Before these two comes the count of the key left out.)
            assert_eq!(
                kinds(&out)[1..],
                [
                    ended(RedactionReason::UnknownFocus),
                    started(RedactionReason::UnknownApp)
                ],
                "allow_only: {allow_only}"
            );
        }

        // Resolved in time: shown again, and never called a redaction.
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        r.observe_foreground(100 * MS, Foreground::Unresolved, true, &mut out);
        r.observe_foreground(150 * MS, editor(), false, &mut out);
        assert_eq!(r.video_gate(), VideoGate::Show);
        assert!(out.is_empty());
        // Nothing in front and then a window that cannot be judged are
        // one wait, not two.
        r.observe_foreground(200 * MS, Foreground::None, true, &mut out);
        r.observe_foreground(350 * MS, Foreground::Unresolved, true, &mut out);
        assert_eq!(r.video_gate(), VideoGate::Hold);
        r.observe_foreground(400 * MS, Foreground::Unresolved, false, &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::UnknownApp)]);
        // The very first look: nothing was shown before, nothing is now.
        let mut r = Redactor::new(RedactionRules::default(), true, true);
        let mut out = Vec::new();
        r.observe_foreground(0, Foreground::Unresolved, true, &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::UnknownApp)]);
    }

    #[test]
    fn only_a_name_with_a_tilde_is_looked_up_as_a_short_name() {
        assert!(may_be_short_name("1PASSW~1.EXE"));
        assert!(may_be_short_name("PROGRA~2.exe"));
        assert!(!may_be_short_name("1Password.exe"));
        assert!(!may_be_short_name("Resolve.exe"));
        assert!(!may_be_short_name(""));
    }

    #[test]
    fn a_title_is_read_again_until_it_fits_or_counts_as_cut() {
        assert_eq!(title_read(0, 512), TitleRead::Whole);
        assert_eq!(title_read(510, 512), TitleRead::Whole);
        // 511 characters and the terminator fill 512: there may be more.
        assert_eq!(title_read(511, 512), TitleRead::Grow(2048));
        assert_eq!(title_read(512, 512), TitleRead::Grow(2048));
        assert_eq!(title_read(2047, 2048), TitleRead::Grow(8192));
        assert_eq!(title_read(8191, 8192), TitleRead::Grow(TITLE_BUFFER_MAX));
        assert_eq!(
            title_read(TITLE_BUFFER_MAX - 2, TITLE_BUFFER_MAX),
            TitleRead::Whole
        );
        assert_eq!(
            title_read(TITLE_BUFFER_MAX - 1, TITLE_BUFFER_MAX),
            TitleRead::Cut
        );
        // The loop a reader makes of it ends, and a long private window
        // title is read whole.
        let title_len = 700;
        let mut capacity = TITLE_BUFFER_START;
        let mut reads = 0;
        let cut = loop {
            reads += 1;
            let copied = title_len.min(capacity - 1);
            match title_read(copied, capacity) {
                TitleRead::Whole => break false,
                TitleRead::Grow(to) => capacity = to,
                TitleRead::Cut => break true,
            }
        };
        assert_eq!((cut, reads, capacity), (false, 2, 2048));
        let mut capacity = 0;
        let mut reads = 0;
        while let TitleRead::Grow(to) = title_read(usize::MAX - 1, capacity) {
            capacity = to;
            reads += 1;
        }
        assert!(reads < 10);
        assert_eq!(title_read(usize::MAX - 1, capacity), TitleRead::Cut);
    }

    #[test]
    fn a_redaction_ends_at_the_slot_of_the_first_clear_frame() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        r.observe_foreground(100 * MS, vault(), true, &mut out);
        r.observe_foreground(500 * MS, editor(), true, &mut out);
        assert_eq!(
            r.video_gate(),
            VideoGate::Black {
                fresh_after: Some(500 * MS)
            }
        );
        out.clear();
        // The video thread fills the slot at 533 ms and asks at 541 ms.
        // The frame it shows lies at 533 ms in the recording: the
        // redaction is over by then, not 8 ms later.
        assert!(r.video_resumed(541 * MS, 533 * MS, &mut out));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].kind, ended(RedactionReason::BlockedApp));
        assert_eq!(out[0].t_hns, 533 * MS);

        // Never before the cause was seen to be gone: a slot that began
        // before that look is not inside a clear stretch.
        let mut r = clear_redactor(true);
        r.observe_foreground(100 * MS, vault(), true, &mut out);
        r.observe_foreground(500 * MS, editor(), true, &mut out);
        out.clear();
        assert!(r.video_resumed(760 * MS, 490 * MS, &mut out));
        assert_eq!(out[0].t_hns, 500 * MS);

        // Never before input that was counted instead of recorded, and
        // the count comes before the end.
        let mut r = clear_redactor(true);
        r.observe_foreground(100 * MS, vault(), true, &mut out);
        r.observe_foreground(500 * MS, editor(), true, &mut out);
        assert_eq!(r.pointer(540 * MS, true), InputVerdict::Redact);
        out.clear();
        assert!(r.video_resumed(545 * MS, 533 * MS, &mut out));
        assert_eq!(out.len(), 2);
        assert!(matches!(out[0].kind, InputEventKind::InputRedacted { .. }));
        assert_eq!((out[0].t_hns, out[1].t_hns), (540 * MS, 540 * MS));

        // Never after the moment it is asked.
        let mut r = clear_redactor(true);
        r.observe_foreground(100 * MS, vault(), true, &mut out);
        r.observe_foreground(500 * MS, editor(), true, &mut out);
        out.clear();
        assert!(r.video_resumed(520 * MS, 900 * MS, &mut out));
        assert_eq!(out[0].t_hns, 520 * MS);
    }

    #[test]
    fn audio_is_judged_by_when_it_was_captured() {
        // Nothing observed: silent.
        let r = Redactor::new(RedactionRules::default(), true, true);
        assert!(r.audio_gate(0).mutes(Some(0)));

        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        // Clear from the first look at time 0.
        assert!(!r.audio_gate(300 * MS).mutes(Some(250 * MS)));
        r.observe_foreground(1000 * MS, vault(), true, &mut out);
        // While redacted every packet is silent, whenever it was made.
        assert!(r.audio_gate(1010 * MS).mutes(Some(900 * MS)));
        assert!(r.audio_gate(1010 * MS).mutes(Some(1005 * MS)));
        r.observe_foreground(2000 * MS, editor(), true, &mut out);
        assert!(r.audio_gate(2010 * MS).mutes(Some(2005 * MS)));
        assert!(r.video_resumed(2040 * MS, 2033 * MS, &mut out));
        let gate = r.audio_gate(2600 * MS);
        assert_eq!(gate.clear_since, Some(2033 * MS));
        // The reader was held up and reads half a second late: what was
        // captured inside the redaction is silent all the same, and so
        // is what was captured within the tail after it.
        assert!(gate.mutes(Some(1500 * MS)));
        assert!(gate.mutes(Some(2030 * MS)));
        assert!(gate.mutes(Some(2033 * MS + AUDIO_TAIL - 1)));
        // What was captured after that is recorded, however late it is
        // read.
        assert!(!gate.mutes(Some(2033 * MS + AUDIO_TAIL)));
        assert!(!gate.mutes(Some(2500 * MS)));
        // A packet without a capture time is taken to be as old as the
        // capture buffer allows.
        assert!(r
            .audio_gate(2033 * MS + AUDIO_TAIL + AUDIO_BUFFER - 1)
            .mutes(None));
        assert!(!r
            .audio_gate(2033 * MS + AUDIO_TAIL + AUDIO_BUFFER)
            .mutes(None));
        // A redaction of keys only does not touch the audio.
        r.focus_invalidate(3000 * MS, false);
        answer(&mut r, 3000 * MS, Some(true), &mut out);
        assert_eq!(r.active(), Some(RedactionReason::PasswordField));
        assert!(!r.audio_gate(3100 * MS).mutes(Some(3050 * MS)));
        // Without a video thread the redaction ends when its cause does.
        let mut r = clear_redactor(false);
        r.observe_foreground(1000 * MS, vault(), true, &mut out);
        r.observe_foreground(2000 * MS, editor(), true, &mut out);
        assert_eq!(r.audio_gate(2001 * MS).clear_since, Some(2000 * MS));
    }

    #[test]
    fn the_same_window_is_judged_once_until_it_or_the_rules_change() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        let titled = |title| Foreground::Window(WindowInfo::new("notes.exe", title));
        r.observe_foreground(10 * MS, titled("Diary"), true, &mut out);
        r.observe_foreground(20 * MS, titled("Diary"), false, &mut out);
        assert!(out.is_empty());
        // New rules apply to the window that is already in front.
        r.set_rules(RedactionRules {
            blocklist: vec![AppRule::window("notes.exe", "diary")],
            ..RedactionRules::default()
        });
        r.observe_foreground(30 * MS, titled("Diary"), false, &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::BlockedApp)]);
        // So does a new title, a title that turns out to be cut short,
        // and an owner.
        out.clear();
        r.observe_foreground(40 * MS, titled("Shopping"), false, &mut out);
        assert_eq!(
            r.video_gate(),
            VideoGate::Black {
                fresh_after: Some(40 * MS)
            }
        );
        let cut = Foreground::Window(WindowInfo {
            title_cut: true,
            ..WindowInfo::new("notes.exe", "Shopping")
        });
        r.observe_foreground(50 * MS, cut, false, &mut out);
        assert_eq!(r.video_gate(), VideoGate::Black { fresh_after: None });
        r.observe_foreground(60 * MS, titled("Shopping"), false, &mut out);
        assert!(matches!(
            r.video_gate(),
            VideoGate::Black {
                fresh_after: Some(_)
            }
        ));
        let owned = Foreground::Window(WindowInfo {
            owner_title: Some("My diary"),
            ..WindowInfo::new("notes.exe", "Shopping")
        });
        r.observe_foreground(70 * MS, owned, false, &mut out);
        assert_eq!(r.video_gate(), VideoGate::Black { fresh_after: None });
        assert!(out.is_empty());
    }

    #[test]
    fn no_foreground_window_at_the_first_look_is_unknown() {
        let mut r = Redactor::new(RedactionRules::default(), true, true);
        let mut out = Vec::new();
        r.observe_foreground(0, Foreground::None, true, &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::UnknownApp)]);
    }

    #[test]
    fn tab_enter_and_escape_make_the_focus_unknown_after_themselves() {
        for vk in [0x09, 0x0D, 0x1B] {
            let mut r = clear_redactor(true);
            let mut out = Vec::new();
            answer(&mut r, 100 * MS, Some(false), &mut out);
            // The key itself is judged by where the focus was.
            assert_eq!(r.key(200 * MS, vk, true, &mut out), InputVerdict::Record);
            assert_eq!(r.focus_state(201 * MS), FocusState::Unknown);
            // No query may start before the application had time to act.
            assert_eq!(r.focus_begin(250 * MS), Err(200 * MS + FOCUS_SETTLE));
            assert_eq!(r.key(250 * MS, 0x41, true, &mut out), InputVerdict::Redact);
            // Its own release is still recorded.
            assert_eq!(r.key(260 * MS, vk, false, &mut out), InputVerdict::Record);
            answer(&mut r, 320 * MS, Some(false), &mut out);
            assert_eq!(r.key(330 * MS, 0x42, true, &mut out), InputVerdict::Record);
        }
    }

    #[test]
    fn allow_list_mode_redacts_everything_not_listed() {
        let rules = RedactionRules {
            blocklist: vec![AppRule::app("1Password.exe")],
            allow_only: true,
            allowlist: vec![AppRule::app("resolve.exe")],
        };
        let mut r = Redactor::new(rules, false, true);
        let mut out = Vec::new();
        r.observe_foreground(0, editor(), true, &mut out);
        assert!(out.is_empty());
        let browser = Foreground::Window(WindowInfo::new("chrome.exe", "Mail"));
        r.observe_foreground(10, browser, true, &mut out);
        r.observe_foreground(20, vault(), true, &mut out);
        r.observe_foreground(30, editor(), true, &mut out);
        assert_eq!(
            kinds(&out),
            vec![
                started(RedactionReason::NotAllowedApp),
                ended(RedactionReason::NotAllowedApp),
                started(RedactionReason::BlockedApp),
                ended(RedactionReason::BlockedApp),
            ]
        );
    }

    #[test]
    fn a_lock_and_the_secure_desktop_redact_everything() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        r.set_locked(100, true, &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::SecureDesktop)]);
        assert_eq!(r.video_gate(), VideoGate::Black { fresh_after: None });
        // What the foreground looks like while locked does not matter.
        r.observe_foreground(110, editor(), false, &mut out);
        r.observe_foreground(120, Foreground::Unknown, true, &mut out);
        assert_eq!(out.len(), 1);
        r.set_locked(200, true, &mut out);
        assert_eq!(out.len(), 1);
        // Unlocked, with the editor in front: over once the video is.
        r.observe_foreground(290, editor(), true, &mut out);
        r.set_locked(300, false, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(
            r.video_gate(),
            VideoGate::Black {
                fresh_after: Some(300)
            }
        );
        assert!(r.video_resumed(320, 320, &mut out));
        assert_eq!(
            kinds(&out[1..]),
            vec![ended(RedactionReason::SecureDesktop)]
        );

        // A UAC prompt: the input desktop is not ours.
        out.clear();
        r.observe_foreground(400, Foreground::SecureDesktop, true, &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::SecureDesktop)]);
    }

    #[test]
    fn unlocking_onto_a_blocked_app_changes_the_reason_without_a_clear_moment() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        r.observe_foreground(50, vault(), true, &mut out);
        r.set_locked(100, true, &mut out);
        r.set_locked(200, false, &mut out);
        assert_eq!(
            kinds(&out),
            vec![
                started(RedactionReason::BlockedApp),
                ended(RedactionReason::BlockedApp),
                started(RedactionReason::SecureDesktop),
                ended(RedactionReason::SecureDesktop),
                started(RedactionReason::BlockedApp),
            ]
        );
        // Each end is at the time of the start that follows it.
        assert_eq!((out[1].t_hns, out[2].t_hns), (100, 100));
        assert_eq!((out[3].t_hns, out[4].t_hns), (200, 200));
        assert_eq!(r.video_gate(), VideoGate::Black { fresh_after: None });
    }

    #[test]
    fn new_rules_apply_at_the_next_observation() {
        let mut r = clear_redactor(false);
        let mut out = Vec::new();
        r.set_rules(RedactionRules {
            blocklist: vec![AppRule::app("resolve.exe")],
            allow_only: false,
            allowlist: Vec::new(),
        });
        r.observe_foreground(10, editor(), false, &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::BlockedApp)]);
        r.set_rules(RedactionRules {
            blocklist: Vec::new(),
            allow_only: false,
            allowlist: Vec::new(),
        });
        r.observe_foreground(20, editor(), false, &mut out);
        assert_eq!(kinds(&out[1..]), vec![ended(RedactionReason::BlockedApp)]);
    }

    #[test]
    fn keys_in_a_password_field_are_counted_not_recorded() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        assert_eq!(r.key(10 * MS, 65, true, &mut out), InputVerdict::Record);
        assert_eq!(r.key(20 * MS, 65, false, &mut out), InputVerdict::Record);

        // The focus moves into a password field (a focus event says so).
        r.focus_invalidate(100 * MS, false);
        answer(&mut r, 105 * MS, Some(true), &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::PasswordField)]);
        assert_eq!(out[0].t_hns, 105 * MS);
        out.clear();
        // The video and the mouse are not touched.
        assert_eq!(r.video_gate(), VideoGate::Show);
        assert!(!r.screen_redacted());
        assert_eq!(r.pointer(110 * MS, true), InputVerdict::Record);

        for (n, vk) in [72u32, 85, 78, 84, 69, 82, 50].into_iter().enumerate() {
            let t = (200 + 150 * n as i64) * MS;
            assert_eq!(r.key(t, vk, true, &mut out), InputVerdict::Redact);
            assert_eq!(
                r.key(t + 60 * MS, vk, false, &mut out),
                InputVerdict::Redact
            );
            // Answers keep arriving while the person types.
            answer(&mut r, t + 70 * MS, Some(true), &mut out);
            r.tick(t + 70 * MS, &mut out);
        }
        // Nothing is written key by key. One count per second of typing,
        // stamped when it was written.
        assert!(out.is_empty(), "{out:?}");
        r.tick(1250 * MS, &mut out);
        assert_eq!(
            out,
            vec![InputEvent {
                t_hns: 1250 * MS,
                kind: InputEventKind::InputRedacted {
                    start_hns: 200 * MS,
                    duration_hns: 900 * MS,
                    keys: 7,
                    pointer: 0
                }
            }]
        );
        out.clear();

        // One more key, then the focus leaves the field.
        assert_eq!(r.key(1400 * MS, 13, true, &mut out), InputVerdict::Redact);
        r.focus_invalidate(1400 * MS, true);
        assert_eq!(r.focus_begin(1450 * MS), Err(1400 * MS + FOCUS_SETTLE));
        answer(&mut r, 1510 * MS, Some(false), &mut out);
        assert_eq!(
            kinds(&out),
            vec![
                InputEventKind::InputRedacted {
                    start_hns: 1400 * MS,
                    duration_hns: 0,
                    keys: 1,
                    pointer: 0
                },
                ended(RedactionReason::PasswordField)
            ]
        );
        // The release of that last key arrives after the field is gone:
        // it is not recorded either.
        assert_eq!(r.key(1520 * MS, 13, false, &mut out), InputVerdict::Redact);
        assert_eq!(r.key(1600 * MS, 65, true, &mut out), InputVerdict::Record);
    }

    #[test]
    fn auto_repeat_is_one_press() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        r.focus_invalidate(0, false);
        answer(&mut r, 0, Some(true), &mut out);
        for n in 0..30 {
            assert_eq!(r.key(n * 30 * MS, 8, true, &mut out), InputVerdict::Redact);
        }
        r.key(900 * MS, 8, false, &mut out);
        r.focus_invalidate(950 * MS, false);
        answer(&mut r, 950 * MS, Some(false), &mut out);
        let counted: u32 = out
            .iter()
            .filter_map(|e| match e.kind {
                InputEventKind::InputRedacted { keys, .. } => Some(keys),
                _ => None,
            })
            .sum();
        assert_eq!(counted, 1);
    }

    #[test]
    fn a_key_pressed_while_the_focus_is_unknown_is_not_recorded() {
        let mut r = Redactor::new(RedactionRules::default(), true, true);
        let mut out = Vec::new();
        r.observe_foreground(0, editor(), true, &mut out);
        // No answer yet: nothing is announced until a key is pressed.
        r.tick(10 * MS, &mut out);
        assert!(out.is_empty());
        assert_eq!(r.focus_state(10 * MS), FocusState::Unknown);
        assert_eq!(r.key(20 * MS, 65, true, &mut out), InputVerdict::Redact);
        assert_eq!(kinds(&out), vec![started(RedactionReason::UnknownFocus)]);
        assert_eq!(r.key(30 * MS, 66, true, &mut out), InputVerdict::Redact);
        assert_eq!(out.len(), 1);
        // A failed query is no answer.
        answer(&mut r, 40 * MS, None, &mut out);
        assert_eq!(r.focus_state(40 * MS), FocusState::Unknown);
        assert_eq!(out.len(), 1);
        // The answer: not a password field. The redaction ends, with its count.
        answer(&mut r, 50 * MS, Some(false), &mut out);
        assert_eq!(
            kinds(&out[1..]),
            vec![
                InputEventKind::InputRedacted {
                    start_hns: 20 * MS,
                    duration_hns: 10 * MS,
                    keys: 2,
                    pointer: 0
                },
                ended(RedactionReason::UnknownFocus)
            ]
        );
        // Their releases are still not recorded; new presses are.
        assert_eq!(r.key(60 * MS, 65, false, &mut out), InputVerdict::Redact);
        assert_eq!(r.key(70 * MS, 67, true, &mut out), InputVerdict::Record);
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn an_unknown_focus_that_turns_out_to_be_a_password_field_changes_the_reason() {
        let mut r = Redactor::new(RedactionRules::default(), true, true);
        let mut out = Vec::new();
        r.observe_foreground(0, editor(), true, &mut out);
        r.key(10 * MS, 65, true, &mut out);
        answer(&mut r, 20 * MS, Some(true), &mut out);
        assert_eq!(
            kinds(&out),
            vec![
                started(RedactionReason::UnknownFocus),
                InputEventKind::InputRedacted {
                    start_hns: 10 * MS,
                    duration_hns: 0,
                    keys: 1,
                    pointer: 0
                },
                ended(RedactionReason::UnknownFocus),
                started(RedactionReason::PasswordField),
            ]
        );
    }

    #[test]
    fn an_answer_goes_stale_and_a_hung_query_makes_the_focus_unknown() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        assert_eq!(r.focus_state(FOCUS_FRESH), FocusState::NotSecure);
        assert_eq!(r.focus_state(FOCUS_FRESH + 1), FocusState::Unknown);
        // The query hangs: no answer for two seconds. Keys are not recorded.
        let t = 2 * HNS_PER_SEC;
        assert_eq!(r.key(t, 65, true, &mut out), InputVerdict::Redact);
        assert_eq!(kinds(&out), vec![started(RedactionReason::UnknownFocus)]);
        // A password answer goes stale the same way, and stays redacted.
        answer(&mut r, t + MS, Some(true), &mut out);
        assert_eq!(r.focus_state(t + MS + FOCUS_FRESH + 1), FocusState::Unknown);
        assert_eq!(
            r.key(t + 2 * HNS_PER_SEC, 66, true, &mut out),
            InputVerdict::Redact
        );
        assert_eq!(r.active(), Some(RedactionReason::PasswordField));
    }

    #[test]
    fn an_answer_from_before_the_focus_moved_does_not_count() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        // A query starts, then the person clicks: the answer describes
        // the control that had the focus before the click.
        let old = r.focus_begin(100 * MS).unwrap();
        r.focus_invalidate(110 * MS, true);
        r.focus_answer(old, 120 * MS, Some(false), &mut out);
        assert_eq!(r.focus_state(120 * MS), FocusState::Unknown);
        // No query may start while the application acts on the click.
        assert_eq!(r.focus_begin(150 * MS), Err(110 * MS + FOCUS_SETTLE));
        assert_eq!(r.key(160 * MS, 65, true, &mut out), InputVerdict::Redact);
        // A second click pushes the settle time out.
        r.focus_invalidate(200 * MS, true);
        assert_eq!(r.focus_begin(250 * MS), Err(200 * MS + FOCUS_SETTLE));
        answer(&mut r, 300 * MS, Some(false), &mut out);
        assert_eq!(r.focus_state(300 * MS), FocusState::NotSecure);
        // A foreground change invalidates as well.
        r.observe_foreground(400 * MS, editor(), true, &mut out);
        assert_eq!(r.focus_state(400 * MS), FocusState::Unknown);
        r.observe_foreground(410 * MS, editor(), false, &mut out);
        answer(&mut r, 420 * MS, Some(false), &mut out);
        assert_eq!(r.focus_state(420 * MS), FocusState::NotSecure);
    }

    #[test]
    fn a_release_follows_its_press() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        // Shift goes down in the clear, the person clicks (focus unknown
        // for a moment), Shift comes up: recorded, and nothing starts.
        assert_eq!(r.key(10 * MS, 0xA0, true, &mut out), InputVerdict::Record);
        r.focus_invalidate(20 * MS, true);
        assert_eq!(r.focus_state(30 * MS), FocusState::Unknown);
        assert_eq!(r.key(30 * MS, 0xA0, false, &mut out), InputVerdict::Record);
        assert!(out.is_empty());
        // Tab goes down in the clear and lands in a password field; its
        // release is recorded, the next press is not.
        answer(&mut r, 200 * MS, Some(false), &mut out);
        assert_eq!(r.key(210 * MS, 9, true, &mut out), InputVerdict::Record);
        r.focus_invalidate(210 * MS, true);
        answer(&mut r, 320 * MS, Some(true), &mut out);
        assert_eq!(r.key(330 * MS, 9, false, &mut out), InputVerdict::Record);
        assert_eq!(r.key(340 * MS, 80, true, &mut out), InputVerdict::Redact);
        // A release with no press on record, while the focus is unknown,
        // is dropped without opening anything.
        let mut fresh = Redactor::new(RedactionRules::default(), true, true);
        let mut none = Vec::new();
        fresh.observe_foreground(0, editor(), true, &mut none);
        assert_eq!(fresh.key(5, 65, false, &mut none), InputVerdict::Redact);
        assert!(none.is_empty());
        // A key held from the clear into a password field: its repeats
        // there are not recorded, its release is. The press is in the
        // recording, and a key is never left down in it.
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        assert_eq!(r.key(0, 88, true, &mut out), InputVerdict::Record);
        r.focus_invalidate(10 * MS, false);
        answer(&mut r, 10 * MS, Some(true), &mut out);
        assert_eq!(r.key(20 * MS, 88, true, &mut out), InputVerdict::Redact);
        assert_eq!(r.key(25 * MS, 88, true, &mut out), InputVerdict::Redact);
        assert_eq!(r.key(30 * MS, 88, false, &mut out), InputVerdict::Record);
        // The next press of that key is a new one, typed into the
        // password field: neither it nor its release is recorded.
        assert_eq!(r.key(40 * MS, 88, true, &mut out), InputVerdict::Redact);
        assert_eq!(r.key(50 * MS, 88, false, &mut out), InputVerdict::Redact);
    }

    #[test]
    fn no_key_is_left_down_by_a_redaction() {
        // Ctrl goes down in the clear and is released while a blocked
        // application is in front: the release is recorded.
        let mut r = clear_redactor(false);
        let mut out = Vec::new();
        assert_eq!(r.key(0, 0xA2, true, &mut out), InputVerdict::Record);
        r.observe_foreground(100 * MS, vault(), true, &mut out);
        assert_eq!(r.key(110 * MS, 0xA2, true, &mut out), InputVerdict::Redact);
        assert_eq!(r.key(120 * MS, 0xA2, false, &mut out), InputVerdict::Record);
        // Pressed again in there: not recorded, and neither is its
        // release, even when it comes after the redaction.
        assert_eq!(r.key(130 * MS, 0xA2, true, &mut out), InputVerdict::Redact);
        r.observe_foreground(200 * MS, editor(), true, &mut out);
        answer(&mut r, 200 * MS, Some(false), &mut out);
        assert_eq!(r.key(210 * MS, 0xA2, false, &mut out), InputVerdict::Redact);
        // After that the key is an ordinary key again: press and release
        // are both recorded, and nothing stale is on the books.
        assert_eq!(r.key(220 * MS, 0xA2, true, &mut out), InputVerdict::Record);
        assert_eq!(r.key(230 * MS, 0xA2, false, &mut out), InputVerdict::Record);
        assert!(r.clear_down.is_empty() && r.redacted_down.is_empty());

        // A release that never arrived (the hooks were blind) must not
        // let the release of a later, redacted press through. The books
        // are checked against the keyboard.
        let mut r = clear_redactor(false);
        assert_eq!(r.key(0, 65, true, &mut out), InputVerdict::Record);
        r.forget_released(|_| false);
        assert!(r.clear_down.is_empty());
        r.observe_foreground(100 * MS, vault(), true, &mut out);
        assert_eq!(r.key(110 * MS, 65, true, &mut out), InputVerdict::Redact);
        assert_eq!(r.key(120 * MS, 65, false, &mut out), InputVerdict::Redact);
        // A key that is still held stays on the books.
        let mut r = clear_redactor(false);
        assert_eq!(r.key(0, 65, true, &mut out), InputVerdict::Record);
        assert_eq!(r.key(1, 66, true, &mut out), InputVerdict::Record);
        r.forget_released(|vk| vk == 65);
        assert_eq!(r.clear_down, vec![65]);
        // Locking loses releases as well.
        r.set_locked(10 * MS, true, &mut out);
        assert!(r.clear_down.is_empty() && r.redacted_down.is_empty());
        r.set_locked(20 * MS, false, &mut out);
        assert_eq!(r.key(30 * MS, 65, false, &mut out), InputVerdict::Redact);
        // A press that was redacted and one that was recorded cannot
        // both be on the books for the same key.
        let mut r = clear_redactor(false);
        r.focus_invalidate(0, false);
        assert_eq!(r.key(5 * MS, 65, true, &mut out), InputVerdict::Redact);
        answer(&mut r, 10 * MS, Some(false), &mut out);
        assert_eq!(r.key(20 * MS, 65, true, &mut out), InputVerdict::Record);
        assert_eq!(r.redacted_down, Vec::<u32>::new());
        assert_eq!(r.key(30 * MS, 65, false, &mut out), InputVerdict::Record);
    }

    #[test]
    fn everything_is_counted_while_a_blocked_app_is_in_front() {
        let mut r = clear_redactor(false);
        let mut out = Vec::new();
        assert_eq!(r.key(0, 0xA2, true, &mut out), InputVerdict::Record);
        r.observe_foreground(100 * MS, vault(), true, &mut out);
        out.clear();
        assert_eq!(r.pointer(110 * MS, false), InputVerdict::Redact);
        assert_eq!(r.pointer(120 * MS, true), InputVerdict::Redact);
        assert_eq!(r.pointer(130 * MS, true), InputVerdict::Redact);
        assert_eq!(r.key(140 * MS, 65, true, &mut out), InputVerdict::Redact);
        assert_eq!(r.key(150 * MS, 65, false, &mut out), InputVerdict::Redact);
        // Ctrl was pressed in the clear; its release here is recorded, so
        // that the recording does not leave it down. It is not counted.
        assert_eq!(r.key(160 * MS, 0xA2, false, &mut out), InputVerdict::Record);
        // The focus state does not matter here, and opens nothing.
        answer(&mut r, 170 * MS, Some(true), &mut out);
        assert!(out.is_empty());
        r.tick(100 * MS + MARKER_WINDOW + 20 * MS, &mut out);
        assert_eq!(
            kinds(&out),
            vec![InputEventKind::InputRedacted {
                start_hns: 120 * MS,
                duration_hns: 20 * MS,
                keys: 1,
                pointer: 2
            }]
        );
        out.clear();
        // Back in the editor, where the focus has to be asked about anew.
        r.observe_foreground(2000 * MS, editor(), true, &mut out);
        assert_eq!(kinds(&out), vec![ended(RedactionReason::BlockedApp)]);
        assert_eq!(r.pointer(2010 * MS, true), InputVerdict::Record);
        assert_eq!(r.focus_state(2010 * MS), FocusState::Unknown);
    }

    #[test]
    fn a_blocked_app_replaces_a_password_redaction() {
        let mut r = clear_redactor(false);
        let mut out = Vec::new();
        r.focus_invalidate(0, false);
        answer(&mut r, 0, Some(true), &mut out);
        r.key(5 * MS, 65, true, &mut out);
        r.observe_foreground(10 * MS, vault(), true, &mut out);
        assert_eq!(
            kinds(&out),
            vec![
                started(RedactionReason::PasswordField),
                InputEventKind::InputRedacted {
                    start_hns: 5 * MS,
                    duration_hns: 0,
                    keys: 1,
                    pointer: 0
                },
                ended(RedactionReason::PasswordField),
                started(RedactionReason::BlockedApp),
            ]
        );
        // One redaction at a time, always.
        assert_eq!(r.active(), Some(RedactionReason::BlockedApp));
    }

    #[test]
    fn pausing_key_logging_ends_key_redactions_and_keeps_screen_ones() {
        let mut r = clear_redactor(false);
        let mut out = Vec::new();
        r.focus_invalidate(0, false);
        answer(&mut r, 0, Some(true), &mut out);
        r.key(MS, 65, true, &mut out);
        r.set_keys_logging(2 * MS, false, &mut out);
        assert_eq!(
            kinds(&out),
            vec![
                started(RedactionReason::PasswordField),
                InputEventKind::InputRedacted {
                    start_hns: MS,
                    duration_hns: 0,
                    keys: 1,
                    pointer: 0
                },
                ended(RedactionReason::PasswordField),
            ]
        );
        assert!(!r.focus_wanted());
        out.clear();
        // Paused: a password field is nobody's business, and nothing is
        // counted. A blocked app still blacks the video and says so.
        answer(&mut r, 3 * MS, Some(true), &mut out);
        r.tick(4 * MS, &mut out);
        assert_eq!(r.key(5 * MS, 65, true, &mut out), InputVerdict::Redact);
        assert!(out.is_empty());
        r.observe_foreground(10 * MS, vault(), true, &mut out);
        assert_eq!(r.pointer(11 * MS, true), InputVerdict::Redact);
        r.observe_foreground(20 * MS, editor(), true, &mut out);
        assert_eq!(
            kinds(&out),
            vec![
                started(RedactionReason::BlockedApp),
                ended(RedactionReason::BlockedApp)
            ]
        );
        out.clear();
        // Resumed: the focus is asked about again before any key counts.
        r.set_keys_logging(30 * MS, true, &mut out);
        assert!(r.focus_wanted());
        assert_eq!(r.focus_state(30 * MS), FocusState::Unknown);
        assert_eq!(r.key(31 * MS, 65, true, &mut out), InputVerdict::Redact);
        assert_eq!(kinds(&out), vec![started(RedactionReason::UnknownFocus)]);
    }

    #[test]
    fn a_recorder_without_key_logging_never_opens_a_key_redaction() {
        let mut r = Redactor::new(RedactionRules::default(), true, false);
        let mut out = Vec::new();
        r.observe_foreground(0, editor(), true, &mut out);
        let q = r.focus_begin(0).unwrap();
        r.focus_answer(q, 0, Some(true), &mut out);
        r.tick(10, &mut out);
        assert!(out.is_empty());
        assert_eq!(r.video_gate(), VideoGate::Show);
    }

    #[test]
    fn events_never_carry_what_caused_them() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        r.observe_foreground(10, vault(), true, &mut out);
        r.key(20, 65, true, &mut out);
        r.pointer(30, true);
        r.observe_foreground(40, editor(), true, &mut out);
        r.video_resumed(50, 50, &mut out);
        assert!(out.len() >= 3);
        for e in &out {
            let line = serde_json::to_string(e).unwrap();
            assert!(!line.contains("1Password"), "{line}");
            assert!(!line.contains("Vault"), "{line}");
            assert!(!line.contains("Anna"), "{line}");
            assert!(!line.contains("\"vk\""), "{line}");
            assert!(!line.contains("\"x\""), "{line}");
        }
    }

    /// A small deterministic generator, so the walk below is the same
    /// on every run.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self, n: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) % n
        }
    }

    #[test]
    fn random_walks_keep_the_invariants() {
        for seed in 0..200u64 {
            let mut rng = Lcg(seed);
            let video = seed % 2 == 0;
            let mut r = Redactor::new(RedactionRules::default(), video, seed % 3 != 0);
            let mut all = Vec::new();
            let mut t: Hns = 0;
            // What the walk itself knows.
            let mut observed = false;
            let mut blocked = false;
            let mut locked = false;
            // Since when the walk has seen no foreground window.
            let mut nothing_since: Option<Hns> = None;
            // Keys whose press the walk saw recorded.
            let mut down_in_recording: Vec<u32> = Vec::new();
            let keys_logging = seed % 3 != 0;
            for _ in 0..400 {
                t += 1 + rng.next(300) as Hns * MS;
                let mut out = Vec::new();
                let was_redacted = r.screen_redacted();
                let action = rng.next(12);
                if action <= 2 {
                    nothing_since = None;
                }
                match action {
                    0 => {
                        r.observe_foreground(t, editor(), rng.next(2) == 0, &mut out);
                        (observed, blocked) = (true, false);
                    }
                    1 => {
                        r.observe_foreground(t, vault(), true, &mut out);
                        (observed, blocked) = (true, true);
                    }
                    2 => {
                        r.observe_foreground(t, Foreground::Unknown, true, &mut out);
                        (observed, blocked) = (true, true);
                    }
                    11 => {
                        let seen = if rng.next(2) == 0 {
                            Foreground::None
                        } else {
                            Foreground::Unresolved
                        };
                        r.observe_foreground(t, seen, true, &mut out);
                        let since = *nothing_since.get_or_insert(t);
                        if !observed || t - since >= NO_FOREGROUND_GRACE {
                            blocked = true;
                        }
                        observed = true;
                    }
                    3 => {
                        let was = locked;
                        locked = rng.next(2) == 0;
                        r.set_locked(t, locked, &mut out);
                        if was != locked {
                            // Releases are lost across a lock.
                            down_in_recording.clear();
                        }
                    }
                    4 => {
                        if let Ok(q) = r.focus_begin(t) {
                            let a = [Some(true), Some(false), None][rng.next(3) as usize];
                            r.focus_answer(q, t, a, &mut out);
                        }
                    }
                    5 => r.focus_invalidate(t, rng.next(2) == 0),
                    6 | 7 => {
                        let vk = 65 + rng.next(4) as u32;
                        let down = rng.next(2) == 0;
                        let state = r.focus_state(t);
                        let v = r.key(t, vk, down, &mut out);
                        if down && (was_redacted || state != FocusState::NotSecure) {
                            assert_eq!(v, InputVerdict::Redact, "seed {seed}");
                        }
                        // In the recording every release has its press
                        // and every press gets its release.
                        let held = down_in_recording.contains(&vk);
                        match (down, v) {
                            (true, InputVerdict::Record) if !held => down_in_recording.push(vk),
                            (false, InputVerdict::Record) => {
                                assert!(held, "seed {seed}: a release without its press");
                                down_in_recording.retain(|k| *k != vk);
                            }
                            (false, InputVerdict::Redact) if keys_logging => {
                                assert!(!held, "seed {seed}: a press left without its release");
                            }
                            _ => {}
                        }
                    }
                    8 => {
                        let v = r.pointer(t, rng.next(2) == 0);
                        assert_eq!(v == InputVerdict::Redact, was_redacted, "seed {seed}");
                    }
                    9 => {
                        // The slot being filled began a little earlier.
                        let slot = t - rng.next(60) as Hns * MS;
                        let shown = r.video_resumed(t, slot, &mut out);
                        assert_eq!(shown, !r.screen_redacted());
                    }
                    _ => r.tick(t, &mut out),
                }
                // The video is never shown while the walk knows of a
                // reason not to.
                if !observed || blocked || locked {
                    assert!(
                        matches!(r.video_gate(), VideoGate::Black { .. }),
                        "seed {seed}"
                    );
                    assert!(r.screen_redacted(), "seed {seed}");
                    // Nor is the audio, whenever it was captured.
                    assert!(r.audio_gate(t).mutes(Some(t)), "seed {seed}");
                    assert!(r.audio_gate(t).mutes(None), "seed {seed}");
                }
                // Nothing new is shown while no window is in front.
                if nothing_since.is_some() {
                    assert_ne!(r.video_gate(), VideoGate::Show, "seed {seed}");
                }
                // What the audio thread is told agrees with the state.
                let gate = r.audio_gate(t);
                assert_eq!(gate.redacted, r.screen_redacted(), "seed {seed}");
                assert_eq!(gate.clear_since.is_none(), gate.redacted, "seed {seed}");
                assert!(gate.clear_since.is_none_or(|since| since <= t));
                // And never redacted without a reason once it resumed.
                if r.video_gate() == VideoGate::Show {
                    assert!(observed && !blocked && !locked, "seed {seed}");
                }
                all.extend(out);
            }
            // Starts and ends alternate and agree, and times never go back.
            let mut open: Option<RedactionReason> = None;
            let mut last = Hns::MIN;
            for e in &all {
                assert!(e.t_hns >= last, "seed {seed}: {all:?}");
                last = e.t_hns;
                match &e.kind {
                    InputEventKind::RedactionStarted { reason, scope, .. } => {
                        assert_eq!(open, None, "seed {seed}");
                        assert_eq!(*scope, reason.scope());
                        open = Some(*reason);
                    }
                    InputEventKind::RedactionEnded { reason, .. } => {
                        assert_eq!(open, Some(*reason), "seed {seed}");
                        open = None;
                    }
                    InputEventKind::InputRedacted {
                        start_hns,
                        duration_hns,
                        keys,
                        pointer,
                    } => {
                        assert!(open.is_some(), "seed {seed}: a count outside a redaction");
                        assert!(*duration_hns >= 0 && start_hns + duration_hns <= e.t_hns);
                        assert!(keys + pointer > 0);
                    }
                    other => panic!("unexpected event {other:?}"),
                }
            }
            assert_eq!(open, r.active(), "seed {seed}");
        }
    }
}
