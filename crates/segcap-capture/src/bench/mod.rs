//! Overhead benchmark behind `segcap-bench`: what does recording cost this
//! machine?
//!
//! Two phases of equal length are sampled at a fixed interval: a baseline
//! without the recorder, then the same samples while the recorder runs. The
//! report compares the two and adds the recorder's own counters.
//!
//! Everything in this file is platform-neutral (sample aggregation,
//! percentile math, the report model and its text, Markdown and JSON
//! renderings) and unit tested everywhere. The Windows samplers and the
//! benchmark run itself live in `win`; the synthetic workload in [`load`].
//!
//! One rule shapes the report: a metric that was not measured is never
//! given a number. It is reported as `unavailable`, with the reason.

pub mod gpu;
pub mod load;
#[cfg(windows)]
mod win;

use crate::latency::LatencySummary;
use crate::stats::RecorderStats;
use crate::EncoderPreference;
use anyhow::Result;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::AtomicBool;

/// Synthetic workload running during both phases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Load {
    /// Whatever is on screen (use this during a real editing session).
    #[default]
    None,
    /// A full-screen animated window, so the encoder sees real motion.
    Ui,
    /// The animated window plus worker threads at a fixed duty cycle.
    Cpu,
}

impl Load {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Ui => "ui",
            Self::Cpu => "cpu",
        }
    }
}

impl fmt::Display for Load {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Load {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "none" => Self::None,
            "ui" => Self::Ui,
            "cpu" => Self::Cpu,
            other => anyhow::bail!("unknown load {other:?} (expected none, ui or cpu)"),
        })
    }
}

/// What to run. Built by the `segcap-bench` command line.
#[derive(Debug, Clone)]
pub struct BenchOptions {
    /// Length of each of the two phases.
    pub seconds: f64,
    pub fps: u32,
    pub encoder: EncoderPreference,
    pub load: Load,
    /// Receives `bench.json`, `bench.md` and (temporarily) the recording.
    pub out: PathBuf,
    /// Keep the recorded segments instead of deleting them.
    pub keep: bool,
    pub interval_ms: u64,
    pub audio: bool,
    pub input_events: bool,
}

/// The recorder itself failed (as opposed to the benchmark around it).
/// `segcap-bench` maps this to its own exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecorderFailure(pub String);

impl fmt::Display for RecorderFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "recorder error: {}", self.0)
    }
}

impl std::error::Error for RecorderFailure {}

/// Run the benchmark. `interrupted` is polled between samples; setting it
/// aborts the run with an error after cleaning up.
pub fn run(opts: &BenchOptions, interrupted: &AtomicBool) -> Result<Report> {
    #[cfg(windows)]
    {
        win::run(opts, interrupted)
    }
    #[cfg(not(windows))]
    {
        let _ = (opts, interrupted);
        Err(crate::UnsupportedPlatform.into())
    }
}

/// One sampled quantity. The order here is the order of the report rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Metric {
    SystemCpu,
    ProcessCpu,
    AvailableMemory,
    ProcessWorkingSet,
    GpuBusiestEngine,
    Gpu3d,
    GpuVideoEncode,
    ProcessWrite,
    SystemDiskWrite,
    LoadUiFps,
    LoadCpuWork,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unit {
    Percent,
    Megabytes,
    MegabytesPerSec,
    FramesPerSec,
    MillionPerSec,
}

impl Unit {
    fn suffix(self) -> &'static str {
        match self {
            Self::Percent => "%",
            Self::Megabytes => "MB",
            Self::MegabytesPerSec => "MB/s",
            Self::FramesPerSec => "fps",
            Self::MillionPerSec => "M iter/s",
        }
    }
}

impl Metric {
    pub const ALL: [Metric; 11] = [
        Metric::SystemCpu,
        Metric::ProcessCpu,
        Metric::AvailableMemory,
        Metric::ProcessWorkingSet,
        Metric::GpuBusiestEngine,
        Metric::Gpu3d,
        Metric::GpuVideoEncode,
        Metric::ProcessWrite,
        Metric::SystemDiskWrite,
        Metric::LoadUiFps,
        Metric::LoadCpuWork,
    ];

    /// Stable key used in `bench.json`.
    pub fn key(self) -> &'static str {
        match self {
            Self::SystemCpu => "system_cpu_percent",
            Self::ProcessCpu => "process_cpu_percent",
            Self::AvailableMemory => "available_memory_mb",
            Self::ProcessWorkingSet => "process_working_set_mb",
            Self::GpuBusiestEngine => "gpu_busiest_engine_percent",
            Self::Gpu3d => "gpu_3d_percent",
            Self::GpuVideoEncode => "gpu_video_encode_percent",
            Self::ProcessWrite => "process_write_mb_per_sec",
            Self::SystemDiskWrite => "system_disk_write_mb_per_sec",
            Self::LoadUiFps => "load_ui_fps",
            Self::LoadCpuWork => "load_cpu_work_m_iter_per_sec",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::SystemCpu => "System CPU",
            Self::ProcessCpu => "segcap-bench process CPU",
            Self::AvailableMemory => "Available memory",
            Self::ProcessWorkingSet => "segcap-bench working set",
            Self::GpuBusiestEngine => "GPU, busiest engine",
            Self::Gpu3d => "GPU, 3D engine",
            Self::GpuVideoEncode => "GPU, video encode engine",
            Self::ProcessWrite => "segcap-bench writes",
            Self::SystemDiskWrite => "System disk writes",
            Self::LoadUiFps => "Synthetic UI frame rate",
            Self::LoadCpuWork => "Synthetic CPU work rate",
        }
    }

    fn unit(self) -> Unit {
        match self {
            Self::SystemCpu
            | Self::ProcessCpu
            | Self::GpuBusiestEngine
            | Self::Gpu3d
            | Self::GpuVideoEncode => Unit::Percent,
            Self::AvailableMemory | Self::ProcessWorkingSet => Unit::Megabytes,
            Self::ProcessWrite | Self::SystemDiskWrite => Unit::MegabytesPerSec,
            Self::LoadUiFps => Unit::FramesPerSec,
            Self::LoadCpuWork => Unit::MillionPerSec,
        }
    }

    /// How the number is obtained, printed in the report.
    pub fn method(self) -> &'static str {
        match self {
            Self::SystemCpu => "GetSystemTimes: 100 * (1 - idle / (kernel + user)) over each interval, all logical processors",
            Self::ProcessCpu => "GetProcessTimes of the segcap-bench process (kernel + user) over each interval, as a share of all logical processors. The recorder runs inside this process and the synthetic load does not, so the delta is the recorder's CPU cost and the baseline is the cost of the sampler itself",
            Self::AvailableMemory => "GlobalMemoryStatusEx ullAvailPhys at each sample",
            Self::ProcessWorkingSet => "K32GetProcessMemoryInfo WorkingSetSize of the segcap-bench process at each sample",
            Self::GpuBusiestEngine => "PDH \\GPU Engine(*)\\Utilization Percentage, summed over processes per engine, maximum over all engines of all adapters (the same idea as Task Manager's GPU figure)",
            Self::Gpu3d => "same counter, engines of type 3D only",
            Self::GpuVideoEncode => "same counter, engines of type VideoEncode only (where drivers normally account NVENC, Quick Sync and AMF encoding)",
            Self::ProcessWrite => "GetProcessIoCounters WriteTransferCount of the segcap-bench process over each interval (all bytes it wrote: segments, event logs, journal)",
            Self::SystemDiskWrite => "PDH \\PhysicalDisk(_Total)\\Disk Write Bytes/sec, all processes and all disks",
            Self::LoadUiFps => "frames presented by the synthetic animated window (it runs in a child process and reports a counter), over each interval. A drop while recording means the recorder is slowing a foreground application",
            Self::LoadCpuWork => "loop iterations completed by the synthetic worker threads (child process, fixed duty cycle), over each interval. A drop while recording means the recorder is taking CPU time from a background job",
        }
    }

    fn format(self, v: f64) -> String {
        let digits = match self.unit() {
            Unit::Megabytes => 0,
            Unit::Percent | Unit::FramesPerSec => 1,
            Unit::MegabytesPerSec | Unit::MillionPerSec => 2,
        };
        format!("{v:.digits$} {}", self.unit().suffix())
    }

    fn format_delta(self, v: f64) -> String {
        let s = self.format(v.abs());
        // Do not print a signed zero such as "-0.0 %".
        if s.chars().filter(char::is_ascii_digit).all(|c| c == '0') {
            s
        } else if v < 0.0 {
            format!("-{s}")
        } else {
            format!("+{s}")
        }
    }
}

/// One reading of every metric; `None` where a metric could not be read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Sample {
    values: BTreeMap<Metric, f64>,
}

impl Sample {
    pub fn set(&mut self, m: Metric, v: Option<f64>) {
        match v {
            Some(v) if v.is_finite() => {
                self.values.insert(m, v);
            }
            _ => {
                self.values.remove(&m);
            }
        }
    }

    pub fn get(&self, m: Metric) -> Option<f64> {
        self.values.get(&m).copied()
    }
}

/// Nearest-rank percentile of an ascending slice. `None` when empty.
pub fn percentile(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    Some(sorted[rank.clamp(1, sorted.len()) - 1])
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct MetricSummary {
    /// Samples that carried this metric.
    pub samples: usize,
    pub mean: f64,
    pub min: f64,
    pub p50: f64,
    pub p95: f64,
    pub max: f64,
}

impl MetricSummary {
    pub fn of(values: impl IntoIterator<Item = f64>) -> Option<Self> {
        let mut v: Vec<f64> = values.into_iter().filter(|x| x.is_finite()).collect();
        v.sort_by(f64::total_cmp);
        Some(Self {
            samples: v.len(),
            mean: v.iter().sum::<f64>() / v.len() as f64,
            min: *v.first()?,
            p50: percentile(&v, 50.0)?,
            p95: percentile(&v, 95.0)?,
            max: *v.last()?,
        })
    }
}

/// Aggregated samples of one phase. A metric maps to `null` in JSON when no
/// sample carried it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PhaseSummary {
    pub duration_secs: f64,
    pub samples: usize,
    pub metrics: BTreeMap<&'static str, Option<MetricSummary>>,
}

impl PhaseSummary {
    pub fn from_samples(duration_secs: f64, samples: &[Sample]) -> Self {
        let metrics = Metric::ALL
            .iter()
            .map(|&m| {
                (
                    m.key(),
                    MetricSummary::of(samples.iter().filter_map(|s| s.get(m))),
                )
            })
            .collect();
        Self {
            duration_secs,
            samples: samples.len(),
            metrics,
        }
    }

    pub fn metric(&self, m: Metric) -> Option<&MetricSummary> {
        self.metrics.get(m.key()).and_then(Option::as_ref)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Display {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: Option<u32>,
}

/// Facts about the machine. `None` (or an empty list) means the fact could
/// not be read, and the report says so.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Machine {
    pub cpu_model: Option<String>,
    pub logical_processors: Option<u32>,
    pub ram_mb: Option<u64>,
    pub gpus: Vec<String>,
    pub os: Option<String>,
    /// The primary display.
    pub display: Option<Display>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Settings {
    pub seconds: f64,
    pub fps: u32,
    pub encoder_requested: EncoderPreference,
    pub load: Load,
    pub interval_ms: u64,
    pub audio_requested: bool,
    pub input_events: bool,
}

/// Recorder counters. Frame and byte counts cover the sampled window only
/// (`window_secs`); `segments_sealed` and `files_bytes` are final values
/// after the recorder stopped.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RecorderReport {
    pub capture_method: Option<String>,
    pub encoder_name: Option<String>,
    pub hardware_encoder: Option<bool>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps_target: u32,
    pub window_secs: f64,
    pub frames_captured: u64,
    pub frames_encoded: u64,
    pub frames_dropped: u64,
    pub frames_duplicated: u64,
    /// Frames encoded black because the window in front was not to be
    /// recorded, or could not be named (see `docs/privacy.md`).
    pub frames_redacted: u64,
    pub slots_skipped: u64,
    pub fps_achieved: Option<f64>,
    pub encode_latency: Option<LatencySummary>,
    pub video_bytes: u64,
    pub avg_video_bitrate_bps: Option<f64>,
    pub target_bitrate_bps: Option<u32>,
    pub segments_sealed: u64,
    pub files_bytes: Option<u64>,
    pub audio: bool,
    pub device_recoveries: u32,
}

/// Facts about the session that the live counters do not carry.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionFacts {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub target_bitrate_bps: Option<u32>,
    pub files_bytes: Option<u64>,
    pub audio: bool,
}

impl RecorderReport {
    /// `start` and `end` are the counters at the two edges of the sampled
    /// window, `last` the counters after the recorder stopped.
    pub fn new(
        start: &RecorderStats,
        end: &RecorderStats,
        last: &RecorderStats,
        window_secs: f64,
        fps_target: u32,
        facts: SessionFacts,
    ) -> Self {
        let frames_encoded = end.frames_encoded.saturating_sub(start.frames_encoded);
        let video_bytes = end.video_bytes.saturating_sub(start.video_bytes);
        let per_sec = |n: f64| (window_secs > 0.0).then(|| n / window_secs);
        Self {
            capture_method: last.capture_method.clone(),
            encoder_name: last.encoder_name.clone(),
            hardware_encoder: last.hardware_encoder,
            width: facts.width,
            height: facts.height,
            fps_target,
            window_secs,
            frames_captured: end.frames_captured.saturating_sub(start.frames_captured),
            frames_encoded,
            frames_dropped: end.frames_dropped.saturating_sub(start.frames_dropped),
            frames_duplicated: end
                .frames_duplicated
                .saturating_sub(start.frames_duplicated),
            frames_redacted: end.frames_redacted.saturating_sub(start.frames_redacted),
            slots_skipped: end.slots_skipped.saturating_sub(start.slots_skipped),
            fps_achieved: per_sec(frames_encoded as f64),
            encode_latency: last.encode_latency,
            video_bytes,
            avg_video_bitrate_bps: per_sec(video_bytes as f64 * 8.0),
            target_bitrate_bps: facts.target_bitrate_bps,
            segments_sealed: last.segments_sealed,
            files_bytes: facts.files_bytes,
            audio: facts.audio,
            device_recoveries: last.device_recoveries,
        }
    }
}

impl RecorderReport {
    /// More than half of the encoded frames were black frames of a
    /// redaction. Such a run did not measure recording the screen: a
    /// black frame costs next to nothing to convert and encode, so its
    /// numbers would flatter the recorder.
    pub fn mostly_redacted(&self) -> bool {
        self.frames_redacted.saturating_mul(2) > self.frames_encoded
    }
}

/// Why a run that was mostly redacted is not reported, for the person who
/// ran it.
pub fn mostly_redacted_message(r: &RecorderReport) -> String {
    format!(
        "{} of {} frames were black because the window in front was not recorded (it is on the list of programs that are never recorded, or no window that could be named was in front). Encoding black frames is not what recording costs, so no numbers are reported. Run the benchmark with an ordinary window in front.",
        r.frames_redacted, r.frames_encoded
    )
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LoadReport {
    pub requested: Load,
    /// "not requested", "running: ..." or the reason it did not run.
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MethodNote {
    pub metric: &'static str,
    pub label: &'static str,
    pub unit: &'static str,
    pub method: &'static str,
}

/// The complete result; serialises to `bench.json`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    pub schema_version: u32,
    pub tool: String,
    pub started_at: String,
    pub settings: Settings,
    pub machine: Machine,
    pub load: LoadReport,
    pub baseline: PhaseSummary,
    pub recording: PhaseSummary,
    /// Recording mean minus baseline mean; `null` unless both were measured.
    pub delta: BTreeMap<&'static str, Option<f64>>,
    pub recorder: RecorderReport,
    /// Metric key to the reason it has no numbers.
    pub unavailable: BTreeMap<&'static str, String>,
    pub methods: Vec<MethodNote>,
    pub notes: Vec<String>,
}

pub const SCHEMA_VERSION: u32 = 1;

/// Everything `Report::build` needs besides the samples.
#[derive(Debug, Clone)]
pub struct ReportInputs {
    pub started_at: String,
    pub settings: Settings,
    pub machine: Machine,
    pub load: LoadReport,
    pub recorder: RecorderReport,
    /// Reasons collected by the samplers for metrics they could not read.
    pub unavailable: BTreeMap<Metric, String>,
    pub notes: Vec<String>,
}

impl Report {
    pub fn build(
        inputs: ReportInputs,
        baseline: (f64, &[Sample]),
        recording: (f64, &[Sample]),
    ) -> Self {
        let baseline = PhaseSummary::from_samples(baseline.0, baseline.1);
        let recording = PhaseSummary::from_samples(recording.0, recording.1);
        let mut delta = BTreeMap::new();
        let mut unavailable = BTreeMap::new();
        for m in Metric::ALL {
            let pair = (baseline.metric(m), recording.metric(m));
            delta.insert(
                m.key(),
                match pair {
                    (Some(b), Some(r)) => Some(r.mean - b.mean),
                    _ => None,
                },
            );
            if pair.0.is_none() || pair.1.is_none() {
                let reason = inputs.unavailable.get(&m).cloned().unwrap_or_else(|| {
                    "no sample carried this metric in at least one phase".to_string()
                });
                unavailable.insert(m.key(), reason);
            }
        }
        Self {
            schema_version: SCHEMA_VERSION,
            tool: format!("segcap-bench {}", env!("CARGO_PKG_VERSION")),
            started_at: inputs.started_at,
            settings: inputs.settings,
            machine: inputs.machine,
            load: inputs.load,
            baseline,
            recording,
            delta,
            recorder: inputs.recorder,
            unavailable,
            methods: Metric::ALL
                .iter()
                .map(|m| MethodNote {
                    metric: m.key(),
                    label: m.label(),
                    unit: m.unit().suffix(),
                    method: m.method(),
                })
                .collect(),
            notes: inputs.notes,
        }
    }

    /// Header plus one row per metric: label, baseline mean, recording mean,
    /// delta of the means, recording p95, recording max.
    fn comparison_rows(&self) -> Vec<[String; 6]> {
        const NA: &str = "unavailable";
        let mut rows = vec![[
            "Metric".to_string(),
            "Baseline (mean)".to_string(),
            "Recording (mean)".to_string(),
            "Delta".to_string(),
            "Recording p95".to_string(),
            "Recording max".to_string(),
        ]];
        for m in Metric::ALL {
            let cell = |v: Option<f64>| v.map_or_else(|| NA.to_string(), |v| m.format(v));
            let (b, r) = (self.baseline.metric(m), self.recording.metric(m));
            rows.push([
                m.label().to_string(),
                cell(b.map(|s| s.mean)),
                cell(r.map(|s| s.mean)),
                self.delta
                    .get(m.key())
                    .copied()
                    .flatten()
                    .map_or_else(|| NA.to_string(), |d| m.format_delta(d)),
                cell(r.map(|s| s.p95)),
                cell(r.map(|s| s.max)),
            ]);
        }
        rows
    }

    /// (label, value) lines describing what the recorder did.
    fn recorder_rows(&self) -> Vec<(&'static str, String)> {
        const NA: &str = "unavailable";
        let r = &self.recorder;
        let text = |v: &Option<String>| v.clone().unwrap_or_else(|| NA.to_string());
        let mbps = |bps: f64| format!("{:.2} Mbit/s", bps / 1e6);
        let mut rows = vec![
            ("Capture method", text(&r.capture_method)),
            (
                "Encoder",
                match (&r.encoder_name, r.hardware_encoder) {
                    (Some(n), Some(true)) => format!("{n} (hardware)"),
                    (Some(n), Some(false)) => format!("{n} (software)"),
                    (Some(n), None) => n.clone(),
                    (None, _) => NA.to_string(),
                },
            ),
            (
                "Resolution",
                match (r.width, r.height) {
                    (Some(w), Some(h)) => format!("{w}x{h}"),
                    _ => NA.to_string(),
                },
            ),
            (
                "Frame rate achieved",
                match r.fps_achieved {
                    Some(f) => format!("{f:.2} fps (target {})", r.fps_target),
                    None => NA.to_string(),
                },
            ),
            ("Frames captured", r.frames_captured.to_string()),
            ("Frames encoded", r.frames_encoded.to_string()),
            (
                "Frames dropped (newer frame arrived in the same slot)",
                r.frames_dropped.to_string(),
            ),
            (
                "Frames duplicated (screen did not change)",
                r.frames_duplicated.to_string(),
            ),
            (
                "Frames redacted (black: the window in front was not recorded)",
                r.frames_redacted.to_string(),
            ),
            (
                "Slots skipped (pipeline fell behind)",
                r.slots_skipped.to_string(),
            ),
            (
                "Encode latency p50 / p95 / max",
                match &r.encode_latency {
                    Some(l) => format!(
                        "{:.1} / {:.1} / {:.1} ms ({} frames)",
                        l.p50_ms, l.p95_ms, l.max_ms, l.samples
                    ),
                    None => format!("{NA} (no encoder output could be matched to its input)"),
                },
            ),
            (
                "Encoded video",
                format!("{:.2} MB", r.video_bytes as f64 / 1e6),
            ),
            (
                "Average video bitrate",
                match (r.avg_video_bitrate_bps, r.target_bitrate_bps) {
                    (Some(a), Some(t)) => {
                        format!("{} (default target {})", mbps(a), mbps(t as f64))
                    }
                    (Some(a), None) => mbps(a),
                    (None, _) => NA.to_string(),
                },
            ),
            ("Segments sealed", r.segments_sealed.to_string()),
            (
                "Bytes written to segment files",
                match r.files_bytes {
                    Some(b) => format!("{:.2} MB", b as f64 / 1e6),
                    None => NA.to_string(),
                },
            ),
            (
                "Audio track",
                if r.audio {
                    "recorded".to_string()
                } else if self.settings.audio_requested {
                    "not recorded (no usable audio endpoint)".to_string()
                } else {
                    "not requested".to_string()
                },
            ),
            (
                "Input event log",
                if self.settings.input_events {
                    "on".to_string()
                } else {
                    "off".to_string()
                },
            ),
        ];
        if r.device_recoveries > 0 {
            rows.push(("GPU device recoveries", r.device_recoveries.to_string()));
        }
        rows
    }

    fn machine_rows(&self) -> Vec<(&'static str, String)> {
        const NA: &str = "unavailable";
        let m = &self.machine;
        vec![
            ("CPU", m.cpu_model.clone().unwrap_or_else(|| NA.to_string())),
            (
                "Logical processors",
                m.logical_processors
                    .map_or_else(|| NA.to_string(), |n| n.to_string()),
            ),
            (
                "RAM",
                m.ram_mb.map_or_else(
                    || NA.to_string(),
                    |n| format!("{:.1} GB", n as f64 / 1024.0),
                ),
            ),
            (
                "GPU",
                if m.gpus.is_empty() {
                    NA.to_string()
                } else {
                    m.gpus.join("; ")
                },
            ),
            ("OS", m.os.clone().unwrap_or_else(|| NA.to_string())),
            (
                "Primary display",
                match &m.display {
                    Some(d) => match d.refresh_hz {
                        Some(hz) => format!("{}x{} at {hz} Hz", d.width, d.height),
                        None => format!("{}x{}, refresh rate {NA}", d.width, d.height),
                    },
                    None => NA.to_string(),
                },
            ),
        ]
    }

    fn settings_line(&self) -> String {
        let s = &self.settings;
        format!(
            "{} s per phase, {} fps, encoder {}, load {}",
            s.seconds,
            s.fps,
            encoder_str(s.encoder_requested),
            s.load
        )
    }

    fn sampling_line(&self) -> String {
        format!(
            "Sampled every {} ms: {} baseline samples over {:.1} s, then {} samples over {:.1} s while recording. \
             Mean, p95 and max are taken over those samples; delta is recording mean minus baseline mean.",
            self.settings.interval_ms,
            self.baseline.samples,
            self.baseline.duration_secs,
            self.recording.samples,
            self.recording.duration_secs,
        )
    }

    /// Plain-text report for a terminal.
    pub fn render_text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "segcap overhead benchmark ({})", self.started_at);
        let _ = writeln!(out, "Settings: {}", self.settings_line());
        let _ = writeln!(out, "Synthetic load: {}", self.load.status);
        out.push('\n');
        out.push_str(&pairs_text(&self.machine_rows()));
        out.push('\n');
        out.push_str(&grid_text(&self.comparison_rows()));
        out.push('\n');
        out.push_str(&pairs_text(&self.recorder_rows()));
        out.push('\n');
        let _ = writeln!(out, "{}", self.sampling_line());
        if !self.unavailable.is_empty() {
            let _ = writeln!(out, "\nNot measured:");
            for m in Metric::ALL {
                if let Some(why) = self.unavailable.get(m.key()) {
                    let _ = writeln!(out, "  {}: {why}", m.label());
                }
            }
        }
        if !self.notes.is_empty() {
            let _ = writeln!(out, "\nNotes:");
            for n in &self.notes {
                let _ = writeln!(out, "  {n}");
            }
        }
        out
    }

    /// Markdown report (`bench.md`), self-contained enough to paste into a
    /// README or a pull request.
    pub fn render_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "## segcap overhead benchmark\n");
        let _ = writeln!(
            out,
            "Run at {} with `{}`. Settings: {}. Synthetic load: {}.\n",
            self.started_at,
            self.tool,
            self.settings_line(),
            md(&self.load.status)
        );
        let _ = writeln!(out, "### Machine\n");
        out.push_str(&pairs_markdown(("Fact", "Value"), &self.machine_rows()));
        let _ = writeln!(out, "\n### Baseline vs recording\n");
        let rows = self.comparison_rows();
        for (i, row) in rows.iter().enumerate() {
            let cells: Vec<String> = row.iter().map(|c| md(c)).collect();
            let _ = writeln!(out, "| {} |", cells.join(" | "));
            if i == 0 {
                let _ = writeln!(out, "| --- | ---: | ---: | ---: | ---: | ---: |");
            }
        }
        let _ = writeln!(out, "\n{}", self.sampling_line());
        let _ = writeln!(out, "\n### Recorder\n");
        out.push_str(&pairs_markdown(("Counter", "Value"), &self.recorder_rows()));
        let _ = writeln!(
            out,
            "\nFrame and byte counts cover the {:.1} s sampled window. Segment counts and file sizes are final values after the recorder stopped. Encode latency is the time from handing a frame to the encoder until its access unit came out, over the whole recording, with percentiles quantised to {} ms.",
            self.recorder.window_secs,
            self.recorder
                .encode_latency
                .map_or(crate::latency::BUCKET_MICROS as f64 / 1000.0, |l| l.resolution_ms),
        );
        if !self.unavailable.is_empty() {
            let _ = writeln!(out, "\n### Not measured\n");
            for m in Metric::ALL {
                if let Some(why) = self.unavailable.get(m.key()) {
                    let _ = writeln!(out, "- {}: {}", m.label(), md(why));
                }
            }
        }
        let _ = writeln!(out, "\n### Method\n");
        for m in Metric::ALL {
            let _ = writeln!(out, "- {}: {}", m.label(), md(m.method()));
        }
        if !self.notes.is_empty() {
            let _ = writeln!(out, "\n### Notes\n");
            for n in &self.notes {
                let _ = writeln!(out, "- {}", md(n));
            }
        }
        out
    }

    pub fn to_json(&self) -> Result<String> {
        Ok(serde_json::to_string_pretty(self)?)
    }
}

fn encoder_str(e: EncoderPreference) -> &'static str {
    match e {
        EncoderPreference::Auto => "auto",
        EncoderPreference::Hardware => "hw",
        EncoderPreference::Software => "sw",
    }
}

/// Escape the characters that would break a Markdown table cell.
fn md(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace('*', "\\*")
        .replace(['\r', '\n'], " ")
}

fn pairs_markdown(header: (&str, &str), rows: &[(&'static str, String)]) -> String {
    let mut out = format!("| {} | {} |\n| --- | --- |\n", header.0, header.1);
    for (k, v) in rows {
        let _ = writeln!(out, "| {} | {} |", md(k), md(v));
    }
    out
}

fn pairs_text(rows: &[(&'static str, String)]) -> String {
    let w = rows
        .iter()
        .map(|(k, _)| k.chars().count())
        .max()
        .unwrap_or(0);
    let mut out = String::new();
    for (k, v) in rows {
        let _ = writeln!(out, "{k:<w$}  {v}");
    }
    out
}

/// Fixed-width table: first column left aligned, the rest right aligned,
/// with a rule under the header row.
fn grid_text(rows: &[[String; 6]]) -> String {
    let mut widths = [0usize; 6];
    for row in rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().count());
        }
    }
    let mut out = String::new();
    for (i, row) in rows.iter().enumerate() {
        let mut line = String::new();
        for (j, (cell, &w)) in row.iter().zip(&widths).enumerate() {
            if j == 0 {
                let _ = write!(line, "{cell:<w$}");
            } else {
                let _ = write!(line, "  {cell:>w$}");
            }
        }
        let _ = writeln!(out, "{}", line.trim_end());
        if i == 0 {
            let total = widths.iter().sum::<usize>() + 2 * (widths.len() - 1);
            let _ = writeln!(out, "{}", "-".repeat(total));
        }
    }
    out
}

#[cfg(test)]
mod tests;
