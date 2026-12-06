//! segcap recorder window and tray. Commands and events are documented in
//! app/README.md; the recorder boundary is the `Engine` trait in
//! engine/src/engine.rs.
//!
//! Only the window, the tray and the shortcut live here. Everything with
//! logic of its own is in the `segcap-app-engine` crate (`engine/`), which
//! is tested without the window toolkit; this crate has no tests.

use segcap_app_engine::engine::{
    self, BacklogAtRisk, Engine, EngineEvent, EngineFailure, Enrollment, EventSink, MockEngine,
    MockOptions, RecentSession, RecorderState, SelfCapture, Settings, Status,
};
use segcap_app_engine::real::RealEngine;
use segcap_app_engine::session_end::{self, SessionEnd, SessionEndEvent, SessionEndLimits};
use segcap_app_engine::shell::{
    resume_on_launch, seal_before_quit, tray_click, tray_menu, tray_toggle_enabled,
    tray_toggle_label, tray_tooltip, ExitGate, MissedErrors, StatusPusher, TrayMenu,
};
use serde::Serialize;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutEvent, ShortcutState};
use tauri_plugin_opener::OpenerExt;

mod updater;

const MAIN: &str = "main";

struct AppState {
    engine: Arc<dyn Engine>,
    tray: Mutex<Option<TrayHandles>>,
    /// The pause shortcut currently registered with the OS, if any.
    hotkey: Mutex<Option<String>>,
    /// Closed while the app quits or installs an update: no recording
    /// starts then.
    gate: Arc<ExitGate>,
    /// Held by whoever is about to end the process (an install the user
    /// asked for, or quit), from before the seal until the process ends or
    /// the attempt is given up. A quit clicked during an install waits
    /// here and then runs.
    exit: Mutex<()>,
    /// Every status the window and the tray are sent goes through here:
    /// one at a time, read when it is sent, and not twice in a row.
    pushed: StatusPusher,
    /// Whether the window is left out of recordings: the answer for the
    /// window that exists now, set each time one is created.
    self_capture: Mutex<SelfCapture>,
    /// Listens for the end of the Windows session for as long as the app
    /// runs (see `engine::session_end`).
    _session_end: Mutex<Option<session_end::SessionEndWatch>>,
    /// Held while the window is being created: one at a time.
    window_making: Mutex<()>,
    /// Errors raised while no window was open, for the next one.
    missed: MissedErrors,
}

impl AppState {
    /// Engine status plus the facts only the app layer knows.
    fn status(&self) -> Status {
        let mut status = self.engine.status();
        status.hotkey_registered = self.hotkey.lock().unwrap().is_some();
        status.self_capture = *self.self_capture.lock().unwrap();
        status
    }
}

/// The tray icon and its menus. There is one menu per meaning of the
/// first item (start, stop, "Starting..."), all built once and kept for
/// the life of the app: a state change attaches another menu instead of
/// relabelling an item, so the id of a click always says what the item
/// read, and no menu is destroyed while it may be open. See
/// `shell::TrayMenu`.
#[derive(Clone)]
struct TrayHandles {
    icon: TrayIcon,
    start_menu: Menu<tauri::Wry>,
    stop_menu: Menu<tauri::Wry>,
    starting_menu: Menu<tauri::Wry>,
    /// "Start recording": only ever enabled or disabled.
    start: MenuItem<tauri::Wry>,
    /// "Stop recording", "Stop recording (restart pending)" or
    /// "Stopping...": relabelled, since all three mean stop.
    stop: MenuItem<tauri::Wry>,
    /// The menu attached to the icon right now.
    attached: Arc<Mutex<TrayMenu>>,
}

/// Error shape returned to the UI: `{ "code": "...", "message": "..." }`.
#[derive(Debug, Serialize)]
pub struct CommandError {
    code: &'static str,
    message: String,
    /// With code `needs_confirmation`: what the action would leave behind.
    #[serde(skip_serializing_if = "Option::is_none")]
    backlog: Option<BacklogAtRisk>,
}

impl From<EngineFailure> for CommandError {
    fn from(e: EngineFailure) -> Self {
        let code = match e {
            EngineFailure::Invalid(_) => "invalid",
            EngineFailure::Busy(_) => "busy",
            EngineFailure::Network(_) => "network",
            EngineFailure::Internal(_) => "internal",
            EngineFailure::Storage(_) => "storage",
            EngineFailure::NeedsConfirmation { .. } => "needs_confirmation",
        };
        let message = e.to_string();
        let backlog = match e {
            EngineFailure::NeedsConfirmation { backlog, .. } => Some(backlog),
            _ => None,
        };
        Self {
            code,
            message,
            backlog,
        }
    }
}

type CmdResult<T> = Result<T, CommandError>;

fn internal(e: impl std::fmt::Display) -> CommandError {
    CommandError {
        code: "internal",
        message: e.to_string(),
        backlog: None,
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, EngineFailure> + Send + 'static,
) -> CmdResult<T> {
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(internal)?
        .map_err(Into::into)
}

/* ------------------------------------------------------------------ */
/* Commands                                                            */
/* ------------------------------------------------------------------ */

#[tauri::command]
fn get_status(state: State<'_, AppState>) -> Status {
    state.status()
}

#[tauri::command]
async fn start_recording(app: AppHandle, state: State<'_, AppState>) -> CmdResult<Status> {
    // Not while quitting or installing an update: the recording would be
    // cut off when the process ends.
    let permit = state.gate.enter_start().map_err(|why| CommandError {
        code: "busy",
        message: why.message().into(),
        backlog: None,
    })?;
    let engine = state.engine.clone();
    blocking(move || {
        let _permit = permit;
        engine.start_recording()
    })
    .await?;
    push_status(&app);
    Ok(state.status())
}

#[tauri::command]
async fn stop_recording(app: AppHandle, state: State<'_, AppState>) -> CmdResult<Status> {
    let engine = state.engine.clone();
    let stopped = blocking(move || engine.stop_recording()).await;
    // A stop that ends with an error has still stopped: the tray and the
    // window follow the state either way.
    push_status(&app);
    stopped?;
    Ok(state.status())
}

#[tauri::command]
async fn set_input_logging(
    app: AppHandle,
    state: State<'_, AppState>,
    enabled: bool,
) -> CmdResult<Status> {
    // Persists the choice (a file write), so off the main thread.
    let engine = state.engine.clone();
    blocking(move || engine.set_input_logging(enabled)).await?;
    push_status(&app);
    Ok(state.status())
}

#[tauri::command]
async fn set_uploads_paused(
    app: AppHandle,
    state: State<'_, AppState>,
    paused: bool,
) -> CmdResult<Status> {
    // Persists the choice (a file write), so off the main thread.
    let engine = state.engine.clone();
    blocking(move || engine.set_uploads_paused(paused)).await?;
    push_status(&app);
    Ok(state.status())
}

/// "Record without a server" on the first run. Stored with the settings,
/// so the window does not open on the enrollment page again: not at the
/// next launch, and not after an update or a reinstall.
#[tauri::command]
async fn choose_local_only(app: AppHandle, state: State<'_, AppState>) -> CmdResult<Status> {
    // Persists the choice (a file write), so off the main thread.
    let engine = state.engine.clone();
    blocking(move || engine.choose_local_only()).await?;
    push_status(&app);
    Ok(state.status())
}

#[tauri::command]
fn get_settings(state: State<'_, AppState>) -> Settings {
    state.engine.settings()
}

/// The built-in list of programs that are never recorded.
#[tauri::command]
fn builtin_blocklist() -> serde_json::Value {
    serde_json::json!(engine::builtin_blocklist())
}

/// Saves settings. A new pause shortcut is registered first; the old one is
/// released only after the new one works and the settings are stored, so a
/// failure at any step leaves the previous shortcut working.
#[tauri::command]
async fn save_settings(
    app: AppHandle,
    settings: Settings,
    confirm_abandon_backlog: Option<bool>,
) -> CmdResult<Settings> {
    // Only an explicit `true` from the confirmation step confirms.
    let confirm = confirm_abandon_backlog == Some(true);
    // Registers a shortcut with the OS and writes a file: off the main thread.
    tauri::async_runtime::spawn_blocking(move || save_settings_blocking(&app, settings, confirm))
        .await
        .map_err(internal)?
}

fn save_settings_blocking(
    app: &AppHandle,
    mut settings: Settings,
    confirm: bool,
) -> CmdResult<Settings> {
    let state = app.state::<AppState>();
    let current = state.engine.settings();
    // Only `enroll` changes the server.
    settings.server_url = current.server_url;
    engine::validate_settings(&settings)?;
    let swap = match register_hotkey(app, &settings.pause_hotkey) {
        Ok(swap) => swap,
        // The shortcut was not changed and was already not registered (for
        // example another app held it at launch): the user is saving other
        // settings, so do not block them. `hotkey_registered` stays false
        // and the window keeps showing the warning.
        Err(_) if same_shortcut(&current.pause_hotkey, &settings.pause_hotkey) => {
            HotkeySwap::Unchanged
        }
        Err(e) => return Err(e),
    };
    match state.engine.save_settings(settings, confirm) {
        Ok(saved) => {
            commit_hotkey(app, swap);
            push_status(app);
            Ok(saved)
        }
        Err(e) => {
            rollback_hotkey(app, swap);
            Err(e.into())
        }
    }
}

#[tauri::command]
async fn enroll(
    state: State<'_, AppState>,
    server_url: String,
    enroll_key: String,
    confirm_abandon_backlog: Option<bool>,
) -> CmdResult<Enrollment> {
    let engine = state.engine.clone();
    // Only an explicit `true` from the confirmation step confirms.
    let confirm = confirm_abandon_backlog == Some(true);
    blocking(move || engine.enroll(&server_url, &enroll_key, confirm)).await
}

#[tauri::command]
async fn list_recent_sessions(state: State<'_, AppState>) -> CmdResult<Vec<RecentSession>> {
    // Reads the journal: off the main thread.
    let engine = state.engine.clone();
    blocking(move || Ok(engine.recent_sessions())).await
}

#[tauri::command]
fn dismiss_recovery(state: State<'_, AppState>) {
    state.engine.dismiss_recovery();
}

/// Opens the server's dashboard in the default browser, at the session if given.
#[tauri::command]
fn open_dashboard(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: Option<String>,
) -> CmdResult<()> {
    let base = state.engine.settings().server_url;
    if base.is_empty() {
        return Err(CommandError {
            code: "invalid",
            message: "Enroll this device with a server first.".into(),
            backlog: None,
        });
    }
    let url = match session_id {
        Some(id) if id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') => {
            format!("{base}/#/s/{id}")
        }
        _ => format!("{base}/"),
    };
    app.opener().open_url(url, None::<&str>).map_err(internal)
}

/* ------------------------------------------------------------------ */
/* Window, tray, hotkey                                                */
/* ------------------------------------------------------------------ */

/// Leaves `window` out of every screen capture, where this Windows can
/// (see `segcap_capture::host::window`), and remembers the answer for the
/// status. Called for each window right after it is created, before the
/// user can start a recording from it.
fn keep_out_of_recordings(app: &AppHandle, window: &tauri::WebviewWindow) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let outcome = match window.window_handle().map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(h)) => engine::exclude_from_capture(h.hwnd.get()),
        // No Win32 window: not Windows, where nothing is captured.
        _ => SelfCapture::Unsupported,
    };
    *app.state::<AppState>().self_capture.lock().unwrap() = outcome;
}

/// Shows an error in the window, now or when one next opens. The engine
/// reports errors whether or not anybody is looking.
fn report_error(app: &AppHandle, error: engine::EngineError) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    if let Some(error) = state.missed.report(error) {
        let _ = app.emit("error", error);
    }
}

/// The window's page has loaded and listens: hands over the errors raised
/// while no window was open, and sends it the current status.
///
/// The page read the status once before it listened. A status sent in
/// between reached nobody, and would not be sent again while nothing
/// changes (`StatusPusher` sends no status twice). So the status is
/// pushed afresh here, through the same ordered path as every other
/// push: the new window shows what is true now, including what is being
/// left out of the recording at this moment.
#[tauri::command]
async fn take_missed_errors(
    app: AppHandle,
    state: State<'_, AppState>,
) -> CmdResult<Vec<engine::EngineError>> {
    let missed = state.missed.window_loaded();
    state.pushed.new_listener();
    push_status(&app);
    Ok(missed)
}

fn raise(window: &tauri::WebviewWindow) {
    let _ = window.unminimize();
    let _ = window.show();
    let _ = window.set_focus();
}

/// Shows the window, creating it first if there is none.
///
/// The window and its webview only exist while the user has the window
/// open. Closing it destroys both; the tray, the recorder and the uploads
/// do not need them. What that frees has not been measured here, see
/// "To verify on Windows" in app/README.md.
fn show_main(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(MAIN) {
        raise(&window);
        return;
    }
    // Not on this thread: creating a window from a handler that runs on
    // the main thread (a tray click) deadlocks on Windows.
    let app = app.clone();
    let spawned = std::thread::Builder::new()
        .name("segcap-window".into())
        .spawn(move || {
            let state = app.state::<AppState>();
            let _one = state
                .window_making
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            // Two clicks in a row: the second finds the first's window.
            if let Some(window) = app.get_webview_window(MAIN) {
                raise(&window);
                return;
            }
            let Some(config) = app.config().app.windows.iter().find(|w| w.label == MAIN) else {
                return;
            };
            let built = tauri::WebviewWindowBuilder::from_config(&app, config)
                .and_then(|builder| builder.build());
            match built {
                Ok(window) => {
                    // Before it is shown, so it is never in a frame.
                    keep_out_of_recordings(&app, &window);
                    raise(&window);
                }
                Err(e) => eprintln!("the window could not be created: {e}"),
            }
        });
    if let Err(e) = spawned {
        eprintln!("the window could not be created: {e}");
    }
}

fn refresh_tray(app: &AppHandle, status: &Status) {
    // Clone the handles and release the lock before touching the tray: tray
    // calls from this thread wait for the main thread, which may itself be
    // waiting for this lock.
    let Some(t) = app.state::<AppState>().tray.lock().unwrap().clone() else {
        return;
    };
    let _ = t.icon.set_tooltip(Some(tray_tooltip(status)));
    // The item of the menu for this state is brought up to date first,
    // then that menu is attached if another one is. An item keeps its
    // meaning: the start item is only enabled or disabled, the stop item
    // only changes between labels that all mean stop.
    let wanted = tray_menu(status.state);
    let menu = match wanted {
        TrayMenu::Start => {
            let _ = t.start.set_enabled(tray_toggle_enabled(status));
            &t.start_menu
        }
        TrayMenu::Stop => {
            let _ = t.stop.set_text(tray_toggle_label(status.state));
            &t.stop_menu
        }
        TrayMenu::Starting => &t.starting_menu,
    };
    // Statuses are pushed one at a time (`StatusPusher`), so two threads
    // never race to attach. A menu that is open stays open with the items
    // it has; its clicks no longer belong to the attached menu.
    // The lock is not held across the tray call, which waits for the main
    // thread.
    let attached = *t.attached.lock().unwrap_or_else(|e| e.into_inner());
    if attached != wanted && t.icon.set_menu(Some(menu.clone())).is_ok() {
        *t.attached.lock().unwrap_or_else(|e| e.into_inner()) = wanted;
    }
}

/// Pushes the current status to the tray and the window, unless it is
/// exactly what they were sent last. Every push goes through here, and
/// `StatusPusher` sends them one at a time, each read at the moment it is
/// sent: pushes from two threads cannot arrive in the wrong order and
/// leave the window on a status that is no longer true.
fn push_status(app: &AppHandle) {
    let state = app.state::<AppState>();
    state.pushed.push(
        || state.status(),
        |status| {
            refresh_tray(app, status);
            let _ = app.emit("status", status);
        },
    );
}

/// A click on the first item of tray menu `clicked`. What it may do is
/// decided by the item (`shell::tray_action`): the stop item can only
/// stop, the start item can only start, whatever the recorder is doing by
/// the time the click is handled.
fn tray_item_clicked(app: &AppHandle, clicked: TrayMenu) {
    let engine = app.state::<AppState>().engine.clone();
    let gate = app.state::<AppState>().gate.clone();
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        // A stop goes out in every state that has a recording to end, also
        // one the monitor is saving after an interruption: the engine
        // remembers the stop and does not restart.
        if let Err(e) = tray_click(&*engine, &gate, clicked) {
            report_error(
                &app,
                engine::EngineError {
                    code: "tray".into(),
                    message: e.to_string(),
                },
            );
            show_main(&app);
        }
        push_status(&app);
    });
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let item = |menu: TrayMenu, state: RecorderState, enabled: bool| {
        let text = tray_toggle_label(state);
        MenuItem::with_id(app, menu.item_id(), text, enabled, None::<&str>)
    };
    let start = item(TrayMenu::Start, RecorderState::Idle, true)?;
    let stop = item(TrayMenu::Stop, RecorderState::Recording, true)?;
    let starting = item(TrayMenu::Starting, RecorderState::Starting, false)?;
    // Shared by the three menus: they mean the same in each.
    let show = MenuItem::with_id(app, "show", "Show segcap", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit segcap", true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let start_menu = Menu::with_items(app, &[&start, &show, &sep, &quit_item])?;
    let stop_menu = Menu::with_items(app, &[&stop, &show, &sep, &quit_item])?;
    let starting_menu = Menu::with_items(app, &[&starting, &show, &sep, &quit_item])?;
    let mut builder = TrayIconBuilder::with_id("segcap")
        .tooltip("segcap: not recording")
        .menu(&start_menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => show_main(app),
            "quit" => quit_app(app),
            id => {
                if let Some(clicked) = TrayMenu::of_item(id) {
                    tray_item_clicked(app, clicked);
                }
            }
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    let icon = builder.build(app)?;
    *app.state::<AppState>().tray.lock().unwrap() = Some(TrayHandles {
        icon,
        start_menu,
        stop_menu,
        starting_menu,
        start,
        stop,
        attached: Arc::new(Mutex::new(TrayMenu::Start)),
    });
    Ok(())
}

/// How long quitting waits for a recording to be sealed.
const QUIT_SEAL_TIMEOUT: Duration = Duration::from_secs(15);

/// Quits once: seals the open segment off the main thread (a real stop can
/// take a moment), then exits even if the stop failed, since crash recovery
/// handles an unsealed segment on the next launch.
fn quit_app(app: &AppHandle) {
    let state = app.state::<AppState>();
    // From here on no recording starts.
    if !state.gate.begin_quit() {
        return;
    }
    if let Some(w) = app.get_webview_window(MAIN) {
        let _ = w.destroy();
    }
    let engine = state.engine.clone();
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        // An install the user started a moment ago either ends the process
        // or gives up; then this quit runs. It is never dropped.
        let _exit = state.exit.lock().unwrap_or_else(|e| e.into_inner());
        // A start that got in before the gate closed returns first, so the
        // seal below sees its recording.
        state.gate.wait_for_starts(QUIT_SEAL_TIMEOUT);
        if seal_before_quit(&engine, QUIT_SEAL_TIMEOUT) {
            // A downloaded update is installed now, without starting the
            // app again, if the channel still offers it. On Windows this
            // exits the process when it works.
            updater::install_on_quit(&app);
        }
        // Uploads stop here and resume from the journal on the next launch.
        engine.shutdown();
        app.exit(0);
    });
}

fn on_pause_hotkey(app: &AppHandle, _shortcut: &Shortcut, event: ShortcutEvent) {
    if event.state() != ShortcutState::Pressed {
        return;
    }
    // The toggle persists the choice (a file write): keep it off this thread.
    let engine = app.state::<AppState>().engine.clone();
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        // One step in the engine: two presses in a row always cancel out.
        if let Err(e) = engine.toggle_input_logging() {
            report_error(
                &app,
                engine::EngineError {
                    code: "hotkey".into(),
                    message: e.to_string(),
                },
            );
        }
        push_status(&app);
    });
}

/// Result of registering a pause shortcut, to be committed or rolled back.
enum HotkeySwap {
    Unchanged,
    Registered { old: Option<String>, new: String },
}

fn same_shortcut(a: &str, b: &str) -> bool {
    match (a.parse::<Shortcut>(), b.parse::<Shortcut>()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Registers `accelerator` without releasing the current shortcut. No lock is
/// held while the plugin talks to the OS.
fn register_hotkey(app: &AppHandle, accelerator: &str) -> CmdResult<HotkeySwap> {
    let current = app.state::<AppState>().hotkey.lock().unwrap().clone();
    if current
        .as_deref()
        .is_some_and(|c| same_shortcut(c, accelerator))
    {
        return Ok(HotkeySwap::Unchanged);
    }
    app.global_shortcut().on_shortcut(accelerator, on_pause_hotkey).map_err(|e| CommandError {
        code: "invalid",
        message: format!(
            "The shortcut {accelerator} could not be registered ({e}). Another app may already use it; choose a different one."
        ),
        backlog: None,
    })?;
    Ok(HotkeySwap::Registered {
        old: current,
        new: accelerator.to_string(),
    })
}

fn commit_hotkey(app: &AppHandle, swap: HotkeySwap) {
    if let HotkeySwap::Registered { old, new } = swap {
        if let Some(old) = old {
            let _ = app.global_shortcut().unregister(old.as_str());
        }
        *app.state::<AppState>().hotkey.lock().unwrap() = Some(new);
    }
}

fn rollback_hotkey(app: &AppHandle, swap: HotkeySwap) {
    if let HotkeySwap::Registered { new, .. } = swap {
        let _ = app.global_shortcut().unregister(new.as_str());
    }
}

/// Pushes `status` every 500 ms while recording (and while uploads drain or
/// segments wait on this PC), and keeps the tray tooltip current.
fn spawn_status_loop(app: AppHandle) {
    std::thread::Builder::new()
        .name("status-push".into())
        .spawn(move || {
            let mut was_busy = false;
            loop {
                std::thread::sleep(Duration::from_millis(500));
                let status = app.state::<AppState>().status();
                let busy = status.state != RecorderState::Idle || status.backlog_segments > 0;
                if busy || was_busy {
                    push_status(&app);
                }
                was_busy = busy;
            }
        })
        .expect("spawn status loop");
}

/// When Windows signs out, restarts or shuts down, the recording is
/// sealed first, within the time Windows allows; if the shutdown is
/// called off, it goes on. All of that is decided in
/// `engine::session_end`; here it is only connected to the window.
fn watch_session_end(
    app: &AppHandle,
    engine: Arc<dyn Engine>,
    gate: Arc<ExitGate>,
) -> Option<session_end::SessionEndWatch> {
    let app = app.clone();
    let report = move |event: SessionEndEvent| {
        match event {
            SessionEndEvent::ResumeFailed(message) => report_error(
                &app,
                engine::EngineError {
                    code: "resume".into(),
                    message,
                },
            ),
            // An installer asked the app to close and the recording is
            // sealed: nobody ends this process, so it ends itself. Not a
            // quit by the user: the intent to record stands, and the
            // installer starts the new version.
            SessionEndEvent::CloseApp => {
                let app = app.clone();
                let _ = std::thread::Builder::new()
                    .name("segcap-close-app".into())
                    .spawn(move || {
                        if let Some(state) = app.try_state::<AppState>() {
                            state.engine.shutdown();
                        }
                        app.exit(0);
                    });
                return;
            }
            _ => {}
        }
        // The state is managed a moment after this is set up; a session
        // does not end before that.
        if app.try_state::<AppState>().is_some() {
            push_status(&app);
        }
    };
    let watching = session_end::watch(move |waker| {
        Box::new(SessionEnd::new(
            engine,
            gate,
            SessionEndLimits::default(),
            waker,
            report,
        ))
    });
    match watching {
        Ok(watch) => Some(watch),
        Err(e) => {
            // Without it a shutdown ends the app like a crash would, and
            // the next launch repairs the last segment.
            eprintln!("the end of the Windows session is not watched: {e}");
            None
        }
    }
}

/// Once per launch: a recording that was cut off when the app last ended
/// starts again, if the user agreed to that in Settings. Off the main
/// thread, since starting a recorder takes a moment. A resume that was
/// due and did not happen is said in the window.
fn spawn_resume_on_launch(app: AppHandle) {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        if let Err(e) = resume_on_launch(&*state.engine, &state.gate) {
            report_error(
                &app,
                engine::EngineError {
                    code: "resume".into(),
                    message: e.to_string(),
                },
            );
            show_main(&app);
        }
        push_status(&app);
    });
}

fn event_sink(app: AppHandle) -> EventSink {
    // Events can fire before the webview listens; the UI also reads
    // `status.recovery` on load, so the recovery banner is never missed.
    Arc::new(move |e| {
        let _ = match e {
            EngineEvent::SegmentSealed(p) => app.emit("segment_sealed", p),
            EngineEvent::UploadProgress(p) => app.emit("upload_progress", p),
            EngineEvent::RecoveryReport(p) => app.emit("recovery_report", p),
            EngineEvent::Error(p) => {
                report_error(&app, p);
                Ok(())
            }
            EngineEvent::StateChanged => {
                push_status(&app);
                Ok(())
            }
        };
    })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let context = tauri::generate_context!();
    // `segcap-app --version` prints the version and channel and exits
    // without opening a window; the release smoke test relies on it.
    if std::env::args().skip(1).any(|a| a == "--version") {
        println!(
            "{}",
            updater::version_line(&context.package_info().version.to_string())
        );
        return;
    }
    // The log file (`logs\segcap.log` in the data folder, see
    // engine/src/applog.rs) before anything else that may report.
    segcap_app_engine::applog::start_for_app(&context.package_info().version.to_string());
    let autostart = engine::is_autostart_launch(std::env::args().skip(1));
    let builder = tauri::Builder::default()
        // Must be the first plugin: a second launch focuses this window and exits.
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            // Windows starting the app a second time at sign-in is not
            // the user asking for the window.
            if !engine::is_autostart_launch(argv.iter().skip(1)) {
                show_main(app)
            }
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build());
    // The updater plugin, only in a build that updates itself.
    updater::plugin(builder)
        .setup(move |app| {
            let handle = app.handle().clone();
            // The simulated recorder only when asked for, at build time
            // (`--features mock-engine`) or run time (SEGCAP_MOCK=1). The
            // window shows a permanent notice whenever it is in use.
            let use_mock = cfg!(feature = "mock-engine")
                || std::env::var("SEGCAP_MOCK").is_ok_and(|v| v == "1");
            let sink = event_sink(handle.clone());
            // Shared with the engine: a recording it restarts on its own
            // goes through the same gate as one the user starts.
            let gate = Arc::new(ExitGate::default());
            let engine: Arc<dyn Engine> = if use_mock {
                Arc::new(MockEngine::new(sink, MockOptions::from_env()))
            } else {
                Arc::new(RealEngine::with_gate(sink, gate.clone()))
            };
            let hotkey = engine.settings().pause_hotkey;
            let session_end = watch_session_end(&handle, engine.clone(), gate.clone());
            app.manage(AppState {
                engine,
                tray: Mutex::new(None),
                hotkey: Mutex::new(None),
                gate,
                exit: Mutex::new(()),
                pushed: StatusPusher::default(),
                self_capture: Mutex::new(SelfCapture::Unsupported),
                _session_end: Mutex::new(session_end),
                window_making: Mutex::new(()),
                missed: MissedErrors::default(),
            });
            app.manage(updater::Updates::new(
                &app.package_info().version.to_string(),
            ));
            build_tray(&handle)?;
            // On failure the shortcut stays unregistered, `hotkey_registered`
            // is false and the window says so.
            match register_hotkey(&handle, &hotkey) {
                Ok(swap) => commit_hotkey(&handle, swap),
                Err(e) => eprintln!("{}", e.message),
            }
            refresh_tray(&handle, &handle.state::<AppState>().status());
            spawn_status_loop(handle.clone());
            // Started by Windows at sign-in (`--autostart`): stay in the
            // tray. The window is shown when the user asks for it.
            if !autostart {
                show_main(&handle);
            }
            spawn_resume_on_launch(handle.clone());
            updater::spawn_loop(handle);
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window destroys it and its webview; segcap
            // keeps running in the tray (see `RunEvent::ExitRequested`
            // below).
            if let WindowEvent::Destroyed = event {
                if window.label() == MAIN {
                    if let Some(state) = window.app_handle().try_state::<AppState>() {
                        state.missed.window_closed();
                    }
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_status,
            start_recording,
            stop_recording,
            set_input_logging,
            set_uploads_paused,
            choose_local_only,
            take_missed_errors,
            get_settings,
            builtin_blocklist,
            save_settings,
            enroll,
            list_recent_sessions,
            dismiss_recovery,
            open_dashboard,
            updater::get_update_status,
            updater::check_for_updates,
            updater::install_update,
        ])
        .build(context)
        .expect("error while building segcap")
        .run(|_app, event| {
            // With the last window closed the app would exit. It lives in
            // the tray instead: only an exit that was asked for (Quit, an
            // update, both with an exit code) goes through.
            match event {
                tauri::RunEvent::ExitRequested { api, code, .. } => {
                    if code.is_none() {
                        api.prevent_exit();
                    }
                }
                tauri::RunEvent::Exit => segcap_app_engine::applog::exiting(),
                _ => {}
            }
        });
}
