use super::*;

fn sample(pairs: &[(Metric, f64)]) -> Sample {
    let mut s = Sample::default();
    for &(m, v) in pairs {
        s.set(m, Some(v));
    }
    s
}

fn stats(encoded: u64, bytes: u64) -> RecorderStats {
    RecorderStats {
        frames_captured: encoded,
        frames_encoded: encoded,
        frames_dropped: encoded / 100,
        frames_duplicated: encoded / 10,
        video_bytes: bytes,
        ..Default::default()
    }
}

fn report(load: Load) -> Report {
    let base: Vec<Sample> = [10.0, 12.0, 14.0, 16.0]
        .iter()
        .map(|&cpu| {
            sample(&[
                (Metric::SystemCpu, cpu),
                (Metric::ProcessCpu, 0.1),
                (Metric::AvailableMemory, 8000.0),
                (Metric::ProcessWrite, 0.0),
                (Metric::LoadUiFps, 60.0),
            ])
        })
        .collect();
    let rec: Vec<Sample> = [20.0, 22.0, 24.0, 40.0]
        .iter()
        .map(|&cpu| {
            sample(&[
                (Metric::SystemCpu, cpu),
                (Metric::ProcessCpu, 6.1),
                (Metric::AvailableMemory, 7700.0),
                (Metric::ProcessWrite, 1.5),
                (Metric::LoadUiFps, 59.0),
                // Only present while recording: no delta may be shown.
                (Metric::GpuVideoEncode, 30.0),
            ])
        })
        .collect();
    let last = RecorderStats {
        encoder_name: Some("H264 Encoder MFT".into()),
        hardware_encoder: Some(false),
        capture_method: Some("wgc".into()),
        segments_sealed: 2,
        encode_latency: Some(LatencySummary {
            samples: 600,
            mean_ms: 4.0,
            p50_ms: 3.5,
            p95_ms: 7.5,
            p99_ms: 9.0,
            max_ms: 21.0,
            resolution_ms: 0.1,
        }),
        ..stats(630, 5_250_000)
    };
    let recorder = RecorderReport::new(
        &stats(30, 250_000),
        &stats(630, 5_250_000),
        &last,
        20.0,
        30,
        SessionFacts {
            width: Some(1024),
            height: Some(768),
            target_bitrate_bps: Some(4_000_000),
            files_bytes: Some(5_400_000),
            audio: false,
        },
    );
    let mut unavailable = BTreeMap::new();
    unavailable.insert(
        Metric::GpuBusiestEngine,
        "PdhAddEnglishCounterW failed | no counter".to_string(),
    );
    Report::build(
        ReportInputs {
            started_at: "2026-12-05T10:00:00Z".into(),
            settings: Settings {
                seconds: 20.0,
                fps: 30,
                encoder_requested: EncoderPreference::Software,
                load,
                interval_ms: 500,
                audio_requested: true,
                input_events: true,
            },
            machine: Machine {
                cpu_model: Some("Example CPU @ 3.00GHz".into()),
                logical_processors: Some(4),
                ram_mb: Some(16_384),
                gpus: vec!["Microsoft Basic Render Driver (software adapter)".into()],
                os: Some("Windows 10.0.20348".into()),
                display: Some(Display {
                    width: 1024,
                    height: 768,
                    refresh_hz: None,
                }),
            },
            load: LoadReport {
                requested: load,
                status: "running: test".into(),
            },
            recorder,
            unavailable,
            notes: vec!["A note".into()],
        },
        (2.0, &base),
        (2.0, &rec),
    )
}

#[test]
fn percentile_is_nearest_rank() {
    assert_eq!(percentile(&[], 50.0), None);
    assert_eq!(percentile(&[7.0], 95.0), Some(7.0));
    let v: Vec<f64> = (1..=20).map(f64::from).collect();
    assert_eq!(percentile(&v, 50.0), Some(10.0));
    assert_eq!(percentile(&v, 95.0), Some(19.0));
    assert_eq!(percentile(&v, 96.0), Some(20.0));
    assert_eq!(percentile(&v, 100.0), Some(20.0));
    assert_eq!(percentile(&v, 0.0), Some(1.0));
}

#[test]
fn metric_summary_ignores_order_and_non_finite_values() {
    assert_eq!(MetricSummary::of([]), None);
    assert_eq!(MetricSummary::of([f64::NAN]), None);
    let s = MetricSummary::of([4.0, 1.0, f64::INFINITY, 3.0, 2.0]).unwrap();
    assert_eq!(
        s,
        MetricSummary {
            samples: 4,
            mean: 2.5,
            min: 1.0,
            p50: 2.0,
            p95: 4.0,
            max: 4.0,
        }
    );
}

#[test]
fn sample_drops_missing_and_non_finite_values() {
    let mut s = Sample::default();
    s.set(Metric::SystemCpu, Some(5.0));
    s.set(Metric::Gpu3d, None);
    s.set(Metric::ProcessCpu, Some(f64::NAN));
    assert_eq!(s.get(Metric::SystemCpu), Some(5.0));
    assert_eq!(s.get(Metric::Gpu3d), None);
    assert_eq!(s.get(Metric::ProcessCpu), None);
    s.set(Metric::SystemCpu, None);
    assert_eq!(s.get(Metric::SystemCpu), None);
}

#[test]
fn phase_summary_keeps_unmeasured_metrics_empty() {
    let p = PhaseSummary::from_samples(
        1.0,
        &[
            sample(&[(Metric::SystemCpu, 10.0)]),
            sample(&[(Metric::SystemCpu, 30.0), (Metric::Gpu3d, 5.0)]),
        ],
    );
    assert_eq!(p.samples, 2);
    assert_eq!(p.metric(Metric::SystemCpu).unwrap().mean, 20.0);
    // One of two samples carried it: summarised over that one sample.
    assert_eq!(p.metric(Metric::Gpu3d).unwrap().samples, 1);
    assert!(p.metric(Metric::GpuVideoEncode).is_none());
    assert_eq!(p.metrics.len(), Metric::ALL.len());
    assert_eq!(p.metrics["gpu_video_encode_percent"], None);
}

#[test]
fn metric_keys_and_labels_are_unique() {
    let mut keys: Vec<_> = Metric::ALL.iter().map(|m| m.key()).collect();
    let mut labels: Vec<_> = Metric::ALL.iter().map(|m| m.label()).collect();
    keys.sort_unstable();
    keys.dedup();
    labels.sort_unstable();
    labels.dedup();
    assert_eq!(keys.len(), Metric::ALL.len());
    assert_eq!(labels.len(), Metric::ALL.len());
    assert!(Metric::ALL.iter().all(|m| !m.method().is_empty()));
}

#[test]
fn values_and_deltas_are_formatted_with_units() {
    assert_eq!(Metric::SystemCpu.format(12.345), "12.3 %");
    assert_eq!(Metric::AvailableMemory.format(8191.6), "8192 MB");
    assert_eq!(Metric::ProcessWrite.format(1.234), "1.23 MB/s");
    assert_eq!(Metric::SystemCpu.format_delta(6.04), "+6.0 %");
    assert_eq!(Metric::AvailableMemory.format_delta(-300.2), "-300 MB");
    assert_eq!(Metric::SystemCpu.format_delta(-0.01), "0.0 %");
    assert_eq!(Metric::SystemCpu.format_delta(0.0), "0.0 %");
}

#[test]
fn recorder_report_covers_the_sampled_window() {
    let r = report(Load::Ui).recorder;
    assert_eq!(r.frames_encoded, 600);
    assert_eq!(r.frames_dropped, 6);
    assert_eq!(r.frames_duplicated, 60);
    assert_eq!(r.fps_achieved, Some(30.0));
    assert_eq!(r.video_bytes, 5_000_000);
    assert_eq!(r.avg_video_bitrate_bps, Some(2_000_000.0));
    assert_eq!(r.segments_sealed, 2);
    let zero = RecorderReport::new(
        &stats(0, 0),
        &stats(0, 0),
        &stats(0, 0),
        0.0,
        30,
        SessionFacts::default(),
    );
    assert_eq!(zero.fps_achieved, None);
    assert_eq!(zero.avg_video_bitrate_bps, None);
    assert!(!zero.mostly_redacted());
}

#[test]
fn a_run_that_was_mostly_redacted_is_told_apart() {
    let window = |redacted_before: u64, redacted_after: u64| {
        let start = RecorderStats {
            frames_redacted: redacted_before,
            ..stats(100, 0)
        };
        let end = RecorderStats {
            frames_redacted: redacted_after,
            ..stats(700, 5_000_000)
        };
        RecorderReport::new(&start, &end, &end, 20.0, 30, SessionFacts::default())
    };
    // Only the sampled window counts: what was black before it is not
    // held against the run.
    let clean = window(100, 100);
    assert_eq!((clean.frames_encoded, clean.frames_redacted), (600, 0));
    assert!(!clean.mostly_redacted());
    // A few black frames while windows changed hands are reported and
    // do not spoil the run.
    let some = window(0, 40);
    assert_eq!(some.frames_redacted, 40);
    assert!(!some.mostly_redacted());
    assert!(!window(0, 300).mostly_redacted());
    // More black than screen: not a measurement of recording.
    let black = window(0, 301);
    assert!(black.mostly_redacted());
    assert!(window(0, 600).mostly_redacted());
    let why = mostly_redacted_message(&black);
    assert!(why.contains("301 of 600 frames"), "{why}");
    assert!(why.contains("no numbers are reported"), "{why}");
    // The count is in every form of the report.
    let mut r = report(Load::Ui);
    r.recorder.frames_redacted = 40;
    assert!(r.render_text().contains("Frames redacted"));
    assert!(r.render_markdown().contains("Frames redacted"));
    let json: serde_json::Value = serde_json::from_str(&r.to_json().unwrap()).unwrap();
    assert_eq!(json["recorder"]["frames_redacted"], 40);
}

#[test]
fn delta_needs_both_phases() {
    let r = report(Load::Ui);
    assert_eq!(r.delta["system_cpu_percent"], Some(13.5));
    assert_eq!(r.delta["available_memory_mb"], Some(-300.0));
    assert_eq!(r.delta["gpu_video_encode_percent"], None);
    assert_eq!(r.delta["gpu_3d_percent"], None);
    // The sampler's reason is used where there is one, a generic one otherwise.
    assert!(r.unavailable["gpu_busiest_engine_percent"].contains("PdhAddEnglishCounterW"));
    assert!(r.unavailable["gpu_video_encode_percent"].contains("at least one phase"));
    assert!(!r.unavailable.contains_key("system_cpu_percent"));
}

#[test]
fn text_report_shows_numbers_only_for_measured_metrics() {
    let text = report(Load::Ui).render_text();
    let row = |label: &str| {
        text.lines()
            .find(|l| l.starts_with(label))
            .unwrap_or_else(|| panic!("no row {label:?} in\n{text}"))
            .to_string()
    };
    let cpu: Vec<String> = row("System CPU")
        .split("  ")
        .filter(|c| !c.is_empty())
        .map(|c| c.trim().to_string())
        .collect();
    assert_eq!(
        cpu,
        [
            "System CPU",
            "13.0 %",
            "26.5 %",
            "+13.5 %",
            "40.0 %",
            "40.0 %"
        ]
    );
    let gpu = row("GPU, busiest engine");
    assert_eq!(gpu.matches("unavailable").count(), 5, "{gpu}");
    assert!(!gpu.contains('%'));
    // Measured in one phase only: values where measured, no delta.
    let enc = row("GPU, video encode engine");
    assert_eq!(enc.matches("unavailable").count(), 2, "{enc}");
    assert_eq!(enc.matches("30.0 %").count(), 3, "{enc}");
    assert!(row("Available memory").contains("-300 MB"));
    assert!(text.contains("Sampled every 500 ms: 4 baseline samples"));
    assert!(text.contains("Example CPU @ 3.00GHz"));
    assert!(text.contains("1024x768, refresh rate unavailable"));
    assert!(text.contains("H264 Encoder MFT (software)"));
    assert!(text.contains("30.00 fps (target 30)"));
    assert!(text.contains("3.5 / 7.5 / 21.0 ms (600 frames)"));
    assert!(text.contains("2.00 Mbit/s (default target 4.00 Mbit/s)"));
    assert!(text.contains("not recorded (no usable audio endpoint)"));
    assert!(text.contains("Not measured:"));
    assert!(text.contains("A note"));
    // Every line of the grid is as wide as the rule or narrower.
    let rule = text.lines().find(|l| l.starts_with("---")).unwrap().len();
    assert!(text
        .lines()
        .filter(|l| l.starts_with("GPU") || l.starts_with("System"))
        .all(|l| l.chars().count() <= rule));
}

#[test]
fn markdown_report_is_a_well_formed_table() {
    let md = report(Load::Ui).render_markdown();
    let table: Vec<&str> = md
        .lines()
        .skip_while(|l| !l.starts_with("| Metric |"))
        .take_while(|l| l.starts_with('|'))
        .collect();
    assert_eq!(table.len(), Metric::ALL.len() + 2);
    assert_eq!(table[1], "| --- | ---: | ---: | ---: | ---: | ---: |");
    for line in &table {
        // Unescaped pipes: 6 cells make 7.
        let pipes = line.replace("\\|", "").matches('|').count();
        assert_eq!(pipes, 7, "{line}");
    }
    assert!(table.contains(&"| System CPU | 13.0 % | 26.5 % | +13.5 % | 40.0 % | 40.0 % |"));
    assert!(md.contains("| CPU | Example CPU @ 3.00GHz |"));
    assert!(md.contains("| Logical processors | 4 |"));
    assert!(md.contains("| RAM | 16.0 GB |"));
    assert!(md.contains("| OS | Windows 10.0.20348 |"));
    assert!(md.contains("Sampled every 500 ms"));
    assert!(md.contains("### Method"));
    assert!(md.contains("GetSystemTimes"));
    // Reasons are escaped so they cannot break out of their context.
    assert!(md.contains("PdhAddEnglishCounterW failed \\| no counter"));
    assert!(md.contains("\\\\GPU Engine(\\*)\\\\Utilization Percentage"));
    assert!(!md.contains('\u{2014}') && !md.contains('\u{2013}'));
}

#[test]
fn json_report_uses_null_for_unmeasured_metrics() {
    let r = report(Load::Cpu);
    let v: serde_json::Value = serde_json::from_str(&r.to_json().unwrap()).unwrap();
    assert_eq!(v["schema_version"], 1);
    assert_eq!(v["settings"]["load"], "cpu");
    assert_eq!(v["settings"]["encoder_requested"], "software");
    assert_eq!(v["baseline"]["metrics"]["system_cpu_percent"]["mean"], 13.0);
    assert_eq!(v["recording"]["metrics"]["system_cpu_percent"]["p95"], 40.0);
    assert!(v["baseline"]["metrics"]["gpu_3d_percent"].is_null());
    assert!(v["delta"]["gpu_3d_percent"].is_null());
    assert_eq!(v["delta"]["system_cpu_percent"], 13.5);
    assert_eq!(v["recorder"]["encode_latency"]["p95_ms"], 7.5);
    assert_eq!(v["recorder"]["width"], 1024);
    assert_eq!(
        v["machine"]["display"]["refresh_hz"],
        serde_json::Value::Null
    );
    assert_eq!(v["methods"].as_array().unwrap().len(), Metric::ALL.len());
    assert!(v["unavailable"]["gpu_3d_percent"].is_string());
}

#[test]
fn load_parses_and_prints() {
    for l in [Load::None, Load::Ui, Load::Cpu] {
        assert_eq!(l.to_string().parse::<Load>().unwrap(), l);
    }
    assert_eq!("UI".parse::<Load>().unwrap(), Load::Ui);
    assert!("gpu".parse::<Load>().is_err());
}

#[cfg(not(windows))]
#[test]
fn run_reports_unsupported_platform() {
    let opts = BenchOptions {
        seconds: 1.0,
        fps: 30,
        encoder: EncoderPreference::Auto,
        load: Load::None,
        out: std::env::temp_dir(),
        keep: false,
        interval_ms: 500,
        audio: false,
        input_events: false,
    };
    let err = run(&opts, &AtomicBool::new(false)).unwrap_err();
    assert!(err.downcast_ref::<crate::UnsupportedPlatform>().is_some());
}
