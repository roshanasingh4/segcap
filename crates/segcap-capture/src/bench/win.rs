//! The Windows side of the benchmark: samplers, machine facts, the load
//! child process and the two-phase run.

use super::gpu;
use super::load::{self, LoadStat};
use super::{
    BenchOptions, Display, Load, LoadReport, Machine, Metric, RecorderFailure, RecorderReport,
    Report, ReportInputs, Sample, SessionFacts, Settings,
};
use crate::{d3d, sysinfo, Recorder, RecorderConfig, RecorderHandle};
use anyhow::{anyhow, bail, Context, Result};
use segcap_core::journal::{Journal, JOURNAL_FILE_NAME};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{ERROR_SUCCESS, FILETIME};
use windows::Win32::Graphics::Gdi::{EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS};
use windows::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
    PdhGetFormattedCounterValue, PdhOpenQueryW, PDH_FMT_COUNTERVALUE, PDH_FMT_COUNTERVALUE_ITEM_W,
    PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA,
};
use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{
    GetActiveProcessorCount, GetCurrentProcess, GetProcessIoCounters, GetProcessTimes,
    GetSystemTimes, IO_COUNTERS,
};

const MB: f64 = 1024.0 * 1024.0;
/// PDH_CSTATUS_VALID_DATA and PDH_CSTATUS_NEW_DATA.
const PDH_CSTATUS_OK: [u32; 2] = [0, 1];
/// Time for the load (and the machine) to settle before the baseline.
const SETTLE: Duration = Duration::from_secs(2);
const LOAD_READY_TIMEOUT: Duration = Duration::from_secs(15);

fn ft(f: FILETIME) -> u64 {
    ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64
}

/// One PDH query holding one counter path (which may be a wildcard).
struct PdhCounter {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
    path: String,
}

impl PdhCounter {
    /// Opens the query and takes the first collection (rate counters need
    /// two collections before they yield a value).
    fn open(path: PCWSTR) -> Result<Self, String> {
        // SAFETY: `path` is a NUL-terminated literal.
        let name = unsafe { path.to_string() }.unwrap_or_default();
        let mut query = PDH_HQUERY::default();
        // SAFETY: valid out pointer; a null data source means live data.
        let status = unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) };
        if status != ERROR_SUCCESS.0 {
            return Err(format!("PdhOpenQueryW failed with status {status:#010X}"));
        }
        let mut this = Self {
            query,
            counter: PDH_HCOUNTER::default(),
            path: name,
        };
        // SAFETY: open query, NUL-terminated path, valid out pointer.
        let status = unsafe { PdhAddEnglishCounterW(this.query, path, 0, &mut this.counter) };
        if status != ERROR_SUCCESS.0 {
            return Err(format!(
                "PdhAddEnglishCounterW({}) failed with status {status:#010X} (the counter does not exist on this system)",
                this.path
            ));
        }
        // A failure here shows up again, and is reported, at the first read.
        let _ = this.collect();
        Ok(this)
    }

    fn collect(&self) -> Result<(), String> {
        // SAFETY: open query.
        let status = unsafe { PdhCollectQueryData(self.query) };
        if status != ERROR_SUCCESS.0 {
            return Err(format!(
                "PdhCollectQueryData({}) failed with status {status:#010X}",
                self.path
            ));
        }
        Ok(())
    }

    /// Collect and read a single-instance counter.
    fn value(&self) -> Result<f64, String> {
        self.collect()?;
        let mut v = PDH_FMT_COUNTERVALUE::default();
        // SAFETY: valid counter and out pointer.
        let status =
            unsafe { PdhGetFormattedCounterValue(self.counter, PDH_FMT_DOUBLE, None, &mut v) };
        if status != ERROR_SUCCESS.0 || !PDH_CSTATUS_OK.contains(&v.CStatus) {
            return Err(format!(
                "PdhGetFormattedCounterValue({}) failed with status {status:#010X}, counter status {:#010X}",
                self.path, v.CStatus
            ));
        }
        // SAFETY: PDH_FMT_DOUBLE was requested, so the double member is set.
        Ok(unsafe { v.Anonymous.doubleValue })
    }

    /// Collect and read every instance of a wildcard counter.
    fn instances(&self) -> Result<Vec<(String, f64)>, String> {
        self.collect()?;
        // The instance list can grow between the sizing call and the read.
        for _ in 0..4 {
            let (mut bytes, mut count) = (0u32, 0u32);
            // SAFETY: sizing call with no buffer.
            let status = unsafe {
                PdhGetFormattedCounterArrayW(
                    self.counter,
                    PDH_FMT_DOUBLE,
                    &mut bytes,
                    &mut count,
                    None,
                )
            };
            if status == ERROR_SUCCESS.0 && count == 0 {
                return Ok(Vec::new());
            }
            if status != PDH_MORE_DATA {
                return Err(format!(
                    "PdhGetFormattedCounterArrayW({}) failed with status {status:#010X}",
                    self.path
                ));
            }
            // u64 storage keeps the items (pointer + value) aligned; the
            // instance names live in the same buffer, after the items.
            let mut buf = vec![0u64; (bytes as usize).div_ceil(8) + 1];
            let items = buf.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
            // SAFETY: the buffer holds at least `bytes` bytes.
            let status = unsafe {
                PdhGetFormattedCounterArrayW(
                    self.counter,
                    PDH_FMT_DOUBLE,
                    &mut bytes,
                    &mut count,
                    Some(items),
                )
            };
            if status == PDH_MORE_DATA {
                continue;
            }
            if status != ERROR_SUCCESS.0 {
                return Err(format!(
                    "PdhGetFormattedCounterArrayW({}) failed with status {status:#010X}",
                    self.path
                ));
            }
            let mut out = Vec::with_capacity(count as usize);
            for i in 0..count as usize {
                // SAFETY: PDH wrote `count` items at the start of the
                // buffer, each with a NUL-terminated name inside it; `buf`
                // is alive for the whole loop.
                let (name, value) = unsafe {
                    let item = &*items.add(i);
                    if !PDH_CSTATUS_OK.contains(&item.FmtValue.CStatus) || item.szName.is_null() {
                        continue;
                    }
                    (
                        item.szName.to_string().unwrap_or_default(),
                        item.FmtValue.Anonymous.doubleValue,
                    )
                };
                out.push((name, value));
            }
            return Ok(out);
        }
        Err(format!(
            "PdhGetFormattedCounterArrayW({}) kept asking for a larger buffer",
            self.path
        ))
    }
}

impl Drop for PdhCounter {
    fn drop(&mut self) {
        // SAFETY: closes the query opened in `open` (and its counter).
        unsafe { PdhCloseQuery(self.query) };
    }
}

/// Cumulative counters behind the per-interval rates.
struct Raw {
    at: Instant,
    system: Option<(u64, u64)>,
    process_cpu: Option<u64>,
    process_write: Option<u64>,
}

impl Raw {
    fn read() -> Self {
        let (mut idle, mut kernel, mut user) = Default::default();
        // SAFETY: valid out pointers.
        let system = unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) }
            .ok()
            // Kernel time includes idle time.
            .map(|()| (ft(idle), ft(kernel) + ft(user)));
        let (mut c, mut e, mut k, mut u) = Default::default();
        // SAFETY: pseudo handle and valid out pointers.
        let process_cpu =
            unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) }
                .ok()
                .map(|()| ft(k) + ft(u));
        let mut io = IO_COUNTERS::default();
        // SAFETY: pseudo handle and valid out pointer.
        let process_write = unsafe { GetProcessIoCounters(GetCurrentProcess(), &mut io) }
            .ok()
            .map(|()| io.WriteTransferCount);
        Self {
            at: Instant::now(),
            system,
            process_cpu,
            process_write,
        }
    }
}

fn available_memory_mb() -> Option<f64> {
    memory_status().map(|m| m.ullAvailPhys as f64 / MB)
}

fn memory_status() -> Option<MEMORYSTATUSEX> {
    let mut m = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: properly sized struct.
    unsafe { GlobalMemoryStatusEx(&mut m) }.ok().map(|()| m)
}

fn working_set_mb() -> Option<f64> {
    let mut m = PROCESS_MEMORY_COUNTERS::default();
    let cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // SAFETY: pseudo handle, properly sized struct.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut m, cb) }
        .as_bool()
        .then(|| m.WorkingSetSize as f64 / MB)
}

struct Sampler {
    cpus: u32,
    prev: Raw,
    gpu: Result<PdhCounter, String>,
    disk: Result<PdhCounter, String>,
    load: Option<Arc<Mutex<Option<LoadStat>>>>,
    /// Whether the load includes the CPU workers.
    load_has_cpu: bool,
    prev_load: Option<LoadStat>,
    /// Last failure per metric, for the report.
    errors: BTreeMap<Metric, String>,
}

impl Sampler {
    fn new(load: Option<Arc<Mutex<Option<LoadStat>>>>, load_has_cpu: bool) -> Self {
        // SAFETY: no preconditions. 0xFFFF = ALL_PROCESSOR_GROUPS.
        let cpus = unsafe { GetActiveProcessorCount(0xFFFF) }.max(1);
        Self {
            cpus,
            prev: Raw::read(),
            gpu: PdhCounter::open(w!("\\GPU Engine(*)\\Utilization Percentage")),
            disk: PdhCounter::open(w!("\\PhysicalDisk(_Total)\\Disk Write Bytes/sec")),
            load,
            load_has_cpu,
            prev_load: None,
            errors: BTreeMap::new(),
        }
    }

    fn latest_load(&self) -> Option<LoadStat> {
        let slot = self.load.as_ref()?;
        *slot.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Start a new measurement interval (call at the start of a phase).
    fn reset(&mut self) {
        self.prev = Raw::read();
        self.prev_load = self.latest_load();
        if let Ok(c) = &self.gpu {
            let _ = c.collect();
        }
        if let Ok(c) = &self.disk {
            let _ = c.collect();
        }
    }

    /// Everything since the previous `sample` or `reset`.
    fn sample(&mut self) -> Sample {
        let now = Raw::read();
        let mut s = Sample::default();
        let wall_hns = now.at.duration_since(self.prev.at).as_nanos() as u64 / 100;
        let secs = wall_hns as f64 / 1e7;

        s.set(
            Metric::SystemCpu,
            match (self.prev.system, now.system) {
                (Some((idle0, total0)), Some((idle1, total1))) if total1 > total0 => {
                    let idle = idle1.saturating_sub(idle0) as f64;
                    Some((100.0 * (1.0 - idle / (total1 - total0) as f64)).clamp(0.0, 100.0))
                }
                _ => None,
            },
        );
        s.set(
            Metric::ProcessCpu,
            match (self.prev.process_cpu, now.process_cpu) {
                (Some(a), Some(b)) => {
                    crate::stats::cpu_percent(b.saturating_sub(a), wall_hns, self.cpus)
                }
                _ => None,
            },
        );
        s.set(Metric::AvailableMemory, available_memory_mb());
        s.set(Metric::ProcessWorkingSet, working_set_mb());
        s.set(
            Metric::ProcessWrite,
            match (self.prev.process_write, now.process_write) {
                (Some(a), Some(b)) if secs > 0.0 => Some(b.saturating_sub(a) as f64 / MB / secs),
                _ => None,
            },
        );

        const GPU: [Metric; 3] = [
            Metric::GpuBusiestEngine,
            Metric::Gpu3d,
            Metric::GpuVideoEncode,
        ];
        match self
            .gpu
            .as_ref()
            .map_err(String::clone)
            .and_then(PdhCounter::instances)
        {
            Ok(instances) => {
                let g = gpu::aggregate(instances.iter().map(|(n, v)| (n.as_str(), *v)));
                for (m, v, what) in [
                    (GPU[0], g.busiest, "GPU engine"),
                    (GPU[1], g.three_d, "engine of type 3D"),
                    (GPU[2], g.video_encode, "engine of type VideoEncode"),
                ] {
                    s.set(m, v);
                    if v.is_none() {
                        self.errors.insert(
                            m,
                            format!("the GPU Engine performance counter reports no {what} on this system"),
                        );
                    }
                }
            }
            Err(e) => {
                for m in GPU {
                    self.errors.insert(m, e.clone());
                }
            }
        }
        match self
            .disk
            .as_ref()
            .map_err(String::clone)
            .and_then(PdhCounter::value)
        {
            Ok(v) => s.set(Metric::SystemDiskWrite, Some(v / MB)),
            Err(e) => {
                self.errors.insert(Metric::SystemDiskWrite, e);
            }
        }

        let load_now = self.latest_load();
        if let (Some(a), Some(b)) = (self.prev_load, load_now) {
            if let Some((fps, iters)) = b.rates_since(a) {
                s.set(Metric::LoadUiFps, Some(fps));
                if self.load_has_cpu {
                    s.set(Metric::LoadCpuWork, Some(iters / 1e6));
                }
            }
        }
        if load_now.is_some() {
            self.prev_load = load_now;
        }
        self.prev = now;
        s
    }
}

/// Sample every `interval` for `seconds`. Stops early (with an error) when
/// interrupted, and early (without one) when the recorder failed; the
/// caller reports that failure.
fn collect_phase(
    sampler: &mut Sampler,
    seconds: f64,
    interval: Duration,
    interrupted: &AtomicBool,
    recorder: Option<&RecorderHandle>,
) -> Result<(f64, Vec<Sample>)> {
    sampler.reset();
    let started = Instant::now();
    let total = Duration::from_secs_f64(seconds);
    let mut samples = Vec::new();
    let mut next = interval;
    while next <= total {
        // Sleep in short steps so Ctrl+C and a recorder failure are noticed.
        while started.elapsed() < next {
            if interrupted.load(Relaxed) {
                bail!("interrupted");
            }
            if recorder.is_some_and(RecorderHandle::is_failed) {
                return Ok((started.elapsed().as_secs_f64(), samples));
            }
            let left = next.saturating_sub(started.elapsed());
            std::thread::sleep(left.min(Duration::from_millis(20)));
        }
        samples.push(sampler.sample());
        next += interval;
    }
    Ok((started.elapsed().as_secs_f64(), samples))
}

fn cpu_model() -> Option<String> {
    let mut buf = [0u16; 256];
    let mut bytes = std::mem::size_of_val(&buf) as u32;
    // SAFETY: buffer and byte count describe the same allocation;
    // RRF_RT_REG_SZ guarantees NUL termination.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0"),
            w!("ProcessorNameString"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let name = crate::winerr::wide_to_string(&buf);
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    (!name.is_empty()).then_some(name)
}

fn refresh_hz(device_name: &str) -> Option<u32> {
    let wide: Vec<u16> = device_name.encode_utf16().chain(Some(0)).collect();
    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: NUL-terminated device name, properly sized struct.
    let ok =
        unsafe { EnumDisplaySettingsW(PCWSTR(wide.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode) };
    // 0 and 1 mean "the hardware default", not a rate.
    (ok.as_bool() && mode.dmDisplayFrequency > 1).then_some(mode.dmDisplayFrequency)
}

fn machine() -> Machine {
    let gpus = match d3d::adapters() {
        Ok(list) => list
            .into_iter()
            .map(|(a, _)| {
                if a.software {
                    format!("{} (software adapter)", a.name)
                } else {
                    format!("{} ({} MB dedicated)", a.name, a.dedicated_video_memory_mb)
                }
            })
            .collect(),
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "enumerating GPU adapters failed");
            Vec::new()
        }
    };
    let display = match d3d::monitors() {
        Ok(ms) => ms
            .iter()
            .find(|m| m.info.primary)
            .or(ms.first())
            .map(|m| Display {
                width: m.info.width,
                height: m.info.height,
                refresh_hz: refresh_hz(&m.info.device_name),
            }),
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "enumerating monitors failed");
            None
        }
    };
    Machine {
        cpu_model: cpu_model(),
        // SAFETY: no preconditions. 0xFFFF = ALL_PROCESSOR_GROUPS.
        logical_processors: Some(unsafe { GetActiveProcessorCount(0xFFFF) }).filter(|&n| n > 0),
        ram_mb: memory_status().map(|m| m.ullTotalPhys / (1024 * 1024)),
        gpus,
        os: Some(sysinfo::os_version()),
        display,
    }
}

/// The synthetic workload in a child process; killed on drop.
struct LoadChild {
    child: Child,
    latest: Arc<Mutex<Option<LoadStat>>>,
}

impl LoadChild {
    fn spawn(kind: Load, max_secs: f64) -> Result<Self> {
        let exe = std::env::current_exe().context("locating the segcap-bench executable")?;
        let mut child = Command::new(&exe)
            .arg("--load-child")
            .arg(kind.as_str())
            .arg("--load-child-max-secs")
            .arg(format!("{max_secs:.0}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("starting the load process {}", exe.display()))?;
        let stdout = child.stdout.take().context("load process has no stdout")?;
        let latest = Arc::new(Mutex::new(None));
        let (ready_tx, ready_rx) = mpsc::channel();
        let slot = latest.clone();
        std::thread::Builder::new()
            .name("bench-load-reader".into())
            .spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if load::is_ready_line(&line) {
                        let _ = ready_tx.send(());
                    } else if let Some(stat) = LoadStat::parse(&line) {
                        *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(stat);
                    }
                }
            })
            .context("spawning the load reader thread")?;
        let mut this = Self { child, latest };
        match ready_rx.recv_timeout(LOAD_READY_TIMEOUT) {
            Ok(()) => Ok(this),
            Err(_) => {
                let status = this.child.try_wait().ok().flatten();
                Err(match status {
                    Some(s) => anyhow!("the load process exited before showing its window ({s})"),
                    None => anyhow!(
                        "the load process did not show its window within {} s",
                        LOAD_READY_TIMEOUT.as_secs()
                    ),
                })
            }
        }
    }

    fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for LoadChild {
    fn drop(&mut self) {
        // Closing stdin asks the child to leave; kill it if it does not.
        // Its exit code is not looked at: 0 when its window loop returned,
        // `load::FORCED_EXIT_CODE` when its own watchdog had to end it (it
        // says so on stderr, which it shares with us). Either way it is
        // gone, which is all that matters here.
        drop(self.child.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Removes the recording when dropped, unless told to keep it.
struct DataDir {
    path: PathBuf,
    keep: bool,
}

impl Drop for DataDir {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        if let Err(e) = std::fs::remove_dir_all(&self.path) {
            eprintln!(
                "segcap-bench: warning: could not delete the recording in {}: {e}",
                self.path.display()
            );
        }
    }
}

fn file_len(p: &Path) -> Option<u64> {
    std::fs::metadata(p).ok().map(|m| m.len())
}

pub fn run(opts: &BenchOptions, interrupted: &AtomicBool) -> Result<Report> {
    sysinfo::set_dpi_awareness();
    let _com = crate::winerr::ComGuard::mta()?;
    let started_at = crate::pipeline::rfc3339_utc(SystemTime::now());
    let interval = Duration::from_millis(opts.interval_ms);
    let machine = machine();
    let mut notes = Vec::new();

    std::fs::create_dir_all(&opts.out)
        .with_context(|| format!("creating output directory {}", opts.out.display()))?;
    let data = DataDir {
        path: opts.out.join(format!("recording-{}", std::process::id())),
        keep: opts.keep,
    };
    std::fs::create_dir_all(&data.path)
        .with_context(|| format!("creating data directory {}", data.path.display()))?;
    let journal_path = data.path.join(JOURNAL_FILE_NAME);
    let journal = Journal::open(&journal_path)
        .with_context(|| format!("opening journal {}", journal_path.display()))?;

    // The load runs through both phases; it gets a hard lifetime in case
    // this process dies without closing its stdin.
    let logical = machine.logical_processors.unwrap_or(1) as usize;
    let mut load_child = None;
    let load_status = match opts.load {
        Load::None => load::describe(Load::None, logical),
        kind => match LoadChild::spawn(kind, opts.seconds * 2.0 + 120.0) {
            Ok(c) => {
                load_child = Some(c);
                format!("running: {}", load::describe(kind, logical))
            }
            Err(e) => {
                let why = format!("{e:#}");
                eprintln!("segcap-bench: warning: synthetic load not running: {why}");
                notes.push(format!(
                    "The synthetic load ({kind}) was requested but did not start: {why}. Both phases recorded whatever was on screen."
                ));
                format!("requested ({kind}) but not running: {why}")
            }
        },
    };

    let mut sampler = Sampler::new(
        load_child.as_ref().map(|c| c.latest.clone()),
        opts.load == Load::Cpu,
    );
    std::thread::sleep(SETTLE);

    eprintln!(
        "segcap-bench: phase A, baseline without recording ({} s)",
        opts.seconds
    );
    let (base_secs, base) = collect_phase(&mut sampler, opts.seconds, interval, interrupted, None)?;

    eprintln!("segcap-bench: starting the recorder");
    let mut cfg = RecorderConfig::new(&data.path, journal.clone());
    cfg.fps = opts.fps;
    cfg.encoder_pref = opts.encoder;
    // The benchmark measures the configuration it was asked for.
    cfg.allow_heavy_software_encode = true;
    cfg.audio = opts.audio;
    cfg.input_events = opts.input_events;
    let handle = Recorder::start(cfg)
        .map_err(|e| RecorderFailure(format!("starting the recorder: {e:#}")))?;
    let session_id = handle.session_id();

    eprintln!("segcap-bench: phase B, recording ({} s)", opts.seconds);
    let first = handle.stats();
    let phase = collect_phase(
        &mut sampler,
        opts.seconds,
        interval,
        interrupted,
        Some(&handle),
    );
    let end = handle.stats();
    let summary = handle
        .stop()
        .map_err(|e| RecorderFailure(format!("stopping the recorder: {e:#}")))?;
    let (rec_secs, rec) = phase?;
    if let Some(e) = summary.error.as_ref().or(summary.stats.error.as_ref()) {
        return Err(RecorderFailure(e.clone()).into());
    }
    if summary.segments.is_empty() {
        return Err(RecorderFailure(format!("no segment was sealed in {rec_secs:.1} s")).into());
    }

    if load_child.as_mut().is_some_and(LoadChild::exited) {
        notes.push(
            "The synthetic load ended before the run did (its window was closed?). The two phases did not see the same workload; do not compare them."
                .to_string(),
        );
    }
    drop(load_child);

    let meta = match journal.session(session_id) {
        Ok(Some(row)) => Some(row.meta),
        Ok(None) => None,
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "reading the session from the journal failed");
            None
        }
    };
    let facts = SessionFacts {
        width: meta.as_ref().map(|m| m.width),
        height: meta.as_ref().map(|m| m.height),
        target_bitrate_bps: meta
            .as_ref()
            .map(|m| crate::geometry::default_bitrate(m.width, m.height, opts.fps)),
        files_bytes: summary
            .segments
            .iter()
            .map(|s| Some(file_len(&s.path)? + file_len(&s.events_path).unwrap_or(0)))
            .sum(),
        audio: summary.audio,
    };
    let recorder = RecorderReport::new(&first, &end, &summary.stats, rec_secs, opts.fps, facts);
    if recorder.hardware_encoder == Some(false) {
        notes.push(
            "A software encoder was used: encoding ran on the CPU. These numbers say nothing about a hardware (NVENC, Quick Sync, AMF) run."
                .to_string(),
        );
    }
    if opts.keep {
        notes.push(format!("Recording kept in {}", data.path.display()));
    }
    drop(journal);
    drop(data);

    let inputs = ReportInputs {
        started_at,
        settings: Settings {
            seconds: opts.seconds,
            fps: opts.fps,
            encoder_requested: opts.encoder,
            load: opts.load,
            interval_ms: opts.interval_ms,
            audio_requested: opts.audio,
            input_events: opts.input_events,
        },
        machine,
        load: LoadReport {
            requested: opts.load,
            status: load_status,
        },
        recorder,
        unavailable: unavailable_reasons(&sampler, opts.load),
        notes,
    };
    Ok(Report::build(inputs, (base_secs, &base), (rec_secs, &rec)))
}

fn unavailable_reasons(sampler: &Sampler, load: Load) -> BTreeMap<Metric, String> {
    let mut reasons = sampler.errors.clone();
    if load == Load::None {
        for m in [Metric::LoadUiFps, Metric::LoadCpuWork] {
            reasons.insert(
                m,
                "no synthetic load was requested (--load none)".to_string(),
            );
        }
    } else if load == Load::Ui {
        reasons.insert(
            Metric::LoadCpuWork,
            "no synthetic CPU work was requested (--load ui)".to_string(),
        );
    }
    reasons
}
