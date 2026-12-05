//! segcap recorder window and tray. Commands and events are documented in
//! app/README.md; the recorder boundary is the `Engine` trait in engine.rs.

pub mod engine;

use engine::{Engine, EngineEvent, EngineFailure, Enrollment, EventSink, MockEngine, RecentSession, RecorderState, Settings, Status};
use serde::Serialize;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};
use tauri_plugin_opener::OpenerExt;

const MAIN: &str = "main";

struct AppState {
    engine: Arc<dyn Engine>,
    tray: Mutex<Option<TrayHandles>>,
    hotkey: Mutex<Option<String>>,
}

struct TrayHandles {
    icon: TrayIcon,
    toggle: MenuItem<tauri::Wry>,
}

/// Error shape returned to the UI: `{ "code": "...", "message": "..." }`.
#[derive(Debug, Serialize)]
pub struct CommandError {
    code: &'static str,
    message: String,
}

impl From<EngineFailure> for CommandError {
    fn from(e: EngineFailure) -> Self {
        let code = match e {
            EngineFailure::Invalid(_) => "invalid",
            EngineFailure::Busy(_) => "busy",
            EngineFailure::Network(_) => "network",
            EngineFailure::Internal(_) => "internal",
        };
        Self { code, message: e.to_string() }
    }
}

type CmdResult<T> = Result<T, CommandError>;

fn internal(e: impl std::fmt::Display) -> CommandError {
    CommandError { code: "internal", message: e.to_string() }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, EngineFailure> + Send + 'static) -> CmdResult<T> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(internal)?.map_err(Into::into)
}

/* ------------------------------------------------------------------ */
/* Commands                                                            */
/* ------------------------------------------------------------------ */

#[tauri::command]
fn get_status(state: State<'_, AppState>) -> Status {
    state.engine.status()
}

#[tauri::command]
async fn start_recording(app: AppHandle, state: State<'_, AppState>) -> CmdResult<Status> {
    let engine = state.engine.clone();
    blocking(move || engine.start_recording()).await?;
    after_state_change(&app);
    Ok(state.engine.status())
}

#[tauri::command]
async fn stop_recording(app: AppHandle, state: State<'_, AppState>) -> CmdResult<Status> {
    let engine = state.engine.clone();
    blocking(move || engine.stop_recording()).await?;
    after_state_change(&app);
    Ok(state.engine.status())
}

#[tauri::command]
fn set_input_logging(app: AppHandle, state: State<'_, AppState>, enabled: bool) -> CmdResult<Status> {
    state.engine.set_input_logging(enabled)?;
    let status = state.engine.status();
    let _ = app.emit("status", &status);
    Ok(status)
}

#[tauri::command]
fn get_settings(state: State<'_, AppState>) -> Settings {
    state.engine.settings()
}

#[tauri::command]
fn save_settings(app: AppHandle, state: State<'_, AppState>, settings: Settings) -> CmdResult<Settings> {
    let saved = state.engine.save_settings(settings)?;
    register_hotkey(&app, &saved.pause_hotkey)?;
    Ok(saved)
}

#[tauri::command]
async fn enroll(state: State<'_, AppState>, server_url: String, enroll_key: String) -> CmdResult<Enrollment> {
    let engine = state.engine.clone();
    blocking(move || engine.enroll(&server_url, &enroll_key)).await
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
fn open_dashboard(app: AppHandle, state: State<'_, AppState>, session_id: Option<String>) -> CmdResult<()> {
    let base = state.engine.settings().server_url;
    if base.is_empty() {
        return Err(CommandError { code: "invalid", message: "Enroll this device with a server first.".into() });
    }
    let url = match session_id {
        Some(id) if id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') => format!("{base}/#/s/{id}"),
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

fn refresh_tray(app: &AppHandle, status: &Status) {
    let state = app.state::<AppState>();
    let guard = state.tray.lock().unwrap();
    let Some(t) = guard.as_ref() else { return };
    let recording = status.state == RecorderState::Recording;
    let tip = match status.state {
        RecorderState::Recording if status.input_logging => format!("segcap: recording {}", format_elapsed(status.elapsed_hns)),
        RecorderState::Recording => format!("segcap: recording {}, input logging paused", format_elapsed(status.elapsed_hns)),
        RecorderState::Starting => "segcap: starting".into(),
        RecorderState::Stopping => "segcap: stopping".into(),
        RecorderState::Idle if status.backlog_segments > 0 => format!("segcap: stopped, uploading {} segments", status.backlog_segments),
        RecorderState::Idle => "segcap: not recording".into(),
    };
    let _ = t.icon.set_tooltip(Some(tip));
    let _ = t.toggle.set_text(if recording { "Stop recording" } else { "Start recording" });
}

fn after_state_change(app: &AppHandle) {
    let status = app.state::<AppState>().engine.status();
    refresh_tray(app, &status);
    let _ = app.emit("status", &status);
}

fn toggle_recording(app: &AppHandle) {
    let engine = app.state::<AppState>().engine.clone();
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let result = if engine.status().state == RecorderState::Recording { engine.stop_recording() } else { engine.start_recording() };
        if let Err(e) = result {
            let _ = app.emit("error", engine::EngineError { code: "tray".into(), message: e.to_string() });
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
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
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

fn quit_app(app: &AppHandle) {
    let engine = app.state::<AppState>().engine.clone();
    if engine.status().state == RecorderState::Recording {
        // Seal the open segment so nothing needs crash recovery next time.
        let _ = engine.stop_recording();
    }
    app.exit(0);
}

fn register_hotkey(app: &AppHandle, accelerator: &str) -> CmdResult<()> {
    let state = app.state::<AppState>();
    let mut current = state.hotkey.lock().unwrap();
    if current.as_deref() == Some(accelerator) {
        return Ok(());
    }
    let gs = app.global_shortcut();
    if let Some(old) = current.take() {
        let _ = gs.unregister(old.as_str());
    }
    gs.on_shortcut(accelerator, |app, _shortcut, event| {
        if event.state() != ShortcutState::Pressed {
            return;
        }
        let state = app.state::<AppState>();
        let enabled = !state.engine.status().input_logging;
        if let Err(e) = state.engine.set_input_logging(enabled) {
            let _ = app.emit("error", engine::EngineError { code: "hotkey".into(), message: e.to_string() });
        }
        after_state_change(app);
    })
    .map_err(|e| CommandError {
        code: "invalid",
        message: format!("The shortcut {accelerator} could not be registered ({e}). Another app may already use it; choose a different one."),
    })?;
    *current = Some(accelerator.to_string());
    Ok(())
}

/// Pushes `status` every 500 ms while recording (and while uploads drain),
/// and keeps the tray tooltip current.
fn spawn_status_loop(app: AppHandle) {
    std::thread::Builder::new()
        .name("status-push".into())
        .spawn(move || {
            let mut was_busy = false;
            loop {
                std::thread::sleep(Duration::from_millis(500));
                let status = app.state::<AppState>().engine.status();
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
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| show_main(app)))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .setup(|app| {
            let handle = app.handle().clone();
            // Swap MockEngine for RealEngine here once the recorder is wired.
            let simulate_recovery = std::env::var_os("SEGCAP_MOCK_RECOVERY").is_some();
            let engine: Arc<dyn Engine> = Arc::new(MockEngine::new(event_sink(handle.clone()), simulate_recovery));
            let hotkey = engine.settings().pause_hotkey;
            app.manage(AppState { engine, tray: Mutex::new(None), hotkey: Mutex::new(None) });
            build_tray(&handle)?;
            if let Err(e) = register_hotkey(&handle, &hotkey) {
                eprintln!("{}", e.message);
            }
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
