//! Segment verification: the step that turns `uploaded` into `verified`
//! or `failed`.
//!
//! 1. `HeadObject` both uploaded objects: sizes must be within the caps
//!    and equal the registered sizes. Nothing is downloaded before that.
//! 2. Copy both objects to their `verified/` keys, which are specific to
//!    this upload attempt (see [`crate::storage`]).
//!    Everything below reads the copies, so the bytes that pass are exactly
//!    the bytes that are served, whatever a client does with an old
//!    presigned URL afterwards.
//! 3. Stream the segment to a temp file, hashing as it goes (never more
//!    than its registered size), and stream-hash the events file.
//! 4. Probe the fMP4 (pluggable [`SegmentProber`]): every byte must belong
//!    to the init section or a complete fragment, fragment ranges must tile
//!    the file, at most [`MAX_FRAGMENTS`] fragments of at most
//!    [`MAX_FRAGMENT_HNS`] each, probed start/duration must match `info`
//!    within one 90 kHz tick, and no time may exceed [`MAX_START_HNS`] /
//!    [`MAX_SEGMENT_DURATION_HNS`].
//! 5. Record init length, fragment ranges and probe facts for the playlist,
//!    then delete the uploaded originals.
//!
//! Only a definite verdict about the bytes ([`FailCode`]) marks a segment
//! `failed`. Anything else (storage or database unavailable, a truncated
//! read) is returned as `Err`; the segment stays `uploaded` and the job
//! queue retries with capped backoff for as long as it takes.

use crate::storage::{events_key, segment_key, verified_events_key, verified_segment_key};
use crate::AppState;
use anyhow::Context;
use segcap_core::fmp4::ProbeReport;
use segcap_core::model::{Hns, SegmentIndex, SegmentInfo, SessionId, HNS_PER_SEC};
use sha2::{Digest, Sha256};
use std::path::Path;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

/// One 90 kHz tick in HNS, rounded up. Probe times are converted from
/// ticks, so they are compared with the client's values using this slack.
pub const TIME_TOLERANCE_HNS: i64 = 112;

/// Most fragments one segment may hold. A regular 4 s segment has 4 (one
/// per 1 s GOP); 600 leaves room for long segments (10 minutes at that
/// rate) while keeping a segment's playlist entry and its `fragments` row
/// small.
pub const MAX_FRAGMENTS: usize = 600;

/// Longest segment accepted, as claimed in `info` and as probed. Far above
/// anything the recorder writes; it exists so no duration the server
/// stores can be absurd (the playlist derives gap lengths from them).
pub const MAX_SEGMENT_DURATION_HNS: Hns = 3600 * HNS_PER_SEC;

/// Latest start time accepted (10 years of session time), as claimed in
/// `info` and as probed.
pub const MAX_START_HNS: Hns = 10 * 365 * 24 * 3600 * HNS_PER_SEC;

/// Longest fragment accepted. The playlist's constant
/// `#EXT-X-TARGETDURATION` is derived from it, so a longer fragment could
/// never be listed. The recorder cuts fragments after
/// [`segcap_core::segmenter::MAX_FRAGMENT_SPAN`] (10 s) of samples, plus at
/// most one frame; 12 s leaves room for frame rates down to 0.5 fps.
pub const MAX_FRAGMENT_HNS: Hns = crate::playlist::TARGET_DURATION_SECS * HNS_PER_SEC;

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

/// Machine-readable reason for a `failed` segment (`error_code`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailCode {
    /// The bytes do not hash to the registered SHA-256.
    ChecksumMismatch,
    /// The stored object is missing or has a different size.
    SizeMismatch,
    /// Not a well-formed segment, or it disagrees with its `SegmentInfo`.
    Malformed,
    /// Over a server cap (size, fragment count or fragment duration).
    LimitExceeded,
}

impl FailCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChecksumMismatch => "checksum_mismatch",
            Self::SizeMismatch => "size_mismatch",
            Self::Malformed => "malformed",
            Self::LimitExceeded => "limit_exceeded",
        }
    }
}

/// A definite verdict against the uploaded bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub code: FailCode,
    pub reason: String,
}

fn fail(code: FailCode, reason: impl Into<String>) -> Failure {
    Failure {
        code,
        reason: reason.into(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Verified,
    Failed(Failure),
    /// Nothing to do: the segment is not in `uploaded` (already verified,
    /// reported lost, ...), or the row changed while it was being checked.
    Skipped,
}

#[derive(sqlx::FromRow)]
struct Row {
    state: String,
    info: Option<sqlx::types::Json<SegmentInfo>>,
    upload_id: Option<String>,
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
        "SELECT state, info, upload_id, events_size, events_sha256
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
    let upload_id = row
        .upload_id
        .clone()
        .context("uploaded segment without upload id")?;
    let events = EventsExpect {
        size: row.events_size.unwrap_or(0).max(0) as u64,
        sha256: row.events_sha256.unwrap_or_default(),
    };
    let sid = SessionId(session);

    let checked = check(state, sid, index, &upload_id, &info, &events).await?;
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
            // The upload_id guard ties the verdict to the upload examined.
            let done = sqlx::query(
                "UPDATE segments
                    SET state = 'verified', init_len = $3, fragments = $4,
                        start_hns = $5, duration_hns = $6, probe = $7,
                        error = NULL, error_code = NULL,
                        verified_at = now(), updated_at = now()
                  WHERE session_id = $1 AND idx = $2 AND state = 'uploaded'
                    AND upload_id IS NOT DISTINCT FROM $8",
            )
            .bind(session)
            .bind(index as i32)
            .bind(report.init_len as i64)
            .bind(sqlx::types::Json(&report.fragment_ranges))
            .bind(report.start_hns)
            .bind(report.duration_hns)
            .bind(probe_json)
            .bind(&upload_id)
            .execute(&state.db)
            .await?;
            if done.rows_affected() != 1 {
                tracing::info!(%session, index, "segment changed during verification; verdict dropped");
                return Ok(Verdict::Skipped);
            }
            // The originals are no longer needed; the copies are served.
            state.storage.delete(&segment_key(sid, index)).await;
            state.storage.delete(&events_key(sid, index)).await;
            tracing::info!(%session, index, "segment verified");
            Verdict::Verified
        }
        Err(failure) => {
            // The copies belong to this upload alone (their keys carry
            // its tag), so deleting them cannot touch a later upload of the
            // same segment, even one already verified by the time the
            // deletes land. The verdict is likewise tied to this upload.
            let marked = mark_failed(
                &state.db,
                session,
                index,
                Some(&upload_id),
                failure.code,
                &failure.reason,
            )
            .await?;
            if marked.is_some() {
                delete_verified_copies(state, sid, index, &upload_id).await;
            }
            tracing::warn!(%session, index, code = failure.code.as_str(), reason = %failure.reason, "segment failed verification");
            Verdict::Failed(failure)
        }
    };
    Ok(verdict)
}

/// Record a definite verdict. The row must still be `uploaded` and, if
/// `upload_id` is given, still hold that upload. Returns the upload id of
/// the row that was marked, or `None` if nothing changed.
pub async fn mark_failed<'e>(
    db: impl sqlx::PgExecutor<'e>,
    session: Uuid,
    index: SegmentIndex,
    upload_id: Option<&str>,
    code: FailCode,
    reason: &str,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "UPDATE segments SET state = 'failed', error = $3, error_code = $4, updated_at = now()
          WHERE session_id = $1 AND idx = $2 AND state = 'uploaded'
            AND ($5::TEXT IS NULL OR upload_id = $5)
      RETURNING COALESCE(upload_id, '')",
    )
    .bind(session)
    .bind(index as i32)
    .bind(reason)
    .bind(code.as_str())
    .bind(upload_id)
    .fetch_optional(db)
    .await
}

/// Best-effort removal of the verified copies of one rejected upload.
pub async fn delete_verified_copies(
    state: &AppState,
    session: SessionId,
    index: SegmentIndex,
    upload_id: &str,
) {
    let storage = &state.storage;
    storage
        .delete(&verified_segment_key(session, index, upload_id))
        .await;
    storage
        .delete(&verified_events_key(session, index, upload_id))
        .await;
}

struct EventsExpect {
    size: u64,
    sha256: String,
}

/// Compare a stored size with the cap and the registered size.
fn check_size(what: &str, stored: Option<u64>, cap: u64, expected: u64) -> Result<(), Failure> {
    match stored {
        None => Err(fail(
            FailCode::SizeMismatch,
            format!("{what} object is missing from storage"),
        )),
        Some(n) if n > cap => Err(fail(
            FailCode::LimitExceeded,
            format!("{what} object is {n} bytes, over the {cap} byte limit"),
        )),
        Some(n) if n != expected => Err(fail(
            FailCode::SizeMismatch,
            format!("{what} size mismatch: expected {expected} bytes, stored {n}"),
        )),
        Some(_) => Ok(()),
    }
}

/// Stream an object, hashing it and optionally writing it to `out`. Reads
/// at most `expected` bytes: more is a definite size mismatch (the object
/// is a verified copy nobody else can write). Fewer is a truncated read,
/// which is transient.
async fn stream_sha256(
    state: &AppState,
    key: &str,
    what: &str,
    expected: u64,
    mut out: Option<&mut tokio::fs::File>,
) -> anyhow::Result<Result<String, Failure>> {
    let mut body = state
        .storage
        .get_stream(key)
        .await?
        .with_context(|| format!("{key} vanished right after it was copied"))?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    while let Some(chunk) = body
        .try_next()
        .await
        .with_context(|| format!("read {key}"))?
    {
        total += chunk.len() as u64;
        if total > expected {
            return Ok(Err(fail(
                FailCode::SizeMismatch,
                format!("{what} is longer than its registered {expected} bytes"),
            )));
        }
        hasher.update(&chunk);
        if let Some(out) = out.as_deref_mut() {
            out.write_all(&chunk).await.context("write temp file")?;
        }
    }
    if total != expected {
        anyhow::bail!("read {total} bytes of {key}, expected {expected}");
    }
    Ok(Ok(hex::encode(hasher.finalize())))
}

/// Outer `Err`: transient. Inner `Err`: definite failure.
async fn check(
    state: &AppState,
    session: SessionId,
    index: SegmentIndex,
    upload_id: &str,
    info: &SegmentInfo,
    events: &EventsExpect,
) -> anyhow::Result<Result<ProbeReport, Failure>> {
    let limits = &state.config.limits;
    let (key, ekey) = (segment_key(session, index), events_key(session, index));
    let (vkey, vekey) = (
        verified_segment_key(session, index, upload_id),
        verified_events_key(session, index, upload_id),
    );

    // Sizes first: nothing is copied or read unless both are acceptable.
    let stored = state.storage.head_size(&key).await?;
    if let Err(f) = check_size("segment", stored, limits.max_segment_bytes, info.size_bytes) {
        return Ok(Err(f));
    }
    let stored = state.storage.head_size(&ekey).await?;
    if let Err(f) = check_size("events", stored, limits.max_events_bytes, events.size) {
        return Ok(Err(f));
    }

    state.storage.copy(&key, &vkey).await?;
    state.storage.copy(&ekey, &vekey).await?;

    // Stream the copy to a temp file, hashing on the way.
    let mut builder = tempfile::Builder::new();
    builder.prefix("segcap-verify-");
    let tmp = match &state.config.tmp_dir {
        Some(dir) => builder.tempfile_in(dir),
        None => builder.tempfile(),
    }
    .context("create temp file")?;
    let mut out = tokio::fs::File::from_std(tmp.reopen().context("reopen temp file")?);
    let got = match stream_sha256(state, &vkey, "segment", info.size_bytes, Some(&mut out)).await? {
        Ok(sha) => sha,
        Err(f) => return Ok(Err(f)),
    };
    out.flush().await?;
    drop(out);
    if !got.eq_ignore_ascii_case(&info.sha256) {
        return Ok(Err(fail(
            FailCode::ChecksumMismatch,
            format!("video sha256 is {got}, expected {}", info.sha256),
        )));
    }

    let got = match stream_sha256(state, &vekey, "events", events.size, None).await? {
        Ok(sha) => sha,
        Err(f) => return Ok(Err(f)),
    };
    if !got.eq_ignore_ascii_case(&events.sha256) {
        return Ok(Err(fail(
            FailCode::ChecksumMismatch,
            format!("events sha256 is {got}, expected {}", events.sha256),
        )));
    }

    let prober = state.prober.clone();
    let path = tmp.path().to_owned();
    let probed = tokio::task::spawn_blocking(move || {
        let r = prober.probe(&path);
        drop(tmp); // delete only after probing
        r
    })
    .await;
    let report = match probed {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            return Ok(Err(fail(
                FailCode::Malformed,
                format!("probe failed: {e:#}"),
            )))
        }
        // The file made the parser panic: that is a verdict on the file.
        Err(e) if e.is_panic() => {
            return Ok(Err(fail(FailCode::Malformed, "the file crashed the probe")))
        }
        Err(e) => return Err(anyhow::Error::new(e).context("probe task")),
    };
    Ok(check_report(&report, info))
}

/// Structural and timing checks on a probe report. Pure, so unit-testable.
pub fn check_report(r: &ProbeReport, info: &SegmentInfo) -> Result<ProbeReport, Failure> {
    check_layout(r, info).map_err(|reason| fail(FailCode::Malformed, reason))?;
    if r.fragment_ranges.len() > MAX_FRAGMENTS {
        return Err(fail(
            FailCode::LimitExceeded,
            format!(
                "{} fragments, more than the {MAX_FRAGMENTS} allowed",
                r.fragment_ranges.len()
            ),
        ));
    }
    if let Some((i, f)) = r
        .fragment_ranges
        .iter()
        .enumerate()
        .find(|(_, f)| f.duration_hns > MAX_FRAGMENT_HNS)
    {
        return Err(fail(
            FailCode::LimitExceeded,
            format!(
                "fragment {i} lasts {} HNS, longer than the {MAX_FRAGMENT_HNS} HNS limit",
                f.duration_hns
            ),
        ));
    }
    Ok(r.clone())
}

fn check_layout(r: &ProbeReport, info: &SegmentInfo) -> Result<(), String> {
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
        if !(0..=MAX_START_HNS + MAX_SEGMENT_DURATION_HNS).contains(&f.start_hns) {
            return Err(format!(
                "fragment {i} starts at {} HNS, outside the accepted range",
                f.start_hns
            ));
        }
        expect = expect.saturating_add(f.len);
    }
    if expect != r.complete_len {
        return Err(format!(
            "fragments end at {expect}, complete length is {}",
            r.complete_len
        ));
    }
    if r.start_hns > MAX_START_HNS {
        return Err(format!(
            "file starts at {} HNS, later than the {MAX_START_HNS} HNS limit",
            r.start_hns
        ));
    }
    if r.duration_hns > MAX_SEGMENT_DURATION_HNS {
        return Err(format!(
            "file covers {} HNS, longer than the {MAX_SEGMENT_DURATION_HNS} HNS limit",
            r.duration_hns
        ));
    }
    let tolerance = TIME_TOLERANCE_HNS.unsigned_abs();
    if r.start_hns.abs_diff(info.start_hns) > tolerance {
        return Err(format!(
            "start time mismatch: file starts at {} HNS, client says {}",
            r.start_hns, info.start_hns
        ));
    }
    if r.duration_hns.abs_diff(info.duration_hns) > tolerance {
        return Err(format!(
            "duration mismatch: file covers {} HNS, client says {}",
            r.duration_hns, info.duration_hns
        ));
    }
    Ok(())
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
        let e = check_report(&r, &info).unwrap_err();
        assert_eq!(e.code, FailCode::Malformed);
        assert!(e.reason.contains("start time"));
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
        assert!(check_report(&r, &info)
            .unwrap_err()
            .reason
            .contains("duration"));
    }

    #[test]
    fn rejects_times_over_the_caps() {
        let data = synth::simple_segment(2, 30, 10, 0);
        let good = scan(&mut Cursor::new(&data)).unwrap().into_probe_report();

        // Even when the client's info agrees with the file.
        for (start, duration) in [
            (MAX_START_HNS + 1, good.duration_hns),
            (i64::MAX, good.duration_hns),
            (good.start_hns, MAX_SEGMENT_DURATION_HNS + 1),
            (good.start_hns, i64::MAX),
            (i64::MAX, i64::MAX),
        ] {
            let mut r = good.clone();
            r.start_hns = start;
            r.duration_hns = duration;
            let info = info_for(&data, &r);
            let e = check_report(&r, &info).unwrap_err();
            assert_eq!(e.code, FailCode::Malformed, "{e:?}");
        }

        // A fragment far in the future inside an otherwise modest report.
        let mut r = good.clone();
        r.fragment_ranges[1].start_hns = i64::MAX;
        let info = info_for(&data, &r);
        let e = check_report(&r, &info).unwrap_err();
        assert_eq!(e.code, FailCode::Malformed, "{e:?}");
        assert!(e.reason.contains("fragment 1"), "{e:?}");

        // Extreme disagreement must not overflow the comparison.
        let mut info = info_for(&data, &good);
        info.start_hns = i64::MIN;
        info.duration_hns = i64::MIN;
        assert!(check_report(&good, &info).is_err());

        // The caps themselves are fine.
        let mut r = good;
        let shift = MAX_START_HNS - r.start_hns;
        r.start_hns += shift;
        for f in &mut r.fragment_ranges {
            f.start_hns += shift;
        }
        let info = info_for(&data, &r);
        assert!(check_report(&r, &info).is_ok());
    }

    #[test]
    fn enforces_fragment_limits() {
        let data = synth::simple_segment(2, 30, 400, 0);
        let good = scan(&mut Cursor::new(&data)).unwrap().into_probe_report();

        // A fragment longer than the playlist target duration.
        let mut r = good.clone();
        let extra = MAX_FRAGMENT_HNS + 1 - r.fragment_ranges[0].duration_hns;
        r.fragment_ranges[0].duration_hns += extra;
        r.fragment_ranges[1].start_hns += extra;
        r.duration_hns += extra;
        let info = info_for(&data, &r);
        let e = check_report(&r, &info).unwrap_err();
        assert_eq!(e.code, FailCode::LimitExceeded, "{e:?}");

        // Too many fragments: tile the file with one-byte ones.
        let mut r = good;
        let mut ranges = Vec::new();
        let mut off = r.init_len;
        let mut t = r.start_hns;
        while off < r.complete_len {
            ranges.push(segcap_core::fmp4::FragmentInfo {
                offset: off,
                len: 1,
                start_hns: t,
                duration_hns: 1,
            });
            off += 1;
            t += 1;
        }
        assert!(ranges.len() > MAX_FRAGMENTS, "{}", ranges.len());
        r.fragments = ranges.len() as _;
        r.fragment_ranges = ranges;
        r.duration_hns = t - r.start_hns;
        let info = info_for(&data, &r);
        let e = check_report(&r, &info).unwrap_err();
        assert_eq!(e.code, FailCode::LimitExceeded, "{e:?}");
    }

    #[test]
    fn size_checks() {
        assert_eq!(
            check_size("x", None, 10, 5).unwrap_err().code,
            FailCode::SizeMismatch
        );
        assert_eq!(
            check_size("x", Some(11), 10, 11).unwrap_err().code,
            FailCode::LimitExceeded
        );
        assert_eq!(
            check_size("x", Some(4), 10, 5).unwrap_err().code,
            FailCode::SizeMismatch
        );
        assert!(check_size("x", Some(5), 10, 5).is_ok());
    }
}
