//! The Windows side of redaction: what the recorder observes, fed to the
//! decisions in [`crate::redaction`].
//!
//! One [`RedactionShared`] per session, used by the video, audio and input
//! threads and by the focus probe thread started here. Every call takes
//! one short lock. Inside it only calls that cannot block are made:
//!
//! - `GetForegroundWindow`, `GetWindowThreadProcessId`, `GetAncestor`,
//!   `FindWindowExW` (by class only) and `InternalGetWindowText` read
//!   window manager state and never send a message to the window, so a
//!   hung application cannot hold them up;
//! - the executable path is read once per (window, process) with
//!   `QueryFullProcessImageNameW`;
//! - the input desktop is only looked at when there is no foreground
//!   window.
//!
//! A file name that may be a short ("8.3") one is made a long name with
//! `GetLongPathNameW`. That is a file system query and can take as long
//! as a network drive takes, so it is made on the focus probe thread
//! with the lock released, and only for a name with a tilde in it. Until
//! the answer is there the window counts as not yet judged
//! ([`Foreground::Unresolved`]).
//!
//! The one question that needs a call into another process, "is the
//! keyboard focus in a password field", is asked through UI Automation on
//! a thread of its own (`segcap-focus-probe`). The capture threads never
//! wait for it. While it has no current answer the focus is unknown and
//! keys are not recorded: a query that hangs redacts, it does not stall.
//!
//! A second, synchronous signal covers classic Win32 password boxes
//! without any delay: the focused control's window class and its
//! `ES_PASSWORD` style, read when a key goes down.

use crate::clock::SessionClock;
use crate::gate::SinkMsg;
use crate::redaction::{
    may_be_short_name, title_read, AudioGate, Foreground, InputVerdict, Redactor, TitleRead,
    VideoGate, FOCUS_SETTLE, TITLE_BUFFER_START,
};
use crate::stats::{redaction_code, Counters};
use crate::winerr::ComGuard;
use crossbeam_channel::{bounded, Receiver, RecvTimeoutError, Sender, TrySendError};
use segcap_core::model::{Hns, InputEvent, InputEventKind, HNS_PER_MS};
use segcap_core::redaction::{is_app_frame_host, RedactionRules, WindowInfo};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Storage::FileSystem::GetLongPathNameW;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop,
    DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, HDESK, UOI_NAME,
};
use windows::Win32::System::Threading::{
    GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, CUIAutomation8, IUIAutomation, IUIAutomation2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetAncestor, GetClassNameW, GetForegroundWindow, GetGUIThreadInfo,
    GetWindowLongW, GetWindowThreadProcessId, InternalGetWindowText, GA_ROOTOWNER, GUITHREADINFO,
    GWL_STYLE,
};

/// How often the focus is asked about when nothing prompted a question.
/// Several answers fit into [`crate::redaction::FOCUS_FRESH`].
const FOCUS_POLL: Duration = Duration::from_millis(200);
/// How long UI Automation may wait for another process, in milliseconds.
/// Well inside [`crate::redaction::FOCUS_FRESH`]; an application that
/// does not answer in this time counts as "unknown".
const UIA_TIMEOUT_MS: u32 = 400;
/// `ES_PASSWORD`: an edit control that shows dots.
const ES_PASSWORD: u32 = 0x0020;

/// Events about redactions that could not be handed to the writer yet
/// are kept, up to this many. Far more than a writer that is merely slow
/// leaves behind: there is one event per change of what is in front and
/// one count per second.
const MAX_UNSENT_EVENTS: usize = 4096;

/// The path of a process's executable as the process reports it; empty
/// when it cannot be read (a protected system process, or the process has
/// just exited). Does not touch the file system. A program started
/// through its short ("8.3") path reports that path: see
/// [`long_file_name`].
fn image_path(pid: u32) -> String {
    // SAFETY: the handle is closed below; the buffer length is passed in
    // and the length written comes back.
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            // Limited query access is granted for almost every process,
            // elevated ones included; it is refused for protected system
            // processes and fails when the process has just exited. (The
            // real limitation with elevated applications is a different
            // one: while a window of an elevated process is in the
            // foreground, UIPI keeps the low-level hooks from being called
            // at all. See the `input_blind` event.)
            return String::new();
        };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let r =
            QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(h);
        if r.is_err() {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())])
    }
}

/// The last component of a path.
fn file_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

/// The long file name of the file at `path`, `1Password.exe` for
/// `C:\PROGRA~1\1PASSW~1.EXE`, so that a rule for the program matches it.
/// `None` when the file cannot be looked at (no access to a folder on the
/// way, or it is gone).
///
/// A file system query: it can block for as long as the drive takes to
/// answer. Never call it with the state lock held.
fn long_file_name(path: &str) -> Option<String> {
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let mut long = [0u16; 1024];
    // SAFETY: `wide` is null terminated; the buffer length is passed.
    let n = unsafe { GetLongPathNameW(PCWSTR(wide.as_ptr()), Some(&mut long)) } as usize;
    // Zero: failed. More than fits: not a path a rule could name either.
    if n == 0 || n >= long.len() {
        return None;
    }
    let long = String::from_utf16_lossy(&long[..n]);
    Some(file_name(&long).to_string())
}

/// The process id of the packaged application shown in the frame window
/// `frame` of the frame host process `host_pid`: the owner of the frame's
/// child window of the class every such application has. `None` while
/// there is none (the application is starting, or is suspended).
fn hosted_pid(frame: HWND, host_pid: u32) -> Option<u32> {
    let mut after = None;
    // A frame has a handful of children at most.
    for _ in 0..64 {
        // SAFETY: plain queries by class name; no message is sent.
        let child = unsafe {
            FindWindowExW(
                Some(frame),
                after,
                w!("Windows.UI.Core.CoreWindow"),
                PCWSTR::null(),
            )
        }
        .ok()
        .filter(|c| !c.is_invalid())?;
        let mut pid = 0u32;
        // SAFETY: valid out pointer; a stale handle gives 0.
        if unsafe { GetWindowThreadProcessId(child, Some(&mut pid)) } != 0
            && pid != 0
            && pid != host_pid
        {
            return Some(pid);
        }
        after = Some(child);
    }
    None
}

/// Read the title of `hwnd` into `out`, growing `buf` until it fits.
/// True when the title may be longer than what was read. No message is
/// sent to the window; a title that cannot be read comes back empty.
fn read_title(hwnd: HWND, buf: &mut Vec<u16>, out: &mut String) -> bool {
    if buf.len() < TITLE_BUFFER_START {
        buf.resize(TITLE_BUFFER_START, 0);
    }
    loop {
        // SAFETY: the buffer and its length are passed together.
        let n = unsafe { InternalGetWindowText(hwnd, buf) }.max(0) as usize;
        let cut = match title_read(n, buf.len()) {
            TitleRead::Whole => false,
            TitleRead::Grow(to) => {
                buf.resize(to, 0);
                continue;
            }
            TitleRead::Cut => true,
        };
        out.clear();
        out.extend(
            char::decode_utf16(buf[..n.min(buf.len())].iter().copied())
                .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)),
        );
        return cut;
    }
}

/// The window at the root of the owner chain of `hwnd`, when that is
/// another window of the same process: the window a dialog belongs to.
fn root_owner(hwnd: HWND, pid: u32) -> Option<HWND> {
    // SAFETY: plain queries on window handles; stale ones fail.
    unsafe {
        let root = GetAncestor(hwnd, GA_ROOTOWNER);
        if root.is_invalid() || root == hwnd {
            return None;
        }
        let mut owner_pid = 0u32;
        (GetWindowThreadProcessId(root, Some(&mut owner_pid)) != 0 && owner_pid == pid)
            .then_some(root)
    }
}

/// The name of a desktop object ("Default", "Winlogon", ...).
fn desktop_name(desktop: HDESK) -> Option<String> {
    let mut buf = [0u16; 128];
    let mut needed = 0u32;
    // SAFETY: the buffer and its size in bytes; `needed` is a valid out
    // pointer.
    unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(buf.as_mut_ptr().cast()),
            std::mem::size_of_val(&buf) as u32,
            Some(&mut needed),
        )
    }
    .ok()?;
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// The desktop this thread runs on. Every thread of the recorder is on the
/// desktop the process started on.
fn own_desktop_name() -> Option<String> {
    // SAFETY: plain query; the handle is owned by the system and is not
    // closed.
    let desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok()?;
    desktop_name(desktop)
}

/// The desktop that currently receives input; `None` when it cannot be
/// opened, which is the case for the secure desktop (UAC prompt,
/// Ctrl+Alt+Del, lock screen) from an ordinary process.
fn input_desktop_name() -> Option<String> {
    // SAFETY: the handle is closed below.
    let desktop =
        unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) }.ok()?;
    let name = desktop_name(desktop);
    // SAFETY: opened above, closed exactly once.
    let _ = unsafe { CloseDesktop(desktop) };
    name
}

/// The control with the keyboard focus in the thread of `hwnd`; null when
/// there is none or it cannot be read. No message is sent to the window.
fn focus_control(hwnd: HWND) -> HWND {
    // SAFETY: plain queries with a properly sized out structure.
    unsafe {
        let tid = GetWindowThreadProcessId(hwnd, None);
        if tid == 0 {
            return HWND::default();
        }
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(tid, &mut info).is_err() {
            return HWND::default();
        }
        info.hwndFocus
    }
}

/// Whether `focus` is a classic password edit box. No message is sent to
/// the window.
fn is_password_edit(focus: HWND) -> bool {
    if focus.is_invalid() {
        return false;
    }
    // SAFETY: plain queries on a window handle; a stale handle fails.
    unsafe {
        let mut class = [0u16; 64];
        let n = GetClassNameW(focus, &mut class).max(0) as usize;
        let class = String::from_utf16_lossy(&class[..n]).to_ascii_lowercase();
        // "Edit", "RichEdit50W", "TEdit", "WindowsForms10.EDIT...": the
        // style bit only means "password" on edit controls. A wrong guess
        // on some other class that has "edit" in its name redacts keys
        // that did not need it, never the other way round.
        class.contains("edit") && GetWindowLongW(focus, GWL_STYLE) as u32 & ES_PASSWORD != 0
    }
}

/// What a look at the foreground found, for the caller that reports focus
/// changes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForegroundSnapshot {
    /// 0 when there is no foreground window.
    pub hwnd: isize,
    pub pid: u32,
    /// Empty when it could not be read.
    pub exe: String,
    pub title: String,
    /// Video, audio and input are being redacted: nothing about the window
    /// may be recorded.
    pub redacted: bool,
}

/// The executable behind a window, found once per (window, process).
struct Exe {
    hwnd: isize,
    pid: u32,
    name: String,
    /// The process the name belongs to: `pid`, or for a window of the
    /// frame host the packaged application shown in it.
    app_pid: u32,
    /// `name` may be a short ("8.3") name: the path to ask the file
    /// system about, which the focus probe thread does.
    short_path: Option<String>,
}

impl Exe {
    /// The frame of a packaged application whose content window has not
    /// been found (yet).
    fn empty_frame(&self) -> bool {
        self.app_pid == self.pid && is_app_frame_host(&self.name)
    }

    /// The window cannot be judged by the rules yet.
    fn unresolved(&self) -> bool {
        self.short_path.is_some() || self.empty_frame()
    }
}

struct State {
    redactor: Redactor,
    /// Executable of the last foreground window.
    exe: Option<Exe>,
    title: String,
    /// `title` or `owner_title` may be longer than what was read.
    title_cut: bool,
    /// Title of the window that owns the foreground window.
    owner_title: String,
    has_owner: bool,
    /// Scratch space for reading titles.
    title_buf: Vec<u16>,
    last_hwnd: isize,
    last_pid: u32,
    /// The foreground window cannot be judged yet (see
    /// [`Foreground::Unresolved`]).
    pending: bool,
    /// The control that had the keyboard focus at the last look.
    last_focus: isize,
    own_desktop: Option<String>,
    /// Time of the last call; the redactor never sees time run backwards
    /// when two threads read the clock on either side of the lock.
    last_t: Hns,
    out: Vec<InputEvent>,
    /// Events the writer had no room for, oldest first. They are offered
    /// again at every call until they are taken: a `redaction_started`
    /// that went missing would leave black video unexplained.
    unsent: VecDeque<InputEvent>,
}

enum Seen {
    None,
    Secure,
    Unknown,
    /// A window whose application is still being found out.
    Unresolved,
    Window,
}

impl State {
    /// The executable for the foreground window `hwnd` of process `pid`,
    /// from the cache or looked up, in `exe`. False when it cannot be
    /// read.
    fn find_exe(&mut self, hwnd: HWND, pid: u32) -> bool {
        let key = hwnd.0 as isize;
        let known = self
            .exe
            .as_ref()
            .is_some_and(|e| e.hwnd == key && e.pid == pid);
        // A frame whose application could not be found yet is asked
        // about again: its window appears a moment after the frame.
        let empty_frame = known && self.exe.as_ref().is_some_and(Exe::empty_frame);
        if known && !empty_frame {
            return true;
        }
        let mut path = if empty_frame {
            self.exe.take().map(|e| e.name).unwrap_or_default()
        } else {
            image_path(pid)
        };
        if path.is_empty() {
            self.exe = None;
            return false;
        }
        let mut app_pid = pid;
        if is_app_frame_host(file_name(&path)) {
            // The frame host shows the windows of packaged applications.
            // A rule names the application, so look for it. Until it is
            // found the window is not judged at all (`Exe::unresolved`).
            if let Some(hosted) = hosted_pid(hwnd, pid) {
                let hosted_path = image_path(hosted);
                if !hosted_path.is_empty() {
                    path = hosted_path;
                    app_pid = hosted;
                }
            }
        }
        let name = file_name(&path).to_string();
        let short_path = may_be_short_name(&name).then_some(path);
        self.exe = Some(Exe {
            hwnd: key,
            pid,
            name,
            app_pid,
            short_path,
        });
        true
    }

    /// The path the focus probe thread should look up, and the window it
    /// is for.
    fn short_name_wanted(&self) -> Option<(isize, u32, String)> {
        let e = self.exe.as_ref()?;
        Some((e.hwnd, e.pid, e.short_path.clone()?))
    }

    /// The answer to [`State::short_name_wanted`]. Without one the name
    /// stays as the process reported it.
    fn short_name_answered(&mut self, hwnd: isize, pid: u32, path: &str, long: Option<String>) {
        let Some(e) = self.exe.as_mut() else { return };
        if e.hwnd != hwnd || e.pid != pid || e.short_path.as_deref() != Some(path) {
            // Another window by now.
            return;
        }
        e.short_path = None;
        if let Some(long) = long.filter(|l| !l.is_empty()) {
            e.name = long;
        }
    }

    /// Look at the foreground window. Leaves its executable in `exe` and
    /// its title, and that of its owner, in `title` and `owner_title`.
    fn look(&mut self) -> (Seen, isize, u32) {
        // SAFETY: plain queries; see the module text for why none of them
        // can block.
        let (hwnd, pid) = unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.is_invalid() {
                let own = match &self.own_desktop {
                    Some(n) => Some(n.clone()),
                    None => {
                        self.own_desktop = own_desktop_name();
                        self.own_desktop.clone()
                    }
                };
                let ours = match (input_desktop_name(), own) {
                    (Some(input), Some(own)) => input.eq_ignore_ascii_case(&own),
                    _ => false,
                };
                return (if ours { Seen::None } else { Seen::Secure }, 0, 0);
            }
            let mut pid = 0u32;
            if GetWindowThreadProcessId(hwnd, Some(&mut pid)) == 0 || pid == 0 {
                // Destroyed between the two calls.
                return (Seen::None, 0, 0);
            }
            (hwnd, pid)
        };
        let key = hwnd.0 as isize;
        if !self.find_exe(hwnd, pid) {
            return (Seen::Unknown, key, pid);
        }
        if self.exe.as_ref().is_some_and(Exe::unresolved) {
            // Nothing about it is used until it is known what it is.
            self.title.clear();
            self.owner_title.clear();
            self.has_owner = false;
            self.title_cut = false;
            return (Seen::Unresolved, key, pid);
        }
        self.title_cut = read_title(hwnd, &mut self.title_buf, &mut self.title);
        self.has_owner = false;
        if let Some(owner) = root_owner(hwnd, pid) {
            self.has_owner = true;
            self.title_cut |= read_title(owner, &mut self.title_buf, &mut self.owner_title);
        }
        (Seen::Window, key, pid)
    }

    /// Look at the foreground and tell the redactor. True when the focus
    /// may have moved since the last look.
    fn observe(&mut self, t: Hns) -> bool {
        let (seen, hwnd, pid) = self.look();
        let changed = hwnd != self.last_hwnd || pid != self.last_pid;
        self.last_hwnd = hwnd;
        self.last_pid = pid;
        let exe = self.exe.as_ref().map(|e| e.name.as_str());
        let foreground = match (seen, exe) {
            (Seen::None, _) => Foreground::None,
            (Seen::Secure, _) => Foreground::SecureDesktop,
            (Seen::Unresolved, _) => Foreground::Unresolved,
            (Seen::Window, Some(exe)) => Foreground::Window(WindowInfo {
                exe,
                title: &self.title,
                title_cut: self.title_cut,
                owner_title: self.has_owner.then_some(self.owner_title.as_str()),
            }),
            (Seen::Unknown, _) | (Seen::Window, None) => Foreground::Unknown,
        };
        self.pending = foreground == Foreground::Unresolved;
        self.redactor
            .observe_foreground(t, foreground, changed, &mut self.out);
        // Another control of the same window has the focus: what was
        // known about the old one says nothing about this one.
        let focus = if hwnd != 0 && self.redactor.focus_wanted() {
            focus_control(HWND(hwnd as *mut _)).0 as isize
        } else {
            0
        };
        let moved = focus != self.last_focus;
        self.last_focus = focus;
        if moved && !changed {
            self.redactor.focus_invalidate(t, false);
        }
        self.redactor.tick(t, &mut self.out);
        changed || moved
    }
}

/// Whether an event may be given up when the writer has had no room for
/// a long time: the counts may, the start and the end of a redaction
/// never.
fn droppable(e: &InputEvent) -> bool {
    !matches!(
        e.kind,
        InputEventKind::RedactionStarted { .. } | InputEventKind::RedactionEnded { .. }
    )
}

/// The redaction state of one session, shared by its threads.
pub struct RedactionShared {
    state: Mutex<State>,
    tx: Sender<SinkMsg>,
    counters: Arc<Counters>,
    clock: SessionClock,
    /// Video, audio and input are being redacted. A copy of
    /// [`Redactor::screen_redacted`] for the callers that must not take
    /// the lock for every event (mouse moves).
    screen: AtomicBool,
    /// Wakes the focus probe thread.
    kick: Sender<()>,
}

impl RedactionShared {
    /// `keys_logging`: key events are recorded from the start. The receiver
    /// goes to [`run_focus_probe`].
    pub fn new(
        rules: RedactionRules,
        keys_logging: bool,
        tx: Sender<SinkMsg>,
        counters: Arc<Counters>,
        clock: SessionClock,
    ) -> (Arc<Self>, Receiver<()>) {
        let (kick, kicked) = bounded(1);
        let shared = Arc::new(Self {
            state: Mutex::new(State {
                redactor: Redactor::new(rules, true, keys_logging),
                exe: None,
                title: String::new(),
                title_cut: false,
                owner_title: String::new(),
                has_owner: false,
                title_buf: Vec::new(),
                last_hwnd: 0,
                last_pid: 0,
                pending: false,
                last_focus: 0,
                own_desktop: None,
                last_t: 0,
                out: Vec::new(),
                unsent: VecDeque::new(),
            }),
            tx,
            counters,
            clock,
            screen: AtomicBool::new(true),
            kick,
        });
        (shared, kicked)
    }

    fn observed(&self, st: &mut State, t: Hns) {
        if st.observe(t) {
            self.kick();
        }
    }

    fn kick(&self) {
        // Full means a wake-up is already waiting.
        let _ = self.kick.try_send(());
    }

    /// Run `f` on the state at the current session time, then publish what
    /// changed: the events, the flag and the counters.
    fn with<R>(&self, f: impl FnOnce(&mut State, Hns) -> R) -> R {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let t = self.clock.now().max(st.last_t);
        st.last_t = t;
        let r = f(&mut st, t);
        // Context, like lock state and hook health: recorded whether or
        // not input logging is on, and never blocking. Unlike those, an
        // event the writer has no room for is not dropped but offered
        // again, in order, at the next call (there is one per video
        // frame at least).
        let st = &mut *st;
        st.unsent.extend(st.out.drain(..));
        while let Some(e) = st.unsent.pop_front() {
            match self.tx.try_send(SinkMsg::Event(e)) {
                Ok(()) => {
                    self.counters.input_events.fetch_add(1, Relaxed);
                }
                Err(TrySendError::Full(SinkMsg::Event(e))) => {
                    st.unsent.push_front(e);
                    break;
                }
                // The writer is gone: the recording is over.
                Err(_) => {
                    self.counters.input_events_dropped.fetch_add(1, Relaxed);
                }
            }
        }
        while st.unsent.len() > MAX_UNSENT_EVENTS {
            let at = st.unsent.iter().position(droppable).unwrap_or(0);
            st.unsent.remove(at);
            self.counters.input_events_dropped.fetch_add(1, Relaxed);
        }
        self.screen.store(st.redactor.screen_redacted(), Relaxed);
        self.counters
            .redaction
            .store(redaction_code(st.redactor.active()), Relaxed);
        self.counters
            .redaction_spans
            .store(st.redactor.spans(), Relaxed);
        r
    }

    /// Look at the foreground window now and say what was seen.
    pub fn observe_window(&self) -> ForegroundSnapshot {
        self.with(|st, t| {
            self.observed(st, t);
            let redacted = st.redactor.screen_redacted();
            if redacted {
                return ForegroundSnapshot {
                    redacted,
                    ..Default::default()
                };
            }
            if st.pending {
                // Not judged yet: nothing about it is passed on. To the
                // caller this is the moment between two windows.
                return ForegroundSnapshot::default();
            }
            ForegroundSnapshot {
                hwnd: st.last_hwnd,
                // Of the application the name belongs to.
                pid: st.exe.as_ref().map_or(st.last_pid, |e| e.app_pid),
                exe: st.exe.as_ref().map(|e| e.name.clone()).unwrap_or_default(),
                title: st.title.clone(),
                redacted,
            }
        })
    }

    /// The last known state, without looking again.
    pub fn screen_redacted(&self) -> bool {
        self.screen.load(Relaxed)
    }

    /// For the video thread, once per frame slot and after it took the
    /// newest frame from the capture source: any frame it holds is older
    /// than this look at the foreground.
    pub fn video_gate(&self) -> (VideoGate, Hns) {
        self.with(|st, t| {
            self.observed(st, t);
            (st.redactor.video_gate(), t)
        })
    }

    /// See [`Redactor::video_resumed`]. `slot_pts`: the time of the slot
    /// the frame is about to be encoded for.
    pub fn video_resumed(&self, slot_pts: Hns) -> bool {
        self.with(|st, t| st.redactor.video_resumed(t, slot_pts, &mut st.out))
    }

    /// For the audio thread, once per read: look at the foreground and
    /// say which packets must be silent (see [`AudioGate`]).
    pub fn audio_gate(&self) -> AudioGate {
        self.with(|st, t| {
            self.observed(st, t);
            st.redactor.audio_gate(t)
        })
    }

    /// Key releases may have been missed (the hooks were blind, another
    /// window took the focus): keys that `is_down` says are no longer
    /// held are taken off the books.
    pub fn keys_checked(&self, is_down: impl Fn(u32) -> bool) {
        self.with(|st, _| st.redactor.forget_released(is_down));
    }

    /// A key went down or up while input logging is on.
    pub fn key(&self, vk: u32, down: bool) -> InputVerdict {
        self.with(|st, t| {
            self.observed(st, t);
            if down && is_password_edit(HWND(st.last_focus as *mut _)) {
                // Known at once, without waiting for UI Automation.
                st.redactor.focus_invalidate(t, false);
                if let Ok(q) = st.redactor.focus_begin(t) {
                    st.redactor.focus_answer(q, t, Some(true), &mut st.out);
                }
            }
            let verdict = st.redactor.key(t, vk, down, &mut st.out);
            if verdict == InputVerdict::Redact || crate::redaction::moves_focus(vk) {
                self.kick();
            }
            verdict
        })
    }

    /// A mouse button or the wheel was used while input logging is on.
    /// `press`: a button went down, which may move the keyboard focus.
    pub fn pointer(&self, counted: bool, press: bool) -> InputVerdict {
        self.with(|st, t| {
            self.observed(st, t);
            if press {
                st.redactor.focus_invalidate(t, true);
                self.kick();
            }
            st.redactor.pointer(t, counted)
        })
    }

    /// The system reported that the keyboard focus moved.
    pub fn focus_moved(&self) {
        self.with(|st, t| st.redactor.focus_invalidate(t, false));
        self.kick();
    }

    pub fn set_locked(&self, locked: bool) {
        self.with(|st, t| {
            st.redactor.set_locked(t, locked, &mut st.out);
            self.observed(st, t);
        });
    }

    /// New rules, applied to what is in front right now.
    pub fn set_rules(&self, rules: RedactionRules) {
        self.with(|st, t| {
            st.redactor.set_rules(rules);
            self.observed(st, t);
        });
    }

    pub fn set_keys_logging(&self, on: bool) {
        self.with(|st, t| st.redactor.set_keys_logging(t, on, &mut st.out));
        self.kick();
    }

    /// The recording is ending.
    pub fn finish(&self) {
        self.with(|st, t| st.redactor.finish(t, &mut st.out));
    }
}

/// UI Automation, with timeouts where the system has them.
fn create_automation() -> Option<IUIAutomation> {
    // SAFETY: COM is initialised on this thread; plain activation calls.
    unsafe {
        if let Ok(uia) =
            CoCreateInstance::<_, IUIAutomation2>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
        {
            // Without these a hung application holds a query for the
            // system default of many seconds. The focus would count as
            // unknown all the same; this only gets the next answer sooner.
            let _ = uia.SetConnectionTimeout(UIA_TIMEOUT_MS);
            let _ = uia.SetTransactionTimeout(UIA_TIMEOUT_MS);
            return Some(uia.into());
        }
        CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()
    }
}

/// Whether the element with the keyboard focus is a password field.
/// `None` when the question could not be answered.
fn focused_is_password(uia: &IUIAutomation) -> Option<bool> {
    // SAFETY: plain COM calls on an interface created on this thread.
    unsafe {
        let element = uia.GetFocusedElement().ok()?;
        element.CurrentIsPassword().ok().map(|b| b.as_bool())
    }
}

/// The focus probe thread: asks UI Automation whether the keyboard focus
/// is in a password field, a few times per second and whenever something
/// may have moved the focus, for as long as keys are being logged.
pub fn run_focus_probe(shared: Arc<RedactionShared>, kicked: Receiver<()>, stop: Arc<AtomicBool>) {
    let _com = ComGuard::mta();
    let uia = create_automation();
    if uia.is_none() {
        tracing::error!(
            "UI Automation is unavailable; password fields cannot be recognised, so no key is recorded"
        );
        shared.counters.add_notice(
            "password fields cannot be recognised on this system (UI Automation is unavailable); keys are not recorded"
                .into(),
        );
    }
    let mut failures = 0u64;
    while !stop.load(Relaxed) {
        match kicked.recv_timeout(FOCUS_POLL) {
            Ok(()) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if stop.load(Relaxed) {
            break;
        }
        // A name that may be a short one: ask the file system, with the
        // lock released, and look at the window again with the answer.
        if let Some((hwnd, pid, path)) = shared.with(|st, _| st.short_name_wanted()) {
            let long = long_file_name(&path);
            shared.with(|st, t| {
                st.short_name_answered(hwnd, pid, &path, long);
                shared.observed(st, t);
            });
        }
        let begin = shared.with(|st, t| {
            st.redactor
                .focus_wanted()
                .then(|| st.redactor.focus_begin(t).map_err(|until| until - t))
        });
        let query = match begin {
            // Keys are not being logged: nobody needs to know.
            None => continue,
            Some(Ok(q)) => q,
            Some(Err(wait)) => {
                // The application is still acting on a click or a key.
                let wait = wait.clamp(0, FOCUS_SETTLE) / HNS_PER_MS;
                std::thread::sleep(Duration::from_millis(wait as u64 + 1));
                match shared.with(|st, t| st.redactor.focus_begin(t)) {
                    Ok(q) => q,
                    // Something else moved the focus meanwhile; the kick
                    // it sent brings us back here.
                    Err(_) => continue,
                }
            }
        };
        let secure = uia.as_ref().and_then(focused_is_password);
        if secure.is_none() && uia.is_some() {
            failures += 1;
            if failures.is_power_of_two() {
                tracing::debug!(
                    failures,
                    "the focused element could not be queried; keys are not recorded until it can"
                );
            }
        }
        shared.with(|st, t| st.redactor.focus_answer(query, t, secure, &mut st.out));
    }
}
