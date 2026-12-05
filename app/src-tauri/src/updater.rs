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
//! after `seal_before_quit`.

use super::{AppState, CmdResult, CommandError, QUIT_SEAL_TIMEOUT};
use segcap_app_engine::shell::seal_before_quit;
use segcap_app_engine::store::default_config_dir;
use segcap_app_engine::update::{
    self, AfterCheck, BuildInputs, BuildUpdater, Schedule, UpdateRecord, UpdateStatus, UpdateStore,
    UpdateTracker,
};
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_updater::{Update, UpdaterExt};

/// How long one request for the manifest may take.
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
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

/// Asks the channel manifest once and decides. Never fails: every problem
/// ends up in the status the window shows.
async fn ask(app: &AppHandle) -> Asked {
    let updates = app.state::<Updates>();
    let BuildUpdater::Enabled(setup) = &updates.build else {
        return Asked::default();
    };
    if app.state::<AppState>().quitting.load(Ordering::SeqCst)
        || !updates.tracker.lock().unwrap().begin_check()
    {
        return Asked::default();
    }
    publish(app);

    let engine = app.state::<AppState>().engine.clone();
    let exit_app = app.clone();
    let updater = app
        .updater_builder()
        .pubkey(setup.pubkey.clone())
        .timeout(CHECK_TIMEOUT)
        // Every offer comes back, also an older one: what happens with it
        // is decided, and said, by `update::decide`.
        .version_comparator(|_, _| true)
        // Windows only: runs when the installer is about to start and the
        // process is about to exit.
        .on_before_exit(move || {
            engine.shutdown();
            exit_app.cleanup_before_exit();
        })
        .endpoints(vec![setup.endpoint.clone()])
        .and_then(|b| b.build());
    let offer = match updater {
        Ok(updater) => updater.check().await,
        Err(e) => Err(e),
    };

    let answered = offer.is_ok();
    let mut tracker = updates.tracker.lock().unwrap();
    let (after, update) = match offer {
        Err(e) => {
            tracker.check_failed(&e.to_string());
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
/// key, and that the signature was made for the announced version.
async fn download(app: &AppHandle, mut update: Update) {
    let updates = app.state::<Updates>();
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
        .await;
    match result {
        Ok(bytes) => {
            *updates.downloaded.lock().unwrap() = Some(Downloaded { update, bytes });
            updates.tracker.lock().unwrap().download_finished();
        }
        Err(e) => updates
            .tracker
            .lock()
            .unwrap()
            .download_failed(&e.to_string()),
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

/// Runs the installer for the downloaded bundle. On Windows this does not
/// return when it works: the process exits and the installer takes over
/// (and starts the new version when `restart` is set). The caller has
/// brought the recorder to idle.
fn run_installer(app: &AppHandle, restart: bool) -> Result<(), String> {
    let updates = app.state::<Updates>();
    let Some(Downloaded { update, bytes }) = updates.downloaded.lock().unwrap().take() else {
        return Err("no downloaded update was found".into());
    };
    // Verifies the bytes once more before anything is run.
    update
        .restart_after_install(restart)
        .install(&bytes)
        .map_err(|e| e.to_string())?;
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
    if state.quitting.swap(true, Ordering::SeqCst) {
        return Err(refuse("busy", "segcap is already quitting."));
    }
    if !updates.tracker.lock().unwrap().begin_install() {
        state.quitting.store(false, Ordering::SeqCst);
        return Err(refuse("invalid", "No update is ready to install."));
    }
    publish(app);
    // A recording that started since the check above is sealed, not cut.
    let failure = if !seal_before_quit(&state.engine, QUIT_SEAL_TIMEOUT) {
        Some(("the recorder did not come to rest".to_string(), true))
    } else {
        run_installer(app, true).err().map(|e| (e, false))
    };
    let Some((error, keep)) = failure else {
        return Ok(());
    };
    updates.tracker.lock().unwrap().install_failed(&error, keep);
    state.quitting.store(false, Ordering::SeqCst);
    let status = publish(app);
    let message = status.outcome.map(|o| o.message).unwrap_or(error);
    Err(refuse("internal", message))
}

/// Called while quitting, after the recording was sealed: installs a
/// downloaded update without starting the app again. Returns only if there
/// was nothing to install or the installer could not be started.
pub fn install_on_quit(app: &AppHandle) {
    let updates = app.state::<Updates>();
    if !updates.tracker.lock().unwrap().begin_install() {
        return;
    }
    if let Err(e) = run_installer(app, false) {
        eprintln!("the downloaded update was not installed on quit: {e}");
    }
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
