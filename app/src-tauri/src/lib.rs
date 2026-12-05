//! segcap recorder window and tray. Commands and events are documented in
//! app/README.md; the recorder boundary is the `Engine` trait in engine.rs.

pub mod engine;
pub mod real;
pub mod store;

use engine::{
    BacklogAtRisk, Engine, EngineEvent, EngineFailure, Enrollment, EventSink, MockEngine,
    MockOptions, RecentSession, RecorderState, Settings, Status,
};
use real::RealEngine;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutEvent, ShortcutState};
use tauri_plugin_opener::OpenerExt;

const MAIN: &str = "main";

struct AppState {
    engine: Arc<dyn Engine>,
    tray: Mutex<Option<TrayHandles>>,
    /// The pause shortcut currently registered with the OS, if any.
    hotkey: Mutex<Option<String>>,
    quitting: AtomicBool,
}

impl AppState {
    /// Engine status plus the facts only the app layer knows.
    fn status(&self) -> Status {
        let mut status = self.engine.status();
        status.hotkey_registered = self.hotkey.lock().unwrap().is_some();
        status
    }
}

#[derive(Clone)]
struct TrayHandles {
    icon: TrayIcon,
    toggle: MenuItem<tauri::Wry>,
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
    let engine = state.engine.clone();
    blocking(move || engine.start_recording()).await?;
    after_state_change(&app);
    Ok(state.status())
}

#[tauri::command]
async fn stop_recording(app: AppHandle, state: State<'_, AppState>) -> CmdResult<Status> {
    let engine = state.engine.clone();
    blocking(move || engine.stop_recording()).await?;
    after_state_change(&app);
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
    let status = state.status();
    let _ = app.emit("status", &status);
    Ok(status)
}

#[tauri::command]
fn get_settings(state: State<'_, AppState>) -> Settings {
    state.engine.settings()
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
            let _ = app.emit("status", &state.status());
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
fn list_recent_sessions(state: State<'_, AppState>) -> Vec<RecentSession> {
    state.engine.recent_sessions()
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

fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window(MAIN) {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

fn format_elapsed(hns: i64) -> String {
    let s = hns / 10_000_000;
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

fn tray_tooltip(status: &Status) -> String {
    let tip = match status.state {
        RecorderState::Recording if status.input_logging => {
            format!("segcap: recording {}", format_elapsed(status.elapsed_hns))
        }
        RecorderState::Recording => format!(
            "segcap: recording {}, input logging paused",
            format_elapsed(status.elapsed_hns)
        ),
        RecorderState::Starting => "segcap: starting".into(),
        RecorderState::Stopping => "segcap: stopping".into(),
        // Enrolled but not getting through: do not claim progress.
        RecorderState::Idle
            if status.backlog_segments > 0 && status.enrolled && status.upload_error.is_some() =>
        {
            format!(
                "segcap: stopped, {} segments waiting, uploads are failing",
                status.backlog_segments
            )
        }
        RecorderState::Idle if status.backlog_segments > 0 && status.enrolled => format!(
            "segcap: stopped, uploading {} segments",
            status.backlog_segments
        ),
        // No server: say where the recordings are, never that they upload.
        RecorderState::Idle if status.backlog_segments > 0 => format!(
            "segcap: not recording, {} segments on this PC",
            status.backlog_segments
        ),
        RecorderState::Idle => "segcap: not recording".into(),
    };
    if status.simulated {
        format!("{tip} (simulated)")
    } else {
        tip
    }
}

fn refresh_tray(app: &AppHandle, status: &Status) {
    // Clone the handles and release the lock before touching the tray: tray
    // calls from this thread wait for the main thread, which may itself be
    // waiting for this lock.
    let Some(t) = app.state::<AppState>().tray.lock().unwrap().clone() else {
        return;
    };
    let recording = status.state == RecorderState::Recording;
    let busy = matches!(
        status.state,
        RecorderState::Starting | RecorderState::Stopping
    );
    let _ = t.icon.set_tooltip(Some(tray_tooltip(status)));
    let _ = t.toggle.set_text(match status.state {
        RecorderState::Recording => "Stop recording",
        RecorderState::Starting => "Starting...",
        RecorderState::Stopping => "Stopping...",
        RecorderState::Idle => "Start recording",
    });
    // The real recorder also works without a server (recordings stay on
    // this PC); only the simulated one insists on enrollment.
    let _ = t
        .toggle
        .set_enabled(!busy && (recording || status.enrolled || !status.simulated));
}

fn after_state_change(app: &AppHandle) {
    let status = app.state::<AppState>().status();
    refresh_tray(app, &status);
    let _ = app.emit("status", &status);
}

fn toggle_recording(app: &AppHandle) {
    let engine = app.state::<AppState>().engine.clone();
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let result = match engine.status().state {
            RecorderState::Recording => engine.stop_recording(),
            RecorderState::Idle => engine.start_recording(),
            // A start or stop is already under way; the menu item is disabled
            // for this, but a click can race the refresh.
            RecorderState::Starting | RecorderState::Stopping => return,
        };
        if let Err(e) = result {
            let _ = app.emit(
                "error",
                engine::EngineError {
                    code: "tray".into(),
                    message: e.to_string(),
                },
            );
            show_main(&app);
        }
        after_state_change(&app);
    });
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let toggle = MenuItem::with_id(app, "toggle", "Start recording", true, None::<&str>)?;
    let show = MenuItem::with_id(app, "show", "Show segcap", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit segcap", true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(app, &[&toggle, &show, &sep, &quit_item])?;
    let mut builder = TrayIconBuilder::with_id("segcap")
        .tooltip("segcap: not recording")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "toggle" => toggle_recording(app),
            "show" => show_main(app),
            "quit" => quit_app(app),
            _ => {}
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
    *app.state::<AppState>().tray.lock().unwrap() = Some(TrayHandles { icon, toggle });
    Ok(())
}

/// How long quitting waits for a recording to be sealed.
const QUIT_SEAL_TIMEOUT: Duration = Duration::from_secs(15);

/// Brings the recorder to idle before the app exits: waits out a start that
/// is under way and stops what it started, stops a running recording, and
/// waits for a stop that is under way to finish sealing. Gives up after
/// `timeout`; crash recovery then repairs the open segment on the next
/// launch. Returns whether the recorder is idle.
pub(crate) fn seal_before_quit(engine: &dyn Engine, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match engine.status().state {
            RecorderState::Idle => return true,
            RecorderState::Recording => {
                // Blocks until the last segment is sealed. A refusal means
                // the state moved under us; the next pass sees where to.
                if let Err(e @ EngineFailure::Internal(_)) = engine.stop_recording() {
                    eprintln!("stop on quit failed: {e}");
                }
            }
            RecorderState::Starting | RecorderState::Stopping => {}
        }
        if Instant::now() >= deadline {
            eprintln!("quitting before the recording was sealed; it is repaired on the next start");
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Quits once: seals the open segment off the main thread (a real stop can
/// take a moment), then exits even if the stop failed, since crash recovery
/// handles an unsealed segment on the next launch.
fn quit_app(app: &AppHandle) {
    let state = app.state::<AppState>();
    if state.quitting.swap(true, Ordering::SeqCst) {
        return;
    }
    if let Some(w) = app.get_webview_window(MAIN) {
        let _ = w.hide();
    }
    let engine = state.engine.clone();
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        seal_before_quit(engine.as_ref(), QUIT_SEAL_TIMEOUT);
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
        let enabled = !engine.status().input_logging;
        if let Err(e) = engine.set_input_logging(enabled) {
            let _ = app.emit(
                "error",
                engine::EngineError {
                    code: "hotkey".into(),
                    message: e.to_string(),
                },
            );
        }
        after_state_change(&app);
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
                    let _ = app.emit("status", &status);
                    refresh_tray(&app, &status);
                }
                was_busy = busy;
            }
        })
        .expect("spawn status loop");
}

fn event_sink(app: AppHandle) -> EventSink {
    // Events can fire before the webview listens; the UI also reads
    // `status.recovery` on load, so the recovery banner is never missed.
    Arc::new(move |e| {
        let _ = match e {
            EngineEvent::SegmentSealed(p) => app.emit("segment_sealed", p),
            EngineEvent::UploadProgress(p) => app.emit("upload_progress", p),
            EngineEvent::RecoveryReport(p) => app.emit("recovery_report", p),
            EngineEvent::Error(p) => app.emit("error", p),
            EngineEvent::StateChanged => {
                after_state_change(&app);
                Ok(())
            }
        };
    })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // Must be the first plugin: a second launch focuses this window and exits.
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            show_main(app)
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .setup(|app| {
            let handle = app.handle().clone();
            // The simulated recorder only when asked for, at build time
            // (`--features mock-engine`) or run time (SEGCAP_MOCK=1). The
            // window shows a permanent notice whenever it is in use.
            let use_mock = cfg!(feature = "mock-engine")
                || std::env::var("SEGCAP_MOCK").is_ok_and(|v| v == "1");
            let sink = event_sink(handle.clone());
            let engine: Arc<dyn Engine> = if use_mock {
                Arc::new(MockEngine::new(sink, MockOptions::from_env()))
            } else {
                Arc::new(RealEngine::new(sink))
            };
            let hotkey = engine.settings().pause_hotkey;
            app.manage(AppState {
                engine,
                tray: Mutex::new(None),
                hotkey: Mutex::new(None),
                quitting: AtomicBool::new(false),
            });
            build_tray(&handle)?;
            // On failure the shortcut stays unregistered, `hotkey_registered`
            // is false and the window says so.
            match register_hotkey(&handle, &hotkey) {
                Ok(swap) => commit_hotkey(&handle, swap),
                Err(e) => eprintln!("{}", e.message),
            }
            refresh_tray(&handle, &handle.state::<AppState>().status());
            spawn_status_loop(handle);
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window keeps segcap running in the tray.
            if let WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == MAIN {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_status,
            start_recording,
            stop_recording,
            set_input_logging,
            get_settings,
            save_settings,
            enroll,
            list_recent_sessions,
            dismiss_recovery,
            open_dashboard,
        ])
        .run(tauri::generate_context!())
        .expect("error while running segcap");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_never_claims_to_upload_while_uploads_fail() {
        let mut st = Status::idle(&Settings::default());
        assert_eq!(tray_tooltip(&st), "segcap: not recording");
        st.backlog_segments = 3;
        assert_eq!(
            tray_tooltip(&st),
            "segcap: not recording, 3 segments on this PC"
        );
        st.enrolled = true;
        assert_eq!(tray_tooltip(&st), "segcap: stopped, uploading 3 segments");
        st.upload_error = Some("the server is unreachable".into());
        let tip = tray_tooltip(&st);
        assert!(!tip.contains("uploading"), "{tip}");
        assert!(tip.contains("3 segments waiting"), "{tip}");
    }
}
