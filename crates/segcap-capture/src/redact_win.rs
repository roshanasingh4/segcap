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
//! Two answers need more than that, and are found out on a thread of
//! their own (`segcap-identify`) with the lock released. Until they are
//! there the window counts as not yet judged ([`Foreground::Unresolved`]):
//!
//! - a file name that may be a short ("8.3") one is made a long name with
//!   `GetLongPathNameW`, a file system query that can take as long as a
//!   network drive takes. Only for a name with a tilde in it;
//! - the frame of a Store application (`ApplicationFrameHost.exe`) shows
//!   the application's own window only once the application has drawn
//!   it, which takes from a few hundred milliseconds to seconds after
//!   the frame came to the front. The frame carries the application's
//!   AppUserModelID from the start; the package it names says which
//!   executable the application is (`AppxManifest.xml`), and that is what
//!   the rules judge until the application's window is in the frame.
//!   Each package's manifest is read once (a package's full name includes
//!   its version, so an update is read afresh); when the family has
//!   several packages the newest decides, and packages that disagree
//!   leave the window unresolved.
//!
//! The first such lookup in a process is the slow one: it loads the
//! shell's property store and the package APIs and reads the manifest
//! from the disk. So a third thread (`segcap-read-ahead`) does that before
//! a frame is in front: once at the start (for the frames that are shown
//! then), and for every frame the frame host creates or shows
//! (`EVENT_OBJECT_CREATE`, `EVENT_OBJECT_SHOW`) as soon as it has its
//! AppUserModelID. Meanwhile it reads the manifests of all the main
//! packages registered for this user (as the package manager lists them),
//! one per pass of its loop, also while a frame waits for its id; only
//! the file read itself is made at background priority. So even a frame
//! that is shown and brought to the front at the same moment finds its
//! manifest in memory. It fills the manifests the identify thread reads
//! from, and keeps what the lookup named for that frame and
//! that AppUserModelID for half a second ([`crate::store_app`]). The frame
//! host shows a frame some tens of milliseconds before it is in front, and
//! a lookup made then does not wait for the package service while that
//! is busy starting the application. The identify thread reads the
//! frame's AppUserModelID again when the frame is in front and uses the
//! answer only for the same frame and the same id; otherwise it looks the
//! package up itself, as before.
//!
//! While there is no foreground window for longer than
//! [`crate::redaction::NO_FOREGROUND_GRACE`] (the shell takes about half a
//! second to bring some flyouts to the front), every top-level window
//! that can be seen is judged instead ([`Foreground::OnScreen`]): shown,
//! not minimised, not cloaked, with an area on the virtual screen.
//! Enumerating them and opening their processes is more than a look at
//! one window, so it is done outside the lock, by the video thread for
//! every frame slot and by the audio thread at most every
//! [`ON_SCREEN_RESCAN`], and only while there is no foreground window. The
//! input hooks never do it: they use the last collection if it is at most
//! [`ON_SCREEN_FRESH`] old, and otherwise count the screen as unknown.
//!
//! The identify thread is woken as soon as a window that cannot be judged
//! yet is seen, and does nothing else, so its answer comes within a
//! couple of milliseconds: well inside the
//! [`crate::redaction::NO_FOREGROUND_GRACE`] in which nothing is blacked
//! out.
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
    may_be_short_name, split_app_user_model_id, title_read, AudioGate, Foreground, InputVerdict,
    OnScreenVerdict, Redactor, TitleRead, VideoGate, FOCUS_SETTLE, TITLE_BUFFER_START,
};
use crate::stats::{redaction_code, Counters};
use crate::store_app::{FrameAnswers, ManifestCache, ManifestLookup, ManifestUse, ReadAhead};
use crate::winerr::ComGuard;
use crossbeam_channel::{bounded, Receiver, RecvTimeoutError, Sender, TrySendError};
use segcap_core::model::{Hns, InputEvent, InputEventKind, HNS_PER_MS};
use segcap_core::redaction::{is_app_frame_host, RedactionReason, RedactionRules, WindowInfo};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::core::BOOL;
use windows::core::{w, HSTRING, PCWSTR, PWSTR};
use windows::Management::Deployment::{PackageManager, PackageTypes};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HANDLE, HWND, LPARAM, PROPERTYKEY, RECT,
};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Storage::FileSystem::GetLongPathNameW;
use windows::Win32::Storage::Packaging::Appx::{
    GetPackagePathByFullName, GetPackagesByPackageFamily,
};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToString};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop,
    DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, HDESK, UOI_NAME,
};
use windows::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW,
    SetThreadPriority, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    THREAD_MODE_BACKGROUND_BEGIN, THREAD_MODE_BACKGROUND_END,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, CUIAutomation8, IUIAutomation, IUIAutomation2, SetWinEventHook, UnhookWinEvent,
    HWINEVENTHOOK,
};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EnumWindows, FindWindowExW, GetAncestor, GetClassNameW, GetForegroundWindow,
    GetGUIThreadInfo, GetShellWindow, GetSystemMetrics, GetWindowLongW, GetWindowRect,
    GetWindowThreadProcessId, InternalGetWindowText, IsIconic, IsWindowVisible,
    MsgWaitForMultipleObjects, PeekMessageW, CHILDID_SELF, EVENT_OBJECT_CREATE, EVENT_OBJECT_SHOW,
    GA_ROOTOWNER, GUITHREADINFO, GWL_STYLE, MSG, OBJID_WINDOW, PM_REMOVE, QS_ALLINPUT,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
};

/// How often the focus is asked about when nothing prompted a question.
/// Several answers fit into [`crate::redaction::FOCUS_FRESH`].
const FOCUS_POLL: Duration = Duration::from_millis(200);
/// How long UI Automation may wait for another process, in milliseconds.
/// Well inside [`crate::redaction::FOCUS_FRESH`]; an application that
/// does not answer in this time counts as "unknown".
const UIA_TIMEOUT_MS: u32 = 400;
/// How often the identify thread looks again at a frame whose
/// application it could not name yet (its AppUserModelID is not set yet).
const IDENTIFY_RETRY: Duration = Duration::from_millis(10);
/// After this long without an answer, looking again that often is not
/// worth it: the frame is black by now, and is looked at with every
/// wake-up and every [`IDENTIFY_IDLE`].
const IDENTIFY_RETRY_FOR: Duration = Duration::from_secs(2);
/// How long the identify thread sleeps when nothing waits for it.
const IDENTIFY_IDLE: Duration = Duration::from_millis(200);
/// `System.AppUserModel.ID`, {9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3} 5.
const PKEY_APP_USER_MODEL_ID: PROPERTYKEY = PROPERTYKEY {
    fmtid: windows::core::GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
    pid: 5,
};
/// Windows on the screen collected longer ago than this are not used: the
/// screen then counts as unknown. The video thread collects them for
/// every frame slot, so this is only reached when it is held up.
const ON_SCREEN_FRESH: Hns = 150 * HNS_PER_MS;
/// The audio thread reads every few milliseconds; it collects the windows
/// on the screen at most this often.
const ON_SCREEN_RESCAN: Hns = 20 * HNS_PER_MS;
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

/// The AppUserModelID of a window, from its shell property store: for a
/// Store application's frame, the ID of the application shown in it.
/// `None` when the window has none (yet).
fn window_app_id(hwnd: HWND) -> Option<String> {
    // SAFETY: COM is initialised on the calling thread; the PROPVARIANT is
    // cleared after it was read into a buffer of known length.
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd).ok()?;
        let mut value = store.GetValue(&PKEY_APP_USER_MODEL_ID).ok()?;
        let mut buf = [0u16; 512];
        let read = PropVariantToString(&value, &mut buf);
        let _ = PropVariantClear(&mut value);
        read.ok()?;
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let id = String::from_utf16_lossy(&buf[..n]);
        (!id.is_empty()).then_some(id)
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The packages of `family` registered for this user (usually one): each
/// one's full name, which includes its version, and its install folder.
fn family_packages(family: &str) -> Vec<(String, String)> {
    let family = wide(family);
    let mut count = 0u32;
    let mut len = 0u32;
    // SAFETY: sizes first, then buffers of those sizes; the returned
    // pointers point into `buf`, which outlives their use.
    unsafe {
        let first =
            GetPackagesByPackageFamily(PCWSTR(family.as_ptr()), &mut count, None, &mut len, None);
        if (first != ERROR_INSUFFICIENT_BUFFER && first != ERROR_SUCCESS) || count == 0 {
            return Vec::new();
        }
        let mut names = vec![PWSTR::null(); count as usize];
        let mut buf = vec![0u16; len as usize];
        if GetPackagesByPackageFamily(
            PCWSTR(family.as_ptr()),
            &mut count,
            Some(names.as_mut_ptr()),
            &mut len,
            Some(PWSTR(buf.as_mut_ptr())),
        ) != ERROR_SUCCESS
        {
            return Vec::new();
        }
        names
            .iter()
            .take(count as usize)
            .filter_map(|name| {
                let full_name = name.to_string().ok()?;
                let path = package_path(&full_name)?;
                Some((full_name, path))
            })
            .collect()
    }
}

/// The install folder of the package with this full name.
fn package_path(full_name: &str) -> Option<String> {
    let name = wide(full_name);
    let mut len = 0u32;
    // SAFETY: the size first, then a buffer of that size.
    unsafe {
        let _ = GetPackagePathByFullName(PCWSTR(name.as_ptr()), &mut len, None);
        if len == 0 {
            return None;
        }
        let mut path = vec![0u16; len as usize];
        if GetPackagePathByFullName(
            PCWSTR(name.as_ptr()),
            &mut len,
            Some(PWSTR(path.as_mut_ptr())),
        ) != ERROR_SUCCESS
        {
            return None;
        }
        let n = path.iter().position(|&c| c == 0).unwrap_or(path.len());
        Some(String::from_utf16_lossy(&path[..n]))
    }
}

/// The full names of the main packages registered for this user (the
/// system's own applications, such as Settings, included), from the
/// package manager. Only used to know which manifests to read ahead of
/// time, never to name a window: empty when it cannot be asked.
fn registered_packages() -> Vec<String> {
    let found = (|| -> windows::core::Result<Vec<String>> {
        let manager = PackageManager::new()?;
        // An empty user id: the user this process runs as.
        let packages = manager
            .FindPackagesByUserSecurityIdWithPackageTypes(&HSTRING::new(), PackageTypes::Main)?;
        Ok(packages
            .into_iter()
            .filter_map(|p| Some(p.Id().ok()?.FullName().ok()?.to_string()))
            .collect())
    })();
    found
        .inspect_err(|e| {
            tracing::debug!(hresult = format_args!("{:#010X}", e.code().0 as u32), "the packages registered for this user could not be listed; manifests are read when a frame is shown")
        })
        .unwrap_or_default()
}

/// Read the manifest of the package `full_name` ahead of time into the
/// manifests the lookups use, unless it was read already. True when it
/// was read now. The file is read at background priority (for the CPU and
/// the disk): nothing waits for it. Finding the package's folder is not.
fn read_package_ahead(full_name: &str) -> Option<bool> {
    if manifests().package_known(full_name) {
        return Some(false);
    }
    let folder = package_path(full_name)?;
    // SAFETY: changes the priority of the calling thread only, and is
    // undone below.
    let background =
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) }.is_ok();
    let xml = std::fs::read_to_string(std::path::Path::new(&folder).join("AppxManifest.xml"));
    if background {
        // SAFETY: as above.
        let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END) };
    }
    manifests().remember_package(full_name, &xml.ok()?);
    Some(true)
}

/// The manifests read so far, by this process's sessions together: a
/// package full name includes its version, so what they say never goes
/// stale.
fn manifests() -> &'static ManifestCache {
    static KNOWN: OnceLock<ManifestCache> = OnceLock::new();
    KNOWN.get_or_init(ManifestCache::new)
}

/// What lookups made ahead of time named for frames (see
/// [`FrameAnswers`]): filled by the read-ahead thread, used by the
/// identify thread.
fn frame_answers() -> &'static Mutex<FrameAnswers<isize>> {
    static ANSWERS: OnceLock<Mutex<FrameAnswers<isize>>> = OnceLock::new();
    ANSWERS.get_or_init(Default::default)
}

/// How the lookup of one packaged application went: the answer, and for
/// the log where the time went.
#[derive(Default)]
struct PackageLookup {
    /// The family's packages registered for this user.
    packages: usize,
    /// Time `GetPackagesByPackageFamily` and `GetPackagePathByFullName`
    /// took, in microseconds.
    packages_us: u64,
    manifest: ManifestLookup,
}

/// The executable's file name of the packaged application with this
/// AppUserModelID, from the manifests of its family's packages as they are
/// registered now (see [`ManifestCache::executable`]). Reads files: never
/// call it with the state lock held.
fn packaged_executable(app_id: &str, why: ManifestUse) -> PackageLookup {
    let mut out = PackageLookup::default();
    let Some((family, app)) = split_app_user_model_id(app_id) else {
        return out;
    };
    let started = Instant::now();
    let packages = family_packages(family);
    out.packages = packages.len();
    out.packages_us = started.elapsed().as_micros() as u64;
    if packages.is_empty() {
        return out;
    }
    out.manifest = manifests().executable(&packages, app, why, Instant::now(), |folder| {
        std::fs::read_to_string(std::path::Path::new(folder).join("AppxManifest.xml")).ok()
    });
    out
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

/// The top-level windows that can be seen right now, topmost first: shown,
/// not minimised, not cloaked by the window manager (a window on another
/// virtual desktop, a suspended Store application, a shell surface that
/// is closed), and with an area on the virtual screen. No message is sent
/// to any window.
fn windows_on_screen() -> Vec<HWND> {
    unsafe extern "system" fn collect(hwnd: HWND, list: LPARAM) -> BOOL {
        // SAFETY: `list` is the vector passed below, alive for the call.
        unsafe { (*(list.0 as *mut Vec<HWND>)).push(hwnd) };
        true.into()
    }
    let mut all: Vec<HWND> = Vec::new();
    // SAFETY: the callback only pushes to the vector it is given.
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&mut all as *mut Vec<HWND> as isize)) };
    // SAFETY: plain queries.
    let screen = unsafe {
        let (x, y) = (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
        );
        RECT {
            left: x,
            top: y,
            right: x + GetSystemMetrics(SM_CXVIRTUALSCREEN),
            bottom: y + GetSystemMetrics(SM_CYVIRTUALSCREEN),
        }
    };
    all.retain(|&hwnd| {
        // SAFETY: plain queries on window handles; stale ones fail, and a
        // window that cannot be asked counts as visible.
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return false;
            }
            let mut r = RECT::default();
            if GetWindowRect(hwnd, &mut r).is_err() {
                return false;
            }
            let inside = r.right.min(screen.right) > r.left.max(screen.left)
                && r.bottom.min(screen.bottom) > r.top.max(screen.top);
            if !inside {
                return false;
            }
            let mut cloaked = 0u32;
            let asked = DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                &mut cloaked as *mut u32 as *mut core::ffi::c_void,
                std::mem::size_of::<u32>() as u32,
            );
            !(asked.is_ok() && cloaked != 0)
        }
    });
    all
}

/// A window that could be seen while there was no foreground window.
struct OnScreenWindow {
    /// Empty when the program cannot be named.
    exe: String,
    title: String,
    title_cut: bool,
}

/// The windows on the screen at one moment.
struct OnScreen {
    /// Session time read before they were collected.
    at: Hns,
    windows: Vec<OnScreenWindow>,
    took_us: u64,
}

/// The program name of a window on the screen: empty when it cannot be
/// named (the rules then call it unknown). The frame of a Store
/// application is named by the application's window in it, and a short
/// file name is not used. Nothing is kept between calls, so a process id
/// that is used again is never taken for the program it was.
fn on_screen_name(hwnd: HWND, pid: u32) -> String {
    let name = file_name(&image_path(pid)).to_string();
    if is_app_frame_host(&name) {
        return hosted_pid(hwnd, pid)
            .map(|hosted| file_name(&image_path(hosted)).to_string())
            .filter(|n| !may_be_short_name(n))
            .unwrap_or_default();
    }
    if may_be_short_name(&name) {
        return String::new();
    }
    name
}

/// Every window that can be seen ([`windows_on_screen`]), named. Enumerates
/// windows and opens processes: never call it with the state lock held.
fn collect_on_screen() -> Vec<OnScreenWindow> {
    let mut buf = Vec::new();
    windows_on_screen()
        .into_iter()
        .filter_map(|hwnd| {
            let mut pid = 0u32;
            // SAFETY: valid out pointer; a window that is gone gives 0.
            if unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) } == 0 || pid == 0 {
                return None;
            }
            let mut title = String::new();
            let title_cut = read_title(hwnd, &mut buf, &mut title);
            Some(OnScreenWindow {
                exe: on_screen_name(hwnd, pid),
                title,
                title_cut,
            })
        })
        .collect()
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
    /// system about, which the identify thread does.
    short_path: Option<String>,
    /// A window of the frame host: the host's own path. Until the
    /// application's own window is found in it, the frame is looked into
    /// again at every look.
    frame: Option<String>,
    /// The identify thread was asked about the frame's application, and
    /// when.
    asked: Option<Instant>,
    /// The application's own window is in the frame, but its process
    /// cannot be read: what the package says is not trusted over the
    /// process that is actually there, so the window is not judged.
    hosted_unreadable: bool,
}

impl Exe {
    /// A frame whose application's own window has not been found (yet).
    fn hosted_pending(&self) -> bool {
        self.frame.is_some() && self.app_pid == self.pid
    }

    /// A frame of a packaged application that has no name for the rules
    /// yet: neither its window nor its package said which it is.
    fn empty_frame(&self) -> bool {
        self.hosted_pending() && is_app_frame_host(&self.name)
    }

    /// The window cannot be judged by the rules yet.
    fn unresolved(&self) -> bool {
        self.short_path.is_some() || self.empty_frame() || self.hosted_unreadable
    }

    /// The name and process of the application in a frame, from its own
    /// window in the frame, if that is there now.
    fn find_hosted(&mut self, hwnd: HWND) {
        let Some(hosted) = hosted_pid(hwnd, self.pid) else {
            return;
        };
        let path = image_path(hosted);
        // An application process that cannot be read (it is protected, or
        // has just exited) is unknown, whatever its package said: the
        // package names the application the frame was opened for, the
        // process is what is shown in it now.
        self.hosted_unreadable = path.is_empty();
        if path.is_empty() {
            return;
        }
        self.name = file_name(&path).to_string();
        self.short_path = may_be_short_name(&self.name).then_some(path);
        self.app_pid = hosted;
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
    /// Since when there has been no foreground window.
    nothing_since: Option<Hns>,
    /// The windows on the screen, collected outside the lock by the video
    /// and audio threads while there is no foreground window.
    on_screen: Option<OnScreen>,
    /// The last verdict on the screen, to log only its changes.
    on_screen_verdict: Option<OnScreenVerdict>,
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
        if let Some(e) = self.exe.as_mut().filter(|e| e.hwnd == key && e.pid == pid) {
            // A frame whose application's window was not found yet is
            // looked into again: that window appears a while after the
            // frame.
            if e.hosted_pending() {
                e.find_hosted(hwnd);
            }
            return true;
        }
        let path = image_path(pid);
        if path.is_empty() {
            self.exe = None;
            return false;
        }
        let name = file_name(&path).to_string();
        let frame = is_app_frame_host(&name).then(|| path.clone());
        let mut exe = Exe {
            hwnd: key,
            pid,
            short_path: may_be_short_name(&name).then_some(path),
            name,
            app_pid: pid,
            frame,
            asked: None,
            hosted_unreadable: false,
        };
        if exe.frame.is_some() {
            // The frame host shows the windows of packaged applications.
            // A rule names the application, so look for it. Until it is
            // found, here or by its package, the window is not judged at
            // all (`Exe::unresolved`).
            exe.short_path = None;
            exe.find_hosted(hwnd);
        }
        self.exe = Some(exe);
        true
    }

    /// The path the identify thread should look up, and the window it is
    /// for.
    fn short_name_wanted(&self) -> Option<(isize, u32, String)> {
        let e = self.exe.as_ref()?;
        Some((e.hwnd, e.pid, e.short_path.clone()?))
    }

    /// The frame whose application the identify thread should name from
    /// its package: one that has no name yet and was not asked about in
    /// the last `again`.
    fn frame_app_wanted(&mut self, again: Duration) -> Option<(isize, u32)> {
        let e = self.exe.as_mut().filter(|e| e.empty_frame())?;
        if e.asked.is_some_and(|at| at.elapsed() < again) {
            return None;
        }
        e.asked = Some(Instant::now());
        Some((e.hwnd, e.pid))
    }

    /// The answer to [`State::frame_app_wanted`]: the executable the
    /// frame's package names for its application.
    fn frame_app_answered(&mut self, hwnd: isize, pid: u32, exe: Option<String>) {
        let Some(e) = self.exe.as_mut() else { return };
        if e.hwnd != hwnd || e.pid != pid || !e.empty_frame() {
            // Another window by now, or its own window was found.
            return;
        }
        if let Some(exe) = exe.filter(|x| !x.is_empty()) {
            e.name = exe;
        }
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

    /// The rules' verdict on the windows on the screen
    /// ([`Foreground::OnScreen`]), if they were collected after there was
    /// last a foreground window and not longer than [`ON_SCREEN_FRESH`]
    /// before `t`. `None` otherwise: then nothing in front counts as
    /// unknown, as it did before anything was collected.
    fn judge_on_screen(&mut self, t: Hns) -> Option<OnScreenVerdict> {
        let since = self.nothing_since?;
        let seen = self
            .on_screen
            .as_ref()
            .filter(|s| s.at >= since && t - s.at <= ON_SCREEN_FRESH)?;
        let verdict = self
            .redactor
            .judge_on_screen(seen.windows.iter().map(|w| WindowInfo {
                exe: &w.exe,
                title: &w.title,
                title_cut: w.title_cut,
                owner_title: None,
            }));
        if self.on_screen_verdict != Some(verdict) {
            self.on_screen_verdict = Some(verdict);
            tracing::debug!(
                windows = seen.windows.len(),
                unnamed = seen.windows.iter().filter(|w| w.exe.is_empty()).count(),
                verdict = verdict.reason.map_or("clear", RedactionReason::as_str),
                took_us = seen.took_us,
                "no foreground window: judged the windows on the screen"
            );
        }
        Some(verdict)
    }

    /// Look at the foreground and tell the redactor. True when the focus
    /// may have moved since the last look.
    fn observe(&mut self, t: Hns) -> bool {
        let (seen, hwnd, pid) = self.look();
        let changed = hwnd != self.last_hwnd || pid != self.last_pid;
        self.last_hwnd = hwnd;
        self.last_pid = pid;
        let on_screen = if matches!(seen, Seen::None) {
            self.nothing_since.get_or_insert(t);
            self.redactor
                .no_foreground_grace_over(t)
                .then(|| self.judge_on_screen(t))
                .flatten()
        } else {
            self.nothing_since = None;
            self.on_screen = None;
            self.on_screen_verdict = None;
            None
        };
        let exe = self.exe.as_ref().map(|e| e.name.as_str());
        let foreground = match (seen, exe) {
            (Seen::None, _) => on_screen.map_or(Foreground::None, Foreground::OnScreen),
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
    /// Wakes the identify thread.
    identify: Sender<()>,
    /// Its end of that channel, until the thread is started.
    identify_rx: Mutex<Option<Receiver<()>>>,
    /// There was no foreground window at the last look: the video and
    /// audio threads collect the windows on the screen before they take
    /// the lock.
    nothing_in_front: AtomicBool,
    /// When the audio thread last collected them.
    last_scan: AtomicI64,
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
        let (identify, identify_rx) = bounded(1);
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
                nothing_since: None,
                on_screen: None,
                on_screen_verdict: None,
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
            identify,
            identify_rx: Mutex::new(Some(identify_rx)),
            nothing_in_front: AtomicBool::new(false),
            last_scan: AtomicI64::new(i64::MIN),
        });
        (shared, kicked)
    }

    fn observed(&self, st: &mut State, t: Hns) {
        if st.observe(t) {
            self.kick();
        }
        if st.pending {
            // A window that cannot be judged yet: the identify thread
            // finds out what it is. Full means it is awake already.
            let _ = self.identify.try_send(());
        }
    }

    /// While there is no foreground window: the windows on the screen,
    /// collected here, without the lock (it enumerates windows and opens
    /// processes). Only the video and audio threads do this; the input
    /// hooks use what they collected, or count the screen as unknown.
    /// `always`: also when the last collection is recent (the video thread,
    /// so that a frame is only shown on a judgement made after it was
    /// taken).
    fn scan_screen(&self, always: bool) -> Option<OnScreen> {
        if !self.nothing_in_front.load(Relaxed) {
            return None;
        }
        let at = self.clock.now();
        if !always && at - self.last_scan.load(Relaxed) < ON_SCREEN_RESCAN {
            return None;
        }
        self.last_scan.store(at, Relaxed);
        let started = Instant::now();
        let windows = collect_on_screen();
        Some(OnScreen {
            at,
            windows,
            took_us: started.elapsed().as_micros() as u64,
        })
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
        self.nothing_in_front
            .store(st.nothing_since.is_some(), Relaxed);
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
        // Collected after the frame was taken, like the look below.
        let seen = self.scan_screen(true);
        self.with(|st, t| {
            st.on_screen = seen.or(st.on_screen.take());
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
        let seen = self.scan_screen(false);
        self.with(|st, t| {
            st.on_screen = seen.or(st.on_screen.take());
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
    // The answers that are slow to get have a thread of their own, so
    // that they never wait for UI Automation, which can take up to
    // `UIA_TIMEOUT_MS` for an application that is starting.
    let identify_rx = shared
        .identify_rx
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    let identify = identify_rx.and_then(|rx| {
        let (shared, stop) = (shared.clone(), stop.clone());
        std::thread::Builder::new()
            .name("segcap-identify".into())
            .spawn(move || run_identify(shared, rx, stop))
            .inspect_err(|e| {
                tracing::error!(error = %e, "the identify thread could not be started; Store applications and short file names are judged only once their windows say what they are")
            })
            .ok()
    });
    let read_ahead = {
        let stop = stop.clone();
        std::thread::Builder::new()
            .name("segcap-read-ahead".into())
            .spawn(move || run_read_ahead(stop))
            .inspect_err(|e| {
                tracing::warn!(error = %e, "the read-ahead thread could not be started; Store applications are named from their packages when they come to the front")
            })
            .ok()
    };
    run_focus_queries(&shared, kicked, &stop);
    // The identify thread checks the stop flag at least every
    // `IDENTIFY_IDLE`. The read-ahead thread checks it after its warm-up,
    // after listing the packages and before every frame lookup and
    // package read, which each take milliseconds. Either can be held up
    // by a file system query (a network drive) or the package service:
    // then it is left to end by itself.
    let deadline = Instant::now() + Duration::from_millis(500);
    for h in [identify, read_ahead].into_iter().flatten() {
        while !h.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if h.is_finished() {
            let _ = h.join();
        }
    }
}

/// The class of the frame windows of `ApplicationFrameHost.exe`.
const APP_FRAME_CLASS: &str = "ApplicationFrameWindow";

/// Whether `hwnd` is a frame of a Store application, by its class. No
/// message is sent to the window.
fn is_app_frame_window(hwnd: HWND) -> bool {
    let mut class = [0u16; 64];
    // SAFETY: the buffer and its length go together; a stale handle gives 0.
    let n = unsafe { GetClassNameW(hwnd, &mut class) }.max(0) as usize;
    String::from_utf16_lossy(&class[..n]) == APP_FRAME_CLASS
}

/// The frames of Store applications that exist now, shown or hidden (the
/// frame host keeps hidden frames to use again).
fn app_frames() -> Vec<HWND> {
    let class = wide(APP_FRAME_CLASS);
    let mut frames = Vec::new();
    let mut after = None;
    // There are a few dozen at most.
    for _ in 0..1024 {
        // SAFETY: a plain query of the top-level windows by class name.
        let Some(frame) =
            unsafe { FindWindowExW(None, after, PCWSTR(class.as_ptr()), PCWSTR::null()) }
                .ok()
                .filter(|f| !f.is_invalid())
        else {
            break;
        };
        frames.push(frame);
        after = Some(frame);
    }
    frames
}

thread_local! {
    /// Frames the WinEvent callback of the read-ahead thread saw created or
    /// shown, for that thread's loop to look at.
    static SHOWN_FRAMES: RefCell<Vec<isize>> = const { RefCell::new(Vec::new()) };
}

unsafe extern "system" fn frame_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    let _ = std::panic::catch_unwind(|| {
        if (event == EVENT_OBJECT_CREATE || event == EVENT_OBJECT_SHOW)
            && id_object == OBJID_WINDOW.0
            && id_child == CHILDID_SELF as i32
            && !hwnd.is_invalid()
            && is_app_frame_window(hwnd)
        {
            SHOWN_FRAMES.with(|f| f.borrow_mut().push(hwnd.0 as isize));
        }
    });
}

/// What it takes to name a Store application from its package, done before
/// one comes to the front: on a hosted runner the first lookup in a fresh
/// process took 25 to 108 ms, and once 445 ms, which is longer than the
/// grace before an unidentified window is blacked out. Part of it is paid
/// once per process (loading the shell's property store and the package
/// APIs), part once per package (reading its manifest from the disk), and
/// the query for the family's packages (1 to 25 ms measured, the longer
/// times while the system was starting that application) every time.
///
/// At the start: the property store and the package query are used once,
/// and the packages of the frames that are shown are read. Then every frame
/// the frame host creates or shows is read as soon as it has its
/// AppUserModelID, which is usually before it is in front. What is read
/// goes into the same [`ManifestCache`] the identify thread uses, and what
/// it named for the frame into [`FrameAnswers`]; the identify thread
/// decides, with the frame's AppUserModelID read when it is in front (see
/// [`crate::store_app`]).
fn run_read_ahead(stop: Arc<AtomicBool>) {
    let _com = ComGuard::mta();
    let started = Instant::now();
    // SAFETY: a plain query; a null handle just has no property store.
    let _ = window_app_id(unsafe { GetShellWindow() });
    let app_id_us = started.elapsed().as_micros() as u64;
    let queried = Instant::now();
    // A family that is not installed: the query is made all the same.
    let _ = family_packages("segcap.warmup_0000000000000");
    let packages_us = queried.elapsed().as_micros() as u64;
    let mut ahead = ReadAhead::new();
    // Only the frames that are shown: the frame host keeps hidden frames
    // to use again, and one that is shown later is looked up then. A
    // shown frame without an AppUserModelID (the frame host keeps such a
    // frame visible, probably cloaked) is looked at for up to
    // `READ_AHEAD_WAIT`; the package reads below go on meanwhile.
    let frames: Vec<HWND> = app_frames()
        .into_iter()
        // SAFETY: a plain query; a stale handle is not visible.
        .filter(|&f| unsafe { IsWindowVisible(f) }.as_bool())
        .collect();
    for &frame in &frames {
        ahead.shown(frame.0 as isize, Instant::now());
    }
    let seen = look_at_frames(&mut ahead, &stop);
    tracing::debug!(
        app_id_us,
        packages_us,
        frames = frames.len(),
        frames_looked_up = seen.frames,
        named = seen.named,
        manifests_read = seen.manifests_read,
        took_us = started.elapsed().as_micros() as u64,
        "Store application lookup warmed up"
    );
    if stop.load(Relaxed) {
        return;
    }
    // One hook per event: a range from EVENT_OBJECT_CREATE to
    // EVENT_OBJECT_SHOW would also bring EVENT_OBJECT_DESTROY, for every
    // window of every process.
    let hooks = [EVENT_OBJECT_CREATE, EVENT_OBJECT_SHOW].map(|event| {
        // SAFETY: out-of-context: the callback runs on this thread, while
        // it pumps messages below; unhooked before the thread ends.
        let hook = unsafe {
            SetWinEventHook(
                event,
                event,
                None,
                Some(frame_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        if hook.is_invalid() {
            tracing::debug!(event, "SetWinEventHook failed; a Store application's frame may be looked up only when it comes to the front");
        }
        hook
    });
    // Then the manifests of every package registered for this user, one
    // at a time between frames, so that a Store application started later
    // in the recording is named from memory even when its frame comes to
    // the front at the same moment it is shown.
    let read_started = Instant::now();
    let mut to_read = if stop.load(Relaxed) {
        Vec::new()
    } else {
        registered_packages()
    };
    let listed = to_read.len();
    let (mut read, mut failures) = (0u32, 0u32);
    let mut msg = MSG::default();
    while !stop.load(Relaxed) {
        // Packages left to read: no wait (frames waiting for their id are
        // looked at between the reads). Otherwise frames waiting: looked
        // at again soon.
        let wait = if !to_read.is_empty() {
            Duration::ZERO
        } else if ahead.is_waiting() {
            IDENTIFY_RETRY
        } else {
            IDENTIFY_IDLE
        };
        // SAFETY: no handles; wakes for any message to this thread.
        let _ =
            unsafe { MsgWaitForMultipleObjects(None, false, wait.as_millis() as u32, QS_ALLINPUT) };
        // SAFETY: the messages of this thread, dispatched to the callback.
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            // SAFETY: a message just taken from this thread's queue.
            unsafe { DispatchMessageW(&msg) };
        }
        let now = Instant::now();
        for frame in SHOWN_FRAMES.with(|f| std::mem::take(&mut *f.borrow_mut())) {
            ahead.shown(frame, now);
        }
        if ahead.is_waiting() {
            let seen = look_at_frames(&mut ahead, &stop);
            if seen.frames > 0 {
                tracing::debug!(
                    frames_looked_up = seen.frames,
                    named = seen.named,
                    manifests_read = seen.manifests_read,
                    packages_us = seen.packages_us,
                    manifest_us = seen.manifest_us,
                    took_us = seen.took_us,
                    "a Store application's package read ahead"
                );
            }
        }
        // One package per pass, also while frames wait for their id: a
        // frame that never gets one (created but not shown) would
        // otherwise hold the reads up for `READ_AHEAD_WAIT`. A read takes
        // about half a millisecond with a warm disk, and the frames are
        // looked at first in every pass.
        if stop.load(Relaxed) {
            break;
        }
        if let Some(name) = to_read.pop() {
            match read_package_ahead(&name) {
                Some(true) => read += 1,
                Some(false) => {}
                None => failures += 1,
            }
            if to_read.is_empty() {
                tracing::debug!(
                    packages = listed,
                    manifests_read = read,
                    failures,
                    took_us = read_started.elapsed().as_micros() as u64,
                    "Store application manifests read ahead"
                );
            }
        }
    }
    for hook in hooks {
        if !hook.is_invalid() {
            // SAFETY: installed above on this thread, removed once.
            let _ = unsafe { UnhookWinEvent(hook) };
        }
    }
}

/// What [`look_at_frames`] did.
#[derive(Default)]
struct FramesSeen {
    /// Frames whose package was looked up.
    frames: u32,
    /// Of them, the ones it named an executable for.
    named: u32,
    /// Manifests read from the disk for them.
    manifests_read: u32,
    /// Time the package queries took, in microseconds.
    packages_us: u64,
    /// Time reading and parsing manifests took, in microseconds.
    manifest_us: u64,
    took_us: u64,
}

/// Look at the frames that are waiting: look up the package of each one
/// that has its AppUserModelID now, until `stop` is set.
fn look_at_frames(ahead: &mut ReadAhead<isize>, stop: &AtomicBool) -> FramesSeen {
    let started = Instant::now();
    let mut seen = FramesSeen::default();
    for frame in ahead.due() {
        if stop.load(Relaxed) {
            break;
        }
        let id = window_app_id(HWND(frame as *mut _));
        if !ahead.looked(frame, id.as_deref(), Instant::now()) {
            // No id yet: looked at again.
            continue;
        }
        let Some(id) = id else { continue };
        let queried = Instant::now();
        let lookup = packaged_executable(&id, ManifestUse::ReadAhead);
        frame_answers()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .put(frame, &id, lookup.manifest.exe.as_deref(), queried);
        seen.frames += 1;
        seen.named += u32::from(lookup.manifest.exe.is_some());
        seen.manifests_read += lookup.manifest.read;
        seen.packages_us += lookup.packages_us;
        seen.manifest_us += lookup.manifest.read_us;
    }
    seen.took_us = started.elapsed().as_micros() as u64;
    seen
}

/// The identify thread: long file names, and the application in a Store
/// application's frame, as soon as a window that needs one is in front.
fn run_identify(shared: Arc<RedactionShared>, kicked: Receiver<()>, stop: Arc<AtomicBool>) {
    // The shell's window property store is a COM object.
    let _com = ComGuard::mta();
    // Its first use on a thread loads and sets up what it needs; done now,
    // not when the first frame waits for it (see `run_read_ahead`).
    // SAFETY: a plain query; a null handle just has no property store.
    let _ = window_app_id(unsafe { GetShellWindow() });
    // The frame being asked about again, and since when.
    let mut retrying: Option<(isize, u32, Instant)> = None;
    while !stop.load(Relaxed) {
        let wait = match retrying {
            Some((_, _, since)) if since.elapsed() < IDENTIFY_RETRY_FOR => IDENTIFY_RETRY,
            _ => IDENTIFY_IDLE,
        };
        match kicked.recv_timeout(wait) {
            Ok(()) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if stop.load(Relaxed) {
            break;
        }
        // A name that may be a short one: ask the file system, and look
        // at the window again with the answer.
        if let Some((hwnd, pid, path)) = shared.with(|st, _| st.short_name_wanted()) {
            let long = long_file_name(&path);
            shared.with(|st, t| {
                st.short_name_answered(hwnd, pid, &path, long);
                shared.observed(st, t);
            });
        }
        // A frame without a name: its package says which application it
        // shows.
        let again = match retrying {
            Some((_, _, since)) if since.elapsed() < IDENTIFY_RETRY_FOR => IDENTIFY_RETRY,
            _ => IDENTIFY_IDLE,
        };
        let Some((hwnd, pid)) = shared.with(|st, _| st.frame_app_wanted(again)) else {
            if shared.with(|st, _| st.exe.as_ref().is_none_or(|e| !e.empty_frame())) {
                retrying = None;
            }
            continue;
        };
        let asked = Instant::now();
        let id = window_app_id(HWND(hwnd as *mut _));
        let app_id_us = asked.elapsed().as_micros() as u64;
        let has_id = id.is_some();
        // Looked up for this frame with this id a moment ago, when the
        // frame was shown: that answer, if it is fresh.
        let ahead = id.as_deref().and_then(|id| {
            frame_answers()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(hwnd, id, Instant::now())
        });
        let read_ahead = ahead.is_some();
        let (exe, lookup) = match ahead {
            Some(exe) => (Some(exe), PackageLookup::default()),
            None => {
                let mut lookup = id
                    .map(|id| packaged_executable(&id, ManifestUse::Decide))
                    .unwrap_or_default();
                (lookup.manifest.exe.take(), lookup)
            }
        };
        let named = exe.is_some();
        if retrying.is_none() || named {
            tracing::debug!(
                has_app_id = has_id,
                named,
                took_us = asked.elapsed().as_micros() as u64,
                read_ahead,
                app_id_us,
                packages = lookup.packages,
                packages_us = lookup.packages_us,
                manifests_read = lookup.manifest.read,
                manifest_us = lookup.manifest.read_us,
                "a Store application's frame without its window: named from its package"
            );
        }
        shared.with(|st, t| {
            st.frame_app_answered(hwnd, pid, exe);
            shared.observed(st, t);
        });
        retrying = match retrying {
            _ if named => None,
            Some((h, p, since)) if h == hwnd && p == pid => Some((h, p, since)),
            _ => Some((hwnd, pid, Instant::now())),
        };
    }
}

/// The focus queries of [`run_focus_probe`].
fn run_focus_queries(shared: &Arc<RedactionShared>, kicked: Receiver<()>, stop: &AtomicBool) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::WPARAM;
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};

    #[test]
    fn the_shell_window_is_not_a_store_frame() {
        // SAFETY: a plain query.
        let shell = unsafe { GetShellWindow() };
        assert!(!is_app_frame_window(shell));
        for frame in app_frames() {
            let mut class = [0u16; 64];
            // SAFETY: the buffer and its length go together. A frame
            // closed since it was listed gives 0: not a frame any more.
            if unsafe { GetClassNameW(frame, &mut class) } == 0 {
                continue;
            }
            assert!(is_app_frame_window(frame));
        }
    }

    #[test]
    fn a_family_that_is_not_installed_has_no_packages() {
        let _com = ComGuard::mta();
        assert!(family_packages("segcap.warmup_0000000000000").is_empty());
        let none = packaged_executable("segcap.warmup_0000000000000!App", ManifestUse::Decide);
        assert_eq!((none.packages, none.manifest.exe), (0, None));
        let bad = packaged_executable("not an application id", ManifestUse::Decide);
        assert_eq!((bad.packages, bad.manifest.exe), (0, None));
    }

    #[test]
    fn registered_packages_are_read_ahead_once() {
        let candidates: Vec<String> = registered_packages()
            .into_iter()
            .filter(|n| package_path(n).is_some())
            .collect();
        assert!(
            !candidates.is_empty(),
            "the package manager lists no package with a folder for this user; \
             every Windows user has the system's own applications registered"
        );
        // A package this process has not read yet (another test may have
        // read some of them already), read now.
        let read = candidates
            .iter()
            .find(|n| read_package_ahead(n) == Some(true))
            .expect("the manifest of a registered package that was not read yet can be read");
        assert!(manifests().package_known(read));
        assert_eq!(read_package_ahead(read), Some(false), "read once");
    }

    /// The frames of Store applications that have an AppUserModelID now.
    fn frames_with_an_id() -> Vec<(HWND, String)> {
        app_frames()
            .into_iter()
            .filter_map(|f| Some((f, window_app_id(f)?)))
            .collect()
    }

    /// Store frames that this test started: when it ends, also when it
    /// fails, every shown frame that was not there before it started
    /// Settings is asked to close, with an AppUserModelID or without one
    /// (best effort: Settings may still be starting).
    struct Opened(Option<Vec<HWND>>);

    impl Drop for Opened {
        fn drop(&mut self) {
            let Some(before) = &self.0 else { return };
            for frame in app_frames() {
                // SAFETY: plain queries and a request to close; a stale
                // handle fails.
                unsafe {
                    if !before.contains(&frame) && IsWindowVisible(frame).as_bool() {
                        let _ = PostMessageW(Some(frame), WM_CLOSE, WPARAM(0), LPARAM(0));
                    }
                }
            }
        }
    }

    #[test]
    fn a_frame_read_ahead_is_named_the_same_way_when_it_is_in_front() {
        let _com = ComGuard::mta();
        // A Store application's frame to look at: one that is there, or
        // Settings, which every Windows desktop has, started for this.
        let mut opened = Opened(None);
        let mut frames = frames_with_an_id();
        if frames.is_empty() {
            opened.0 = Some(app_frames());
            let _ = std::process::Command::new("explorer.exe")
                .arg("ms-settings:")
                .spawn();
            let deadline = Instant::now() + Duration::from_secs(30);
            while frames.is_empty() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
                frames = frames_with_an_id();
            }
        }
        assert!(
            !frames.is_empty(),
            "no Store application frame with an AppUserModelID within 30 s of \
             starting Settings: this test needs a desktop session that can run it"
        );
        let mut ahead = ReadAhead::new();
        for (frame, _) in &frames {
            ahead.shown(frame.0 as isize, Instant::now());
        }
        let seen = look_at_frames(&mut ahead, &AtomicBool::new(false));
        assert!(seen.frames >= 1, "a frame with an id is looked up");
        assert!(seen.named >= 1, "and named: {} frames", frames.len());
        let mut named = 0;
        for (frame, id) in &frames {
            // What a window waits for comes from memory now, and is the
            // same answer.
            let ahead = packaged_executable(id, ManifestUse::ReadAhead);
            let decided = packaged_executable(id, ManifestUse::Decide);
            assert_eq!(decided.manifest.exe, ahead.manifest.exe, "{frame:?}");
            assert_eq!(decided.manifest.read, 0, "{frame:?}");
            named += usize::from(decided.manifest.exe.is_some());
        }
        assert!(named >= 1, "a frame is named from its package");
    }
}
