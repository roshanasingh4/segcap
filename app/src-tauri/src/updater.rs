//! Self-update: the thin layer between `tauri-plugin-updater` (network,
//! signature check, running the installer) and the decisions in
//! `segcap_app_engine::update` (channel, downgrade refusal, staged rollout,
//! halt, schedule), which are tested there.
//!
//! The channel, the public key and the manifest address are baked in at
//! build time (`SEGCAP_CHANNEL`, `SEGCAP_UPDATER_PUBKEY`,
//! `SEGCAP_UPDATE_ENDPOINT`). A build without a channel or without a key
//! does not register the plugin and never asks anyone for anything.
//!
//! A recording is never interrupted: bundles are downloaded and verified in
//! the background, and the installer only runs while the recorder is idle,
//! either when the user asks for it or when the app quits, in both cases
//! after `seal_before_quit` and with the app's exit gate closed, so no
//! recording starts between the seal and the installer.
//!
//! A recording that was interrupted and is about to restart on its own
//! (state `resuming`) is a recording here: "Install and restart" is
//! refused with the reason until the user stops it, and the engine's
//! automatic restart goes through the same exit gate as a start by the
//! user, so none begins once the gate is closed.
//!
//! A downloaded bundle is installed only after the channel was asked again,
//! immediately before, and still offers exactly that version to this
//! install (`update::install_gate`). If the channel cannot be reached,
//! nothing is installed: not on quit, and not on "Install and restart".

use super::{AppState, CmdResult, CommandError, QUIT_SEAL_TIMEOUT};
use segcap_app_engine::shell::{resume_after_install, seal_before_install, Leaving, Sealed};
use segcap_app_engine::store::default_config_dir;
use segcap_app_engine::update::{
    self, AfterCheck, BuildInputs, BuildUpdater, InstallGate, Recheck, Schedule, UpdateRecord,
    UpdateStatus, UpdateStore, UpdateTracker, UpdaterSetup,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_updater::{Update, UpdaterExt};

/// How long one request for the manifest may take.
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
/// How long asking the manifest again may take right before an install.
/// Shorter than a normal check: the user, or a quit, is waiting for it.
const RECHECK_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the download of one bundle may take.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// What this build was given at build time.
pub fn build() -> BuildUpdater {
    update::resolve_build(BuildInputs {
        channel: option_env!("SEGCAP_CHANNEL"),
        pubkey: option_env!("SEGCAP_UPDATER_PUBKEY"),
        endpoint: option_env!("SEGCAP_UPDATE_ENDPOINT"),
    })
}

fn commit() -> Option<&'static str> {
    option_env!("SEGCAP_BUILD_SHA")
        .map(str::trim)
        .filter(|c| !c.is_empty())
}

/// The line `segcap-app --version` prints: `segcap 0.2.0-canary.57 (canary, 1a2b3c4)`.
pub fn version_line(version: &str) -> String {
    let channel = build().channel().map_or("local build", |c| c.as_str());
    match commit() {
        Some(commit) => format!("segcap {version} ({channel}, {commit})"),
        None => format!("segcap {version} ({channel})"),
    }
}

/// A bundle that is downloaded and verified, with the update it belongs to.
struct Downloaded {
    update: Update,
    bytes: Vec<u8>,
}

pub struct Updates {
    build: BuildUpdater,
    tracker: Mutex<UpdateTracker>,
    store: UpdateStore,
    record: Mutex<UpdateRecord>,
    downloaded: Mutex<Option<Downloaded>>,
    /// Set by the plugin's `on_before_exit` hook: the recorder and the
    /// tray were shut down because the installer is about to start.
    torn_down: Arc<AtomicBool>,
}

impl Updates {
    pub fn new(version: &str) -> Self {
        let build = build();
        let store = UpdateStore::new(&default_config_dir());
        let (record, warning) = store.load_or_create();
        if let Some(warning) = warning {
            eprintln!("{warning}");
        }
        Self {
            tracker: Mutex::new(UpdateTracker::new(
                version,
                commit(),
                &build,
                record.last_check,
            )),
            build,
            store,
            record: Mutex::new(record),
            downloaded: Mutex::new(None),
            torn_down: Arc::new(AtomicBool::new(false)),
        }
    }

    fn status(&self) -> UpdateStatus {
        self.tracker.lock().unwrap().status()
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn publish(app: &AppHandle) -> UpdateStatus {
    let status = app.state::<Updates>().status();
    let _ = app.emit("update", &status);
    status
}

/// Registers the updater plugin, only for a build that updates itself. The
/// key comes from the build, not from tauri.conf.json.
pub fn plugin(builder: tauri::Builder<tauri::Wry>) -> tauri::Builder<tauri::Wry> {
    match build() {
        BuildUpdater::Enabled(setup) => builder.plugin(
            tauri_plugin_updater::Builder::new()
                .pubkey(setup.pubkey)
                .build(),
        ),
        BuildUpdater::Disabled { .. } => builder,
    }
}

/// What one request for the manifest came to.
#[derive(Default)]
struct Asked {
    /// The manifest was fetched and understood.
    answered: bool,
    /// The update to download, if the decision was to take it.
    take: Option<Update>,
}

/// Fetches the channel manifest once. `Ok(None)` when it offers nothing.
async fn fetch(
    app: &AppHandle,
    setup: &UpdaterSetup,
    timeout: Duration,
) -> Result<Option<Update>, String> {
    let engine = app.state::<AppState>().engine.clone();
    let torn_down = app.state::<Updates>().torn_down.clone();
    let exit_app = app.clone();
    let updater = app
        .updater_builder()
        .pubkey(setup.pubkey.clone())
        .timeout(timeout)
        // Every offer comes back, also an older one: what happens with it
        // is decided, and said, by `update::decide`.
        .version_comparator(|_, _| true)
        // Windows only: runs after the bundle was verified and unpacked,
        // right before the installer is started and the process exits. If
        // the installer then fails to start, `run_installer` sees the flag
        // and knows the app cannot simply carry on.
        .on_before_exit(move || {
            torn_down.store(true, Ordering::SeqCst);
            engine.shutdown();
            exit_app.cleanup_before_exit();
        })
        .endpoints(vec![setup.endpoint.clone()])
        .and_then(|b| b.build())
        .map_err(|e| e.to_string())?;
    updater.check().await.map_err(|e| e.to_string())
}

/// Asks the channel manifest once and decides. Never fails: every problem
/// ends up in the status the window shows.
async fn ask(app: &AppHandle) -> Asked {
    let updates = app.state::<Updates>();
    let BuildUpdater::Enabled(setup) = &updates.build else {
        return Asked::default();
    };
    if app.state::<AppState>().gate.leaving().is_some()
        || !updates.tracker.lock().unwrap().begin_check()
    {
        return Asked::default();
    }
    publish(app);

    let offer = fetch(app, setup, CHECK_TIMEOUT).await;

    let answered = offer.is_ok();
    // If an install began while the request was under way, the tracker
    // ignores the answer: the install asks the channel itself.
    let mut tracker = updates.tracker.lock().unwrap();
    let (after, update) = match offer {
        Err(e) => {
            tracker.check_failed(&e);
            (AfterCheck::Nothing, None)
        }
        Ok(None) => (tracker.check_found_nothing(now_unix()), None),
        Ok(Some(update)) => {
            let record = updates.record.lock().unwrap();
            let decision = update::decide_from_manifest(
                &update.current_version,
                setup.channel,
                &record.install_id,
                &update.version,
                &update.raw_json,
            );
            let after = tracker.check_answered(
                now_unix(),
                &update.version,
                update.body.as_deref(),
                &decision,
            );
            (after, Some(update))
        }
    };
    let last_check = tracker.status().last_check;
    drop(tracker);

    {
        let mut record = updates.record.lock().unwrap();
        if record.last_check != last_check {
            record.last_check = last_check;
            if let Err(e) = updates.store.save(&record) {
                eprintln!("update state not saved: {e:#}");
            }
        }
    }
    if matches!(after, AfterCheck::Download | AfterCheck::DropDownloaded) {
        // Halted, refused, or replaced by a newer offer: the old bundle
        // must not be installed any more.
        *updates.downloaded.lock().unwrap() = None;
    }
    publish(app);
    Asked {
        answered,
        take: update.filter(|_| after == AfterCheck::Download),
    }
}

/// Downloads and verifies `update` in the background of whatever the
/// recorder is doing. The plugin checks the signature against the baked
/// key and, as long as tauri.conf.json says `requireSignedVersion`, that
/// the signature was made for the announced version. `check_download`
/// then makes both checks again without that switch.
async fn download(app: &AppHandle, mut update: Update) {
    let updates = app.state::<Updates>();
    let BuildUpdater::Enabled(setup) = &updates.build else {
        return;
    };
    update.timeout = Some(DOWNLOAD_TIMEOUT);
    let mut last_push = Instant::now();
    let result = update
        .download(
            |chunk, total| {
                updates
                    .tracker
                    .lock()
                    .unwrap()
                    .download_progress(chunk as u64, total);
                if last_push.elapsed() >= Duration::from_millis(500) {
                    last_push = Instant::now();
                    publish(app);
                }
            },
            || {},
        )
        .await
        .map_err(|e| e.to_string())
        .and_then(|bytes| {
            update::check_download(setup, &update.version, &update.signature, &bytes)?;
            Ok(bytes)
        });
    match result {
        Ok(bytes) => {
            *updates.downloaded.lock().unwrap() = Some(Downloaded { update, bytes });
            updates.tracker.lock().unwrap().download_finished();
        }
        Err(e) => updates.tracker.lock().unwrap().download_failed(&e),
    }
    publish(app);
}

/// One full round: ask, and download if there is something to take.
/// Returns whether the manifest was answered.
async fn round(app: &AppHandle) -> bool {
    let asked = ask(app).await;
    if let Some(update) = asked.take {
        download(app, update).await;
    }
    asked.answered
}

/// Checks after launch and then every few hours, with jitter.
pub fn spawn_loop(app: AppHandle) {
    if !matches!(app.state::<Updates>().build, BuildUpdater::Enabled(_)) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("update-check".into())
        .spawn(move || {
            let schedule = Schedule::default();
            let last = app.state::<Updates>().status().last_check;
            std::thread::sleep(schedule.first_delay(last, now_unix(), update::random_unit()));
            loop {
                let answered = tauri::async_runtime::block_on(round(&app));
                std::thread::sleep(schedule.next_delay(answered, update::random_unit()));
            }
        });
    if let Err(e) = spawned {
        eprintln!("automatic update checks could not start: {e}");
    }
}

fn refuse(code: &'static str, message: impl Into<String>) -> CommandError {
    CommandError {
        code,
        message: message.into(),
        backlog: None,
    }
}

/// Asks the channel again whether the downloaded bundle may still be
/// installed: not halted, still inside the rollout, still the current
/// version. Blocks for at most `RECHECK_TIMEOUT`.
fn confirm_install(app: &AppHandle) -> InstallGate {
    let updates = app.state::<Updates>();
    let BuildUpdater::Enabled(setup) = &updates.build else {
        return InstallGate::Drop("this build does not update itself".into());
    };
    let downloaded = updates
        .downloaded
        .lock()
        .unwrap()
        .as_ref()
        .map(|d| d.update.version.clone());
    let Some(downloaded) = downloaded else {
        return InstallGate::Drop("no downloaded update was found".into());
    };
    let offer = tauri::async_runtime::block_on(fetch(app, setup, RECHECK_TIMEOUT));
    let decision;
    let recheck = match &offer {
        Err(e) => Recheck::Unreachable(e),
        Ok(None) => Recheck::Nothing,
        Ok(Some(update)) => {
            decision = update::decide_from_manifest(
                &update.current_version,
                setup.channel,
                &updates.record.lock().unwrap().install_id,
                &update.version,
                &update.raw_json,
            );
            Recheck::Offer {
                version: &update.version,
                decision: &decision,
            }
        }
    };
    update::install_gate(&downloaded, recheck)
}

/// Why the installer did not run.
struct NotInstalled {
    error: String,
    /// The recorder and the tray were already shut down for the installer
    /// (`on_before_exit` ran) when starting it failed: the app cannot just
    /// carry on.
    torn_down: bool,
}

/// Runs the installer for the downloaded bundle. On Windows this does not
/// return when it works: the process exits and the installer takes over
/// (and starts the new version when `restart` is set). The caller has
/// brought the recorder to idle and asked the channel again.
fn run_installer(app: &AppHandle, restart: bool) -> Result<(), NotInstalled> {
    let updates = app.state::<Updates>();
    let before = |error: String| NotInstalled {
        error,
        torn_down: false,
    };
    let Some(Downloaded { update, bytes }) = updates.downloaded.lock().unwrap().take() else {
        return Err(before("no downloaded update was found".into()));
    };
    // The bytes are verified once more before anything is run, here and
    // again by the plugin.
    if let BuildUpdater::Enabled(setup) = &updates.build {
        update::check_download(setup, &update.version, &update.signature, &bytes)
            .map_err(before)?;
    }
    updates.torn_down.store(false, Ordering::SeqCst);
    update
        .restart_after_install(restart)
        .install(&bytes)
        .map_err(|e| NotInstalled {
            error: e.to_string(),
            torn_down: updates.torn_down.load(Ordering::SeqCst),
        })?;
    // Only platforms other than Windows get here (development builds).
    app.state::<AppState>().engine.shutdown();
    if restart {
        app.restart();
    }
    Ok(())
}

/// The user asked to install the downloaded update and restart.
fn install_now(app: &AppHandle) -> CmdResult<()> {
    let state = app.state::<AppState>();
    let updates = app.state::<Updates>();
    if let Some(why) = update::install_blocker(state.engine.status().state) {
        return Err(refuse("busy", why));
    }
    // From here until the attempt ends no recording starts. This is not
    // the quit flag: a Quit clicked while this runs is accepted and waits
    // for `exit`.
    if let Err(why) = state.gate.begin_install() {
        return Err(refuse(
            "busy",
            match why {
                Leaving::Quitting => "segcap is already quitting.",
                Leaving::Installing => "The update is already being installed.",
                Leaving::SessionEnding => "Windows is signing out or shutting down.",
            },
        ));
    }
    let exit = state.exit.lock().unwrap_or_else(|e| e.into_inner());
    if !updates.tracker.lock().unwrap().begin_install() {
        state.gate.end_install();
        return Err(refuse("invalid", "No update is ready to install."));
    }
    publish(app);

    // How the seal below left the recorder: a recording it ended is
    // started again if the install is given up.
    let sealed: Sealed;
    // (what went wrong, keep the bundle, the app was already torn down)
    let (error, keep, torn_down) = 'attempt: {
        // A start that got in before the gate closed returns first; its
        // recording, like one that began since the check above, is sealed,
        // not cut.
        state.gate.wait_for_starts(QUIT_SEAL_TIMEOUT);
        sealed = seal_before_install(&state.engine, QUIT_SEAL_TIMEOUT);
        if !sealed.idle {
            break 'attempt ("the recorder did not come to rest".to_string(), true, false);
        }
        match confirm_install(app) {
            InstallGate::Go => {}
            InstallGate::Keep(why) => break 'attempt (why, true, false),
            InstallGate::Drop(why) => {
                *updates.downloaded.lock().unwrap() = None;
                break 'attempt (why, false, false);
            }
        }
        // A Quit clicked while this was sealing and asking the channel is
        // honoured: the update is installed, and segcap is not started
        // again.
        match run_installer(app, !state.gate.quitting()) {
            Ok(()) => return Ok(()),
            Err(e) => (e.error, false, e.torn_down),
        }
    };

    if torn_down && !state.gate.quitting() {
        // The installer did not start, but the uploader is stopped and the
        // tray icon is gone: this process is no longer a working segcap.
        // Start it again, in the version that is installed.
        eprintln!("the installer could not be started ({error}); restarting segcap");
        updates
            .tracker
            .lock()
            .unwrap()
            .install_failed_restarting(&error);
        publish(app);
        app.restart();
    }
    updates.tracker.lock().unwrap().install_failed(&error, keep);
    state.gate.end_install();
    // The update did not happen. A recording the seal ended goes on, in a
    // new session, unless the app was torn down or is quitting. Still
    // under `exit`: a quit asked for meanwhile seals this one too.
    if !torn_down {
        match resume_after_install(&*state.engine, &state.gate, sealed) {
            // Started again, or nothing to start again, or the user
            // started one in the meantime.
            Ok(_) => {}
            // Nothing records although something did before the install:
            // also when the start was refused as busy (the data folder
            // or the server was changed and waits for a restart).
            Err(e) => {
                // Shown now or when a window next opens. The intent to
                // record stands (`resume_after_install`): the app
                // failed, the user did not stop it, and the next launch
                // tries again.
                super::report_error(
                    app,
                    segcap_app_engine::engine::EngineError {
                        code: "install".into(),
                        message: format!(
                            "The recording that was stopped for the update could not be started again: {e} {}",
                            segcap_app_engine::intent::resume_again(
                                state.engine.settings().startup.resume_recording
                            )
                        ),
                    },
                );
            }
        }
        super::push_status(app);
    }
    let status = publish(app);
    // A quit asked for meanwhile runs now (and exits a torn down app).
    drop(exit);
    let message = status.outcome.map(|o| o.message).unwrap_or(error);
    Err(refuse("internal", message))
}

/// Called while quitting, after the recording was sealed and with the exit
/// gate closed: installs a downloaded update without starting the app
/// again, if the channel still offers it. Returns only if there was
/// nothing to install, the channel said no or could not be asked, or the
/// installer could not be started; the caller then exits the app.
pub fn install_on_quit(app: &AppHandle) {
    let updates = app.state::<Updates>();
    if !updates.tracker.lock().unwrap().begin_install() {
        return;
    }
    let why = match confirm_install(app) {
        InstallGate::Go => match run_installer(app, false) {
            Ok(()) => return,
            Err(e) => e.error,
        },
        InstallGate::Keep(why) | InstallGate::Drop(why) => why,
    };
    eprintln!("the downloaded update was not installed on quit: {why}");
}

/* ------------------------------------------------------------------ */
/* Commands                                                            */
/* ------------------------------------------------------------------ */

#[tauri::command]
pub fn get_update_status(updates: State<'_, Updates>) -> UpdateStatus {
    updates.status()
}

/// Checks now. Returns once the manifest is answered; a download it starts
/// continues in the background and reports through `update` events.
#[tauri::command]
pub async fn check_for_updates(app: AppHandle) -> CmdResult<UpdateStatus> {
    if let Some(update) = ask(&app).await.take {
        let app = app.clone();
        tauri::async_runtime::spawn(async move { download(&app, update).await });
    }
    Ok(app.state::<Updates>().status())
}

#[tauri::command]
pub async fn install_update(app: AppHandle) -> CmdResult<()> {
    tauri::async_runtime::spawn_blocking(move || install_now(&app))
        .await
        .map_err(super::internal)?
}
