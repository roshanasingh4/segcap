//! Segment verification: the step that turns `uploaded` into `verified`
//! or `failed`.
//!
//! 1. `HeadObject`: stored size must equal `info.size_bytes`.
//! 2. Stream the object to a temp file, hashing as it goes: SHA-256 must
//!    equal `info.sha256`.
//! 3. Same size and SHA-256 checks for the events file.
//! 4. Probe the fMP4 (pluggable [`SegmentProber`]): every byte must belong
//!    to the init section or a complete fragment, fragment ranges must tile
//!    the file, and probed start/duration must match `info` within one
//!    90 kHz tick.
//! 5. Record init length, fragment ranges and probe facts for the playlist.
//!
//! A definite verdict (mismatch, malformed file) is final. Infrastructure
//! errors (storage or database unavailable) are returned as `Err` so the job
//! queue retries with backoff.

use crate::storage::{events_key, segment_key};
use crate::AppState;
use anyhow::Context;
use segcap_core::fmp4::ProbeReport;
use segcap_core::model::{SegmentIndex, SegmentInfo, SessionId};
use sha2::{Digest, Sha256};
use std::path::Path;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

/// One 90 kHz tick in HNS, rounded up. Probe times are converted from
/// ticks, so they are compared with the client's values using this slack.
pub const TIME_TOLERANCE_HNS: i64 = 112;

/// Inspects a segment file on local disk. Synchronous: called on a blocking
/// thread.
pub trait SegmentProber: Send + Sync + 'static {
    fn probe(&self, path: &Path) -> anyhow::Result<ProbeReport>;
}

/// Production prober: the same parser the recorder uses for crash salvage.
pub struct CoreProber;

impl SegmentProber for CoreProber {
    fn probe(&self, path: &Path) -> anyhow::Result<ProbeReport> {
        segcap_core::fmp4::probe(path)
    }
}

/// The server's own box scanner (see [`crate::mp4scan`]). Used in tests and
/// usable as an independent second opinion.
pub struct ScanProber;

impl SegmentProber for ScanProber {
    fn probe(&self, path: &Path) -> anyhow::Result<ProbeReport> {
        let mut f = std::fs::File::open(path)?;
        Ok(crate::mp4scan::scan(&mut f)?.into_probe_report())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Verified,
    Failed(String),
    /// Nothing to do: the segment is not in `uploaded` (already verified,
    /// re-uploaded, reported lost, ...).
    Skipped,
}

#[derive(sqlx::FromRow)]
struct Row {
    state: String,
    info: Option<sqlx::types::Json<SegmentInfo>>,
    events_size: Option<i64>,
    events_sha256: Option<String>,
}

/// Verify one segment and record the verdict. `Err` means "try again later".
pub async fn verify_segment(
    state: &AppState,
    session: Uuid,
    index: SegmentIndex,
) -> anyhow::Result<Verdict> {
    let row: Option<Row> = sqlx::query_as(
        "SELECT state, info, events_size, events_sha256
           FROM segments WHERE session_id = $1 AND idx = $2",
    )
    .bind(session)
    .bind(index as i32)
    .fetch_optional(&state.db)
    .await?;
    let Some(row) = row else {
        return Ok(Verdict::Skipped);
    };
    if row.state != "uploaded" {
        return Ok(Verdict::Skipped);
    }
    let info = row.info.context("uploaded segment without info")?.0;
    let events = EventsExpect {
        size: row.events_size.unwrap_or(0).max(0) as u64,
        sha256: row.events_sha256.unwrap_or_default(),
    };

    let checked = check(state, SessionId(session), index, &info, &events).await?;
    let verdict = match checked {
        Ok(report) => {
            let probe_json = serde_json::json!({
                "width": report.width,
                "height": report.height,
                "has_audio": report.has_audio,
                "video_samples": report.video_samples,
                "audio_samples": report.audio_samples,
                "fragments": report.fragments,
                "start_hns": report.start_hns,
            });
            sqlx::query(
                "UPDATE segments
                    SET state = 'verified', init_len = $3, fragments = $4,
                        duration_hns = $5, probe = $6, error = NULL,
                        verified_at = now(), updated_at = now()
                  WHERE session_id = $1 AND idx = $2 AND state = 'uploaded'",
            )
            .bind(session)
            .bind(index as i32)
            .bind(report.init_len as i64)
            .bind(sqlx::types::Json(&report.fragment_ranges))
            .bind(report.duration_hns)
            .bind(probe_json)
            .execute(&state.db)
            .await?;
            tracing::info!(%session, index, "segment verified");
            Verdict::Verified
        }
        Err(reason) => {
            mark_failed(state, session, index, &reason).await?;
            tracing::warn!(%session, index, %reason, "segment failed verification");
            Verdict::Failed(reason)
        }
    };
    Ok(verdict)
}

pub async fn mark_failed(
    state: &AppState,
    session: Uuid,
    index: SegmentIndex,
    reason: &str,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE segments SET state = 'failed', error = $3, updated_at = now()
          WHERE session_id = $1 AND idx = $2 AND state = 'uploaded'",
    )
    .bind(session)
    .bind(index as i32)
    .bind(reason)
    .execute(&state.db)
    .await?;
    Ok(())
}

struct EventsExpect {
    size: u64,
    sha256: String,
}

/// Outer `Err`: transient. Inner `Err`: definite failure with reason.
async fn check(
    state: &AppState,
    session: SessionId,
    index: SegmentIndex,
    info: &SegmentInfo,
    events: &EventsExpect,
) -> anyhow::Result<Result<ProbeReport, String>> {
    let key = segment_key(session, index);
    match state.storage.head_size(&key).await? {
        None => return Ok(Err("segment object is missing from storage".into())),
        Some(n) if n != info.size_bytes => {
            return Ok(Err(format!(
                "size mismatch: expected {} bytes, stored {n}",
                info.size_bytes
            )))
        }
        Some(_) => {}
    }

    // Stream to a temp file, hashing on the way.
    let tmp = tempfile::NamedTempFile::new().context("create temp file")?;
    let mut out = tokio::fs::File::from_std(tmp.reopen().context("reopen temp file")?);
    let mut body = state.storage.get_stream(&key).await?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    while let Some(chunk) = body.try_next().await.context("read segment object")? {
        hasher.update(&chunk);
        total += chunk.len() as u64;
        out.write_all(&chunk).await.context("write temp file")?;
    }
    out.flush().await?;
    drop(out);
    if total != info.size_bytes {
        // HeadObject agreed a moment ago, so treat a short read as transient.
        anyhow::bail!("read {total} bytes, expected {}", info.size_bytes);
    }
    let got = hex::encode(hasher.finalize());
    if !got.eq_ignore_ascii_case(&info.sha256) {
        return Ok(Err(format!(
            "checksum_mismatch: video sha256 is {got}, expected {}",
            info.sha256
        )));
    }

    let ekey = events_key(session, index);
    match state.storage.get_bytes(&ekey).await? {
        None => return Ok(Err("events object is missing from storage".into())),
        Some(data) => {
            if data.len() as u64 != events.size {
                return Ok(Err(format!(
                    "events size mismatch: expected {} bytes, stored {}",
                    events.size,
                    data.len()
                )));
            }
            let got = hex::encode(Sha256::digest(&data));
            if !got.eq_ignore_ascii_case(&events.sha256) {
                return Ok(Err(format!(
                    "checksum_mismatch: events sha256 is {got}, expected {}",
                    events.sha256
                )));
            }
        }
    }

    let prober = state.prober.clone();
    let path = tmp.path().to_owned();
    let probed = tokio::task::spawn_blocking(move || {
        let r = prober.probe(&path);
        drop(tmp); // delete only after probing
        r
    })
    .await
    .context("prober panicked")?;
    let report = match probed {
        Ok(r) => r,
        Err(e) => return Ok(Err(format!("probe failed: {e:#}"))),
    };
    Ok(check_report(&report, info))
}

/// Structural and timing checks on a probe report. Pure, so unit-testable.
pub fn check_report(r: &ProbeReport, info: &SegmentInfo) -> Result<ProbeReport, String> {
    if r.fragments == 0 || r.fragment_ranges.is_empty() {
        return Err("no complete fragments".into());
    }
    if r.fragment_ranges.len() != r.fragments as usize {
        return Err(format!(
            "probe reports {} fragments but {} ranges",
            r.fragments,
            r.fragment_ranges.len()
        ));
    }
    if r.complete_len != info.size_bytes {
        return Err(format!(
            "incomplete file: {} of {} bytes are in complete fragments",
            r.complete_len, info.size_bytes
        ));
    }
    let mut expect = r.init_len;
    for (i, f) in r.fragment_ranges.iter().enumerate() {
        if f.offset != expect || f.len == 0 {
            return Err(format!(
                "fragment {i} at {}+{} does not follow byte {expect}",
                f.offset, f.len
            ));
        }
        if f.duration_hns <= 0 {
            return Err(format!("fragment {i} has no duration"));
        }
        expect += f.len;
    }
    if expect != r.complete_len {
        return Err(format!(
            "fragments end at {expect}, complete length is {}",
            r.complete_len
        ));
    }
    if (r.start_hns - info.start_hns).abs() > TIME_TOLERANCE_HNS {
        return Err(format!(
            "start time mismatch: file starts at {} HNS, client says {}",
            r.start_hns, info.start_hns
        ));
    }
    if (r.duration_hns - info.duration_hns).abs() > TIME_TOLERANCE_HNS {
        return Err(format!(
            "duration mismatch: file covers {} HNS, client says {}",
            r.duration_hns, info.duration_hns
        ));
    }
    Ok(r.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4scan::{scan, synth};
    use std::io::Cursor;

    fn info_for(data: &[u8], r: &ProbeReport) -> SegmentInfo {
        SegmentInfo {
            session_id: SessionId::new(),
            index: 0,
            start_hns: r.start_hns,
            duration_hns: r.duration_hns,
            size_bytes: data.len() as u64,
            sha256: hex::encode(Sha256::digest(data)),
            recovered: false,
        }
    }

    #[test]
    fn accepts_good_report_with_tolerance() {
        let data = synth::simple_segment(2, 30, 10, 0);
        let r = scan(&mut Cursor::new(&data)).unwrap().into_probe_report();
        let mut info = info_for(&data, &r);
        assert!(check_report(&r, &info).is_ok());
        info.start_hns += TIME_TOLERANCE_HNS;
        info.duration_hns -= TIME_TOLERANCE_HNS;
        assert!(check_report(&r, &info).is_ok());
        info.start_hns += 1;
        assert!(check_report(&r, &info).unwrap_err().contains("start time"));
    }

    #[test]
    fn rejects_bad_layouts() {
        let data = synth::simple_segment(2, 30, 10, 0);
        let good = scan(&mut Cursor::new(&data)).unwrap().into_probe_report();
        let info = info_for(&data, &good);

        let mut r = good.clone();
        r.complete_len -= 1;
        assert!(check_report(&r, &info).is_err());

        let mut r = good.clone();
        r.fragment_ranges[1].offset += 1;
        assert!(check_report(&r, &info).is_err());

        let mut r = good.clone();
        r.fragments = 3;
        assert!(check_report(&r, &info).is_err());

        let mut r = good;
        r.duration_hns += 10_000;
        assert!(check_report(&r, &info).unwrap_err().contains("duration"));
    }
}
