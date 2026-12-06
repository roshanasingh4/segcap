//! A small load: simulated devices that each enrol and then upload a few
//! short sessions through the real API client (`segcap_uploader::ApiClient`)
//! at the same time, following the protocol in `docs/api.md` step by step
//! with every request timed.
//!
//! The segments are real: one session is recorded once from an H.264 (and
//! AAC) elementary stream with the product's segmenter, and every simulated
//! session uploads those same files under its own session id. The server
//! verifies each one in full (checksums, container, times).
//!
//! Any request that fails is an error of the run; nothing is retried. The
//! result is one JSON document (`--out`), judged by the driver.

use crate::emit;
use anyhow::Context;
use segcap_core::journal::Journal;
use segcap_core::model::{
    SegmentInfo, SessionId, SessionMeta, SessionState, VideoCodec, HNS_PER_SEC,
};
use segcap_core::segmenter::{Segmenter, SegmenterConfig};
use segcap_core::sim::{rfc3339_now, SimInput};
use segcap_uploader::client::Heartbeat;
use segcap_uploader::{enroll, ApiClient, DEFAULT_PART_SIZE};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(clap::Args)]
pub struct Args {
    /// Base URL of a server. Repeat for several instances behind the same
    /// database: devices are spread over them, and each device also moves
    /// to the next instance for every session.
    #[arg(long, required = true)]
    server: Vec<String>,
    /// Enrolment key of the server. Without it the key is read from the
    /// environment variable SEGCAP_E2E_ENROLL_KEY.
    #[arg(long)]
    enroll_key: Option<String>,
    /// Simulated devices. The server limits enrolment to a burst of 10
    /// per client address and instance: more than that needs
    /// `--forwarded-for`.
    #[arg(long, default_value_t = 8)]
    devices: u32,
    /// Enrol every device from an address of its own, as devices behind
    /// a load balancer are: the enrolment request carries
    /// `X-Forwarded-For: 10.77.x.y`, which the server reads only with
    /// `SEGCAP_TRUSTED_PROXY=true`. Every other request goes through the
    /// product's API client unchanged.
    #[arg(long)]
    forwarded_for: bool,
    /// Sessions per device, one after the other.
    #[arg(long, default_value_t = 2)]
    sessions: u32,
    /// Segments per session.
    #[arg(long, default_value_t = 5)]
    segments: u32,
    /// Length of a segment in seconds.
    #[arg(long, default_value_t = 2)]
    segment_secs: u32,
    /// Annex B H.264 stream the segments are cut from.
    #[arg(long)]
    h264: PathBuf,
    /// ADTS AAC stream, optional.
    #[arg(long)]
    aac: Option<PathBuf>,
    #[arg(long, default_value_t = 30)]
    fps: u32,
    /// Give up after this long.
    #[arg(long, default_value_t = 300)]
    timeout_secs: u64,
    /// Where the result is written (JSON).
    #[arg(long)]
    out: Option<PathBuf>,
}

struct Template {
    meta: SessionMeta,
    segments: Vec<TemplateSegment>,
}

struct TemplateSegment {
    info: SegmentInfo,
    video: Vec<u8>,
    events: Vec<u8>,
    events_sha256: String,
}

/// Record one session with the product's segmenter and keep its files in
/// memory.
fn record_template(a: &Args) -> anyhow::Result<Template> {
    let input = SimInput::load(&a.h264, a.aac.as_deref(), a.fps)?;
    let tmp = tempfile::tempdir()?;
    let journal = Journal::open(&tmp.path().join("journal.db"))?;
    let id = SessionId::new();
    let dir = tmp.path().join(id.to_string());
    let target = i64::from(a.segment_secs) * HNS_PER_SEC;
    let meta = SessionMeta {
        session_id: id,
        started_at: rfc3339_now(),
        device_name: "segcap-e2e-load".into(),
        os_version: std::env::consts::OS.into(),
        width: input.video.width,
        height: input.video.height,
        fps: a.fps,
        video_codec: VideoCodec::H264,
        encoder_name: "segcap-e2e (file replay)".into(),
        hardware_encoder: false,
        audio: input.audio.is_some(),
        input_events: true,
        segment_target_hns: target,
    };
    journal.create_session(&meta, &dir)?;
    let mut seg = Segmenter::new(
        SegmenterConfig {
            session_id: id,
            dir,
            segment_target: target,
            video: input.video.clone(),
            audio: input.audio.clone(),
        },
        journal.clone(),
    )?;
    let frames = u64::from(a.segments) * u64::from(a.segment_secs) * u64::from(a.fps);
    for s in input.samples(frames) {
        seg.push(s)?;
    }
    seg.finish()?;
    let mut segments = Vec::new();
    for row in journal.segments(id)? {
        let info = row.info.context("template segment was not sealed")?;
        let video = std::fs::read(&row.path)?;
        let events = std::fs::read(&row.events_path)?;
        let events_sha256 = hex::encode(Sha256::digest(&events));
        segments.push(TemplateSegment {
            info,
            video,
            events,
            events_sha256,
        });
    }
    anyhow::ensure!(
        segments.len() == a.segments as usize,
        "the input gave {} segments, not {}",
        segments.len(),
        a.segments
    );
    Ok(Template { meta, segments })
}

#[derive(Default)]
struct Recorder {
    /// Request kind to durations in milliseconds.
    timings: BTreeMap<&'static str, Vec<f64>>,
    errors: Vec<String>,
    segments_verified: u64,
    bytes_uploaded: u64,
}

type Shared = Arc<Mutex<Recorder>>;

fn note(shared: &Shared, kind: &'static str, since: Instant) {
    let ms = since.elapsed().as_secs_f64() * 1000.0;
    shared
        .lock()
        .expect("recorder lock")
        .timings
        .entry(kind)
        .or_default()
        .push(ms);
}

/// Run one request, time it, and turn a failure into an error of the run.
/// `POST /v1/devices` as `segcap_uploader::enroll` sends it, plus an
/// `X-Forwarded-For` header naming the device's own address.
async fn enroll_from(
    server: &str,
    enroll_key: &str,
    name: &str,
    from: &str,
) -> anyhow::Result<segcap_uploader::Enrollment> {
    #[derive(serde::Deserialize)]
    struct Answer {
        device_id: String,
        token: String,
    }
    let resp = reqwest::Client::new()
        .post(format!("{server}/v1/devices"))
        .bearer_auth(enroll_key)
        .header("X-Forwarded-For", from)
        .timeout(Duration::from_secs(30))
        .json(&json!({"name": name, "os_version": "segcap-e2e load"}))
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!(
            "server returned {status}: {}",
            body.chars().take(200).collect::<String>()
        );
    }
    // A success body holds a token: never copied into an error.
    anyhow::ensure!(status.as_u16() == 201, "expected 201 Created, got {status}");
    let a: Answer = resp.json().await.context("enrolment answer")?;
    Ok(segcap_uploader::Enrollment {
        device_id: a.device_id,
        token: a.token,
    })
}

async fn timed<T, E: std::fmt::Display>(
    shared: &Shared,
    kind: &'static str,
    what: impl std::fmt::Display,
    fut: impl std::future::Future<Output = Result<T, E>>,
) -> Option<T> {
    let t = Instant::now();
    match fut.await {
        Ok(v) => {
            note(shared, kind, t);
            Some(v)
        }
        Err(e) => {
            shared
                .lock()
                .expect("recorder lock")
                .errors
                .push(format!("{kind} ({what}): {e}"));
            None
        }
    }
}

async fn one_session(
    shared: &Shared,
    api: &ApiClient,
    template: &Template,
    label: &str,
) -> Option<()> {
    let sid = SessionId::new();
    let mut meta = template.meta.clone();
    meta.session_id = sid;
    meta.started_at = rfc3339_now();
    timed(
        shared,
        "register_session",
        label,
        api.register_session(&meta),
    )
    .await?;

    // Follows the watermark for the whole session with one long poll at a
    // time, as the uploader does, and notes for each segment how long it
    // took from the accepted upload to being final.
    let completed: Arc<Mutex<Vec<Option<Instant>>>> =
        Arc::new(Mutex::new(vec![None; template.segments.len()]));
    let total = template.segments.len() as u32;
    let watcher = {
        let (shared, api, completed) = (shared.clone(), api.clone(), completed.clone());
        let label = label.to_owned();
        tokio::spawn(async move {
            let mut through = 0u32;
            loop {
                let t = Instant::now();
                let w = match api
                    .session_watermark(sid, Some(through), Some(Duration::from_secs(20)), None)
                    .await
                {
                    Ok(Some(w)) => w,
                    Ok(None) => continue,
                    Err(e) => {
                        shared
                            .lock()
                            .expect("recorder lock")
                            .errors
                            .push(format!("watermark ({label}): {e}"));
                        return false;
                    }
                };
                if w.final_through > through {
                    let now = Instant::now();
                    let done = completed.lock().expect("completed lock").clone();
                    let mut r = shared.lock().expect("recorder lock");
                    for i in through..w.final_through {
                        if let Some(Some(at)) = done.get(i as usize) {
                            r.timings
                                .entry("verify_wait")
                                .or_default()
                                .push(now.duration_since(*at).as_secs_f64() * 1000.0);
                        }
                        r.segments_verified += 1;
                    }
                    if w.lost_in_prefix != 0 {
                        r.errors.push(format!(
                            "watermark ({label}): {} segments lost",
                            w.lost_in_prefix
                        ));
                    }
                    through = w.final_through;
                }
                if w.complete {
                    if w.final_through != total {
                        shared.lock().expect("recorder lock").errors.push(format!(
                            "watermark ({label}): complete at {} of {total}",
                            w.final_through
                        ));
                    }
                    return true;
                }
                // An answer without news may have come at once (a waiting
                // cap): never ask again in a tight loop.
                if t.elapsed() < Duration::from_millis(200) {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        })
    };

    for seg in &template.segments {
        let mut info = seg.info.clone();
        info.session_id = sid;
        let what = format!("{label} segment {}", info.index);
        let start = timed(
            shared,
            "start_upload",
            &what,
            api.start_upload(
                &info,
                seg.events.len() as u64,
                &seg.events_sha256,
                DEFAULT_PART_SIZE,
            ),
        )
        .await?;
        let mut parts = Vec::new();
        for p in &start.video_parts {
            let chunk = seg.video[p.offset as usize..(p.offset + p.size) as usize].to_vec();
            let etag = timed(
                shared,
                "put_part",
                &what,
                api.put_presigned_bytes(&p.url, chunk.into()),
            )
            .await?;
            parts.push((p.part_number, etag));
        }
        timed(
            shared,
            "put_events",
            &what,
            api.put_presigned_bytes(&start.events_url, seg.events.clone().into()),
        )
        .await?;
        let state = timed(
            shared,
            "complete_upload",
            &what,
            api.complete_upload(sid, info.index, &start.upload_id, &parts),
        )
        .await?;
        completed.lock().expect("completed lock")[info.index as usize] = Some(Instant::now());
        {
            let mut r = shared.lock().expect("recorder lock");
            r.bytes_uploaded += (seg.video.len() + seg.events.len()) as u64;
            if state != "uploaded" && state != "verified" {
                r.errors
                    .push(format!("complete_upload ({what}): state {state}"));
            }
        }
        timed(
            shared,
            "heartbeat",
            &what,
            api.heartbeat(&Heartbeat {
                session_id: Some(sid),
                last_sealed_index: Some(info.index),
                sealed_hns: Some(info.start_hns + info.duration_hns),
                ..Default::default()
            }),
        )
        .await?;
    }
    timed(
        shared,
        "set_session_state",
        label,
        api.set_session_state(sid, SessionState::Stopped, Some(total)),
    )
    .await?;
    match watcher.await {
        Ok(true) => Some(()),
        Ok(false) => None,
        Err(e) => {
            shared
                .lock()
                .expect("recorder lock")
                .errors
                .push(format!("watermark ({label}): task failed: {e}"));
            None
        }
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = (p * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

pub async fn run(a: Args) -> anyhow::Result<bool> {
    anyhow::ensure!(a.devices > 0 && a.sessions > 0 && a.segments > 0);
    let enroll_key = match a.enroll_key.clone() {
        Some(k) => k,
        None => std::env::var("SEGCAP_E2E_ENROLL_KEY")
            .context("no --enroll-key and no SEGCAP_E2E_ENROLL_KEY")?,
    };
    let template = Arc::new(record_template(&a)?);
    let segment_bytes: u64 = template
        .segments
        .iter()
        .map(|s| (s.video.len() + s.events.len()) as u64)
        .sum();
    let shared: Shared = Arc::default();
    let servers: Vec<String> = a
        .server
        .iter()
        .map(|s| s.trim_end_matches('/').to_owned())
        .collect();
    let started = Instant::now();
    let mut tasks = tokio::task::JoinSet::new();
    for d in 0..a.devices {
        let (shared, template, servers) = (shared.clone(), template.clone(), servers.clone());
        let enroll_key = enroll_key.clone();
        let sessions = a.sessions;
        let forwarded_for = a.forwarded_for;
        tasks.spawn(async move {
            let home = &servers[d as usize % servers.len()];
            let name = format!("load-device-{d}");
            let enrolled = if forwarded_for {
                let from = format!("10.77.{}.{}", d / 256, d % 256);
                timed(
                    &shared,
                    "enroll",
                    &name,
                    enroll_from(home, &enroll_key, &name, &from),
                )
                .await
            } else {
                timed(
                    &shared,
                    "enroll",
                    &name,
                    enroll(home, &enroll_key, &name, "segcap-e2e load"),
                )
                .await
            };
            let Some(e) = enrolled else {
                return;
            };
            for s in 0..sessions {
                // The next instance for every session: a device's token and
                // sessions must work on whichever instance answers.
                let server = &servers[(d + s) as usize % servers.len()];
                let api = ApiClient::new(server, &e.token);
                let label = format!("{name} session {s}");
                one_session(&shared, &api, &template, &label).await;
            }
        });
    }
    let all = async { while tasks.join_next().await.is_some() {} };
    let timed_out = tokio::time::timeout(Duration::from_secs(a.timeout_secs), all)
        .await
        .is_err();
    let wall = started.elapsed().as_secs_f64();

    let mut r = shared.lock().expect("recorder lock");
    if timed_out {
        r.errors
            .push(format!("not finished after {} s", a.timeout_secs));
    }
    let expected = u64::from(a.devices) * u64::from(a.sessions) * u64::from(a.segments);
    if r.segments_verified != expected && r.errors.is_empty() {
        let got = r.segments_verified;
        r.errors
            .push(format!("{got} segments became final, expected {expected}"));
    }
    let mut latency = serde_json::Map::new();
    for (kind, values) in r.timings.iter_mut() {
        values.sort_by(|a, b| a.total_cmp(b));
        latency.insert(
            (*kind).to_owned(),
            json!({
                "count": values.len(),
                "p50_ms": percentile(values, 0.50),
                "p95_ms": percentile(values, 0.95),
                "max_ms": percentile(values, 1.0),
            }),
        );
    }
    let report = json!({
        "event": "load_result",
        "servers": servers,
        "devices": a.devices,
        "sessions_per_device": a.sessions,
        "segments_per_session": a.segments,
        "segments_expected": expected,
        "segments_verified": r.segments_verified,
        "session_bytes": segment_bytes,
        "bytes_uploaded": r.bytes_uploaded,
        "wall_secs": wall,
        "segments_per_sec": if wall > 0.0 { r.segments_verified as f64 / wall } else { 0.0 },
        "errors": r.errors,
        "latency": latency,
    });
    if let Some(out) = &a.out {
        std::fs::write(out, serde_json::to_vec_pretty(&report)?)
            .with_context(|| format!("write {}", out.display()))?;
    }
    emit(report);
    Ok(r.errors.is_empty())
}
