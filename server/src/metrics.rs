//! Process-local counters and the `/metrics` text (Prometheus exposition
//! format, version 0.0.4). Counters restart at zero with the process;
//! queue gauges are read from the database when the page is requested.

use crate::AppState;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Mutex;

/// Label used for a request whose route matched no template.
pub const ROUTE_UNMATCHED: &str = "unmatched";
/// Label for anything outside a dimension's fixed values.
pub const LABEL_OTHER: &str = "other";

/// Most request series kept. Every label dimension is a closed set (see
/// [`method_label`], [`status_label`]; routes are the router's templates),
/// so this is never reached; it is a second line of defence that keeps
/// the map bounded whatever a future route or layer does.
pub const MAX_REQUEST_SERIES: usize = 2048;

/// The request method as a label: the standard methods, or `other`. A
/// client can send any token as a method, so the raw value is never used.
pub fn method_label(method: &axum::http::Method) -> &'static str {
    match method.as_str() {
        "GET" => "GET",
        "POST" => "POST",
        "PUT" => "PUT",
        "DELETE" => "DELETE",
        "PATCH" => "PATCH",
        "HEAD" => "HEAD",
        "OPTIONS" => "OPTIONS",
        _ => LABEL_OTHER,
    }
}

/// The response status as a label: the codes this API answers with, or
/// the status class (`2xx`, ...) for any other.
pub fn status_label(status: u16) -> &'static str {
    const KNOWN: [(u16, &str); 20] = [
        (200, "200"),
        (201, "201"),
        (202, "202"),
        (204, "204"),
        (206, "206"),
        (302, "302"),
        (304, "304"),
        (400, "400"),
        (401, "401"),
        (403, "403"),
        (404, "404"),
        (405, "405"),
        (408, "408"),
        (409, "409"),
        (413, "413"),
        (415, "415"),
        (422, "422"),
        (429, "429"),
        (500, "500"),
        (503, "503"),
    ];
    if let Some((_, label)) = KNOWN.iter().find(|(code, _)| *code == status) {
        return label;
    }
    match status {
        100..=199 => "1xx",
        200..=299 => "2xx",
        300..=399 => "3xx",
        400..=499 => "4xx",
        500..=599 => "5xx",
        _ => LABEL_OTHER,
    }
}

type RequestKey = (&'static str, String, &'static str);

#[derive(Default)]
pub struct Metrics {
    /// (method, route template, status) -> requests answered. Bounded:
    /// see [`MAX_REQUEST_SERIES`].
    requests: Mutex<BTreeMap<RequestKey, u64>>,
    /// Verdict (`verified`, or the failure code) -> segments.
    verdicts: Mutex<BTreeMap<String, u64>>,
    watermark_advances: AtomicU64,
    long_polls: AtomicI64,
    long_polls_over_cap: AtomicU64,
    long_polls_pool_timeout: AtomicU64,
    stale_copies_deleted: AtomicU64,
    /// Reason -> (objects, bytes) removed by the storage job in this
    /// process. Keys are [`crate::lifecycle::Reason`] labels: a closed set.
    storage_removed: Mutex<BTreeMap<String, (u64, u64)>>,
    storage_runs_ok: AtomicU64,
    storage_runs_failed: AtomicU64,
    /// Error code -> requests refused by remote configuration. Keys are
    /// [`crate::remote_config::REFUSAL_CODES`]: a closed set.
    config_refusals: Mutex<BTreeMap<&'static str, u64>>,
    ledger_entries: AtomicU64,
    ledger_unchanged: AtomicU64,
    ledger_chunk_bytes_max: AtomicU64,
    ledger_cache: Mutex<Option<(std::time::Instant, LedgerReading)>>,
    ledger_spans_held_max: AtomicU64,
}

impl Metrics {
    /// Count one answered request. `route` is the matched route template
    /// (never the raw path), `None` when no route matched.
    pub fn request(&self, method: &axum::http::Method, route: Option<&str>, status: u16) {
        let key = (
            method_label(method),
            route.unwrap_or(ROUTE_UNMATCHED).to_owned(),
            status_label(status),
        );
        let mut m = self.requests.lock().unwrap_or_else(|p| p.into_inner());
        if m.len() >= MAX_REQUEST_SERIES && !m.contains_key(&key) {
            *m.entry((LABEL_OTHER, LABEL_OTHER.to_owned(), LABEL_OTHER))
                .or_default() += 1;
            return;
        }
        *m.entry(key).or_default() += 1;
    }

    /// Request series held right now.
    pub fn request_series(&self) -> usize {
        self.requests
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }

    /// A long poll was answered at once because a long-poll cap was full.
    pub fn long_poll_over_cap(&self) {
        self.long_polls_over_cap.fetch_add(1, Ordering::Relaxed);
    }

    /// A waiting long poll got no database connection in time and was
    /// answered with the last state it had seen.
    pub fn long_poll_pool_timeout(&self) {
        self.long_polls_pool_timeout.fetch_add(1, Ordering::Relaxed);
    }

    /// `result`: `verified` or a failure code such as `checksum_mismatch`.
    pub fn verdict(&self, result: &str) {
        let mut m = self.verdicts.lock().unwrap_or_else(|p| p.into_inner());
        *m.entry(result.to_owned()).or_default() += 1;
    }

    pub fn watermark_advanced(&self) {
        self.watermark_advances.fetch_add(1, Ordering::Relaxed);
    }

    pub fn long_poll_started(&self) {
        self.long_polls.fetch_add(1, Ordering::Relaxed);
    }

    pub fn long_poll_finished(&self) {
        self.long_polls.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn stale_copies_deleted(&self, n: u64) {
        self.stale_copies_deleted.fetch_add(n, Ordering::Relaxed);
    }

    /// A new session or upload was refused by the kill switch or the
    /// device's remote configuration.
    pub fn config_refusal(&self, code: crate::error::ErrorCode) {
        let mut m = self
            .config_refusals
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        *m.entry(code.as_str()).or_default() += 1;
    }

    /// The ledger worker assessed a session; `entry` says whether the
    /// result differed and the ledger gained an entry.
    pub fn ledger_assessed(&self, entry: bool) {
        let c = if entry {
            &self.ledger_entries
        } else {
            &self.ledger_unchanged
        };
        c.fetch_add(1, Ordering::Relaxed);
    }

    /// Forget the cached ledger totals: the next scrape reads them
    /// afresh (tests, which cannot wait for the cache to age).
    pub fn forget_ledger_totals(&self) {
        *self.ledger_cache.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// An assessment read one chunk of facts of this many bytes.
    pub fn ledger_chunk(&self, bytes: usize) {
        self.ledger_chunk_bytes_max
            .fetch_max(bytes as u64, Ordering::Relaxed);
    }

    /// The rules held this many spans between two chunks.
    pub fn ledger_spans_held(&self, spans: usize) {
        self.ledger_spans_held_max
            .fetch_max(spans as u64, Ordering::Relaxed);
    }

    /// The largest chunk of facts an assessment read in this process,
    /// in bytes, and the most spans the rules held between chunks.
    pub fn ledger_peaks(&self) -> (u64, u64) {
        (
            self.ledger_chunk_bytes_max.load(Ordering::Relaxed),
            self.ledger_spans_held_max.load(Ordering::Relaxed),
        )
    }

    /// A run of the storage job ended in this process.
    pub fn storage_run(&self, stats: &crate::lifecycle::RunStats, ok: bool) {
        let counter = if ok {
            &self.storage_runs_ok
        } else {
            &self.storage_runs_failed
        };
        counter.fetch_add(1, Ordering::Relaxed);
        let mut m = self
            .storage_removed
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for (reason, t) in &stats.removed {
            let e = m.entry(reason.clone()).or_default();
            e.0 += t.objects;
            e.1 += t.bytes;
        }
    }
}

/// Label values come from route templates and fixed codes, but escape them
/// anyway: backslash, quote and newline, as the format requires.
fn label(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// Render the page. One cheap query over the jobs table.
pub async fn render(state: &AppState) -> sqlx::Result<String> {
    let (depth, runnable, oldest, dead): (i64, i64, Option<f64>, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE dead_at IS NULL),
                count(*) FILTER (WHERE dead_at IS NULL AND run_at <= now()),
                (extract(epoch FROM now() - min(created_at) FILTER (WHERE dead_at IS NULL)))::FLOAT8,
                count(*) FILTER (WHERE dead_at IS NOT NULL)
           FROM jobs",
    )
    .fetch_one(&state.db)
    .await?;
    let m = &state.metrics;
    let mut out = String::new();
    let mut gauge = |name: &str, help: &str, value: String| {
        let _ = writeln!(
            out,
            "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {value}"
        );
    };
    gauge(
        "segcap_verify_queue_depth",
        "Verification jobs waiting or running.",
        depth.to_string(),
    );
    gauge(
        "segcap_verify_queue_runnable",
        "Verification jobs due now.",
        runnable.to_string(),
    );
    gauge(
        "segcap_verify_queue_oldest_age_seconds",
        "Age of the oldest verification job (0 when the queue is empty).",
        format!("{:.3}", oldest.unwrap_or(0.0).max(0.0)),
    );
    gauge(
        "segcap_verify_jobs_buried",
        "Verification jobs buried because they never finished.",
        dead.to_string(),
    );
    gauge(
        "segcap_watermark_long_polls",
        "Watermark long polls waiting right now.",
        m.long_polls.load(Ordering::Relaxed).max(0).to_string(),
    );
    gauge(
        "segcap_http_requests_in_flight",
        "API requests running right now.",
        state
            .config
            .limits
            .max_concurrent_requests
            .saturating_sub(state.request_slots.available_permits())
            .to_string(),
    );

    let _ = writeln!(
        out,
        "# HELP segcap_segments_verified_total Segments verified by this process.\n\
         # TYPE segcap_segments_verified_total counter"
    );
    let verdicts = m.verdicts.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let _ = writeln!(
        out,
        "segcap_segments_verified_total {}",
        verdicts.get("verified").copied().unwrap_or(0)
    );
    let _ = writeln!(
        out,
        "# HELP segcap_segments_failed_total Segments that failed verification, by error code.\n\
         # TYPE segcap_segments_failed_total counter"
    );
    for code in [
        "checksum_mismatch",
        "size_mismatch",
        "malformed",
        "limit_exceeded",
    ] {
        let _ = writeln!(
            out,
            "segcap_segments_failed_total{{code=\"{code}\"}} {}",
            verdicts.get(code).copied().unwrap_or(0)
        );
    }
    for (name, help, value) in [
        (
            "segcap_watermark_advances_total",
            "Times a session's processed watermark advanced.",
            m.watermark_advances.load(Ordering::Relaxed),
        ),
        (
            "segcap_watermark_long_polls_over_cap_total",
            "Long polls answered at once because a long-poll cap was reached.",
            m.long_polls_over_cap.load(Ordering::Relaxed),
        ),
        (
            "segcap_watermark_long_polls_pool_timeout_total",
            "Long polls answered with their last known state because no database connection came free in time.",
            m.long_polls_pool_timeout.load(Ordering::Relaxed),
        ),
        (
            "segcap_stale_verified_copies_deleted_total",
            "Verified copies of superseded uploads deleted.",
            m.stale_copies_deleted.load(Ordering::Relaxed),
        ),
    ] {
        let _ = writeln!(
            out,
            "# HELP {name} {help}\n# TYPE {name} counter\n{name} {value}"
        );
    }
    crate::usage::render_metrics(state, &mut out).await?;
    let removed = m
        .storage_removed
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    for (name, help, pick) in [
        (
            "segcap_storage_removed_objects_total",
            "Objects deleted and multipart uploads aborted by the storage job in this process, by reason.",
            0,
        ),
        (
            "segcap_storage_removed_bytes_total",
            "Bytes freed by the storage job in this process, by reason.",
            1,
        ),
    ] {
        let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} counter");
        for reason in crate::lifecycle::Reason::ALL {
            let (objects, bytes) = removed.get(reason.as_str()).copied().unwrap_or((0, 0));
            let _ = writeln!(
                out,
                "{name}{{reason=\"{}\"}} {}",
                reason.as_str(),
                if pick == 0 { objects } else { bytes }
            );
        }
    }
    let _ = writeln!(
        out,
        "# HELP segcap_storage_job_runs_total Runs of the storage job in this process, by result.\n\
         # TYPE segcap_storage_job_runs_total counter\n\
         segcap_storage_job_runs_total{{result=\"ok\"}} {}\n\
         segcap_storage_job_runs_total{{result=\"error\"}} {}",
        m.storage_runs_ok.load(Ordering::Relaxed),
        m.storage_runs_failed.load(Ordering::Relaxed)
    );
    let (killed_all, killed_devices): (bool, i64) = sqlx::query_as(
        "SELECT COALESCE(bool_or(device_id IS NULL AND COALESCE((config->>'killed')::BOOLEAN, false)),
                         false),
                count(*) FILTER (WHERE device_id IS NOT NULL
                                   AND COALESCE((config->>'killed')::BOOLEAN, false))
           FROM remote_config",
    )
    .fetch_one(&state.db)
    .await?;
    let _ = writeln!(
        out,
        "# HELP segcap_config_kill_switch_all 1 while the kill switch is on for all devices.\n\
         # TYPE segcap_config_kill_switch_all gauge\n\
         segcap_config_kill_switch_all {}\n\
         # HELP segcap_config_kill_switch_devices Devices whose own configuration has the kill switch on.\n\
         # TYPE segcap_config_kill_switch_devices gauge\n\
         segcap_config_kill_switch_devices {killed_devices}\n\
         # HELP segcap_config_refusals_total New sessions and uploads refused by the kill switch or remote configuration in this process, by error code.\n\
         # TYPE segcap_config_refusals_total counter",
        u8::from(killed_all)
    );
    let refusals = m
        .config_refusals
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    for code in crate::remote_config::REFUSAL_CODES {
        let _ = writeln!(
            out,
            "segcap_config_refusals_total{{code=\"{}\"}} {}",
            code.as_str(),
            refusals.get(code.as_str()).copied().unwrap_or(0)
        );
    }
    ledger(state, &mut out).await?;
    let (open, oldest): (i64, Option<f64>) = sqlx::query_as(
        "SELECT count(*), EXTRACT(EPOCH FROM now() - min(created_at))::float8
           FROM deletions WHERE state IN ('pending', 'sweeping')",
    )
    .fetch_one(&state.db)
    .await?;
    let _ = writeln!(
        out,
        "# HELP segcap_deletions_open Deletions asked for and not completed yet.\n\
         # TYPE segcap_deletions_open gauge\n\
         segcap_deletions_open {open}\n\
         # HELP segcap_deletions_oldest_open_seconds Age of the oldest deletion that is not completed.\n\
         # TYPE segcap_deletions_oldest_open_seconds gauge\n\
         segcap_deletions_oldest_open_seconds {}",
        oldest.unwrap_or(0.0).max(0.0)
    );
    let _ = writeln!(
        out,
        "# HELP segcap_http_requests_total API requests answered, by method, route and status.\n\
         # TYPE segcap_http_requests_total counter"
    );
    let requests = m.requests.lock().unwrap_or_else(|p| p.into_inner()).clone();
    for ((method, route, status), n) in requests {
        let _ = writeln!(
            out,
            "segcap_http_requests_total{{method=\"{}\",route=\"{}\",status=\"{status}\"}} {n}",
            label(method),
            label(&route)
        );
    }
    Ok(out)
}

/// How long `/metrics` reuses one reading of the ledger's totals. The
/// reading adds up `ledger_sessions`, so it is not taken per scrape.
pub const LEDGER_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// One reading of the ledger's totals.
#[derive(Debug, Clone, Default)]
pub struct LedgerReading {
    accepted: i64,
    adjusted: i64,
    rejected: i64,
    pending: i64,
    sessions: i64,
    below_zero: i64,
    by_reason: Vec<(String, i64)>,
    by_signal: Vec<(String, i64)>,
}

async fn read_ledger(db: &sqlx::PgPool) -> sqlx::Result<LedgerReading> {
    let (accepted, adjusted, rejected, pending, sessions, below_zero): (
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
    ) = sqlx::query_as(
        "SELECT COALESCE(sum(accepted_hns), 0)::bigint, COALESCE(sum(adjusted_hns), 0)::bigint,
                COALESCE(sum(rejected_hns), 0)::bigint,
                COALESCE(sum(pending_hns) FILTER (WHERE deleted_at IS NULL), 0)::bigint,
                count(*), count(*) FILTER (WHERE accepted_hns + adjusted_hns < 0)
           FROM ledger_sessions",
    )
    .fetch_one(db)
    .await?;
    let by_reason: Vec<(String, i64)> = sqlx::query_as(
        "SELECT r.key, sum(r.value::bigint)::bigint
           FROM ledger_sessions l, jsonb_each_text(l.rejected) r GROUP BY r.key",
    )
    .fetch_all(db)
    .await?;
    let by_signal: Vec<(String, i64)> = sqlx::query_as(
        "SELECT g->>'kind', count(*)
           FROM ledger_sessions l, jsonb_array_elements(l.signals) g GROUP BY 1",
    )
    .fetch_all(db)
    .await?;
    Ok(LedgerReading {
        accepted,
        adjusted,
        rejected,
        pending,
        sessions,
        below_zero,
        by_reason,
        by_signal,
    })
}

/// The ledger's totals. Labels come from closed sets
/// ([`crate::ledger::rules::REASONS`] and `SIGNAL_KINDS`). The totals
/// are read at most every [`LEDGER_TTL`]; the queue figures, which a
/// small table and an index answer, on every scrape.
async fn ledger(state: &AppState, out: &mut String) -> sqlx::Result<()> {
    use crate::ledger::rules::{REASONS, SIGNAL_KINDS};
    let m = &state.metrics;
    let cached = {
        let c = m.ledger_cache.lock().unwrap_or_else(|p| p.into_inner());
        c.as_ref()
            .filter(|(at, _)| at.elapsed() < LEDGER_TTL)
            .map(|(_, r)| r.clone())
    };
    let r = match cached {
        Some(r) => r,
        None => {
            let r = read_ledger(&state.db).await?;
            *m.ledger_cache.lock().unwrap_or_else(|p| p.into_inner()) =
                Some((std::time::Instant::now(), r.clone()));
            r
        }
    };
    let LedgerReading {
        accepted,
        adjusted,
        rejected,
        pending,
        sessions,
        below_zero,
        by_reason,
        by_signal,
    } = r;
    // Bounded: the catch-up walk stops queueing at
    // `ledger::CATCHUP_QUEUE_MAX`, and the oldest is first in an index.
    let (queued, oldest): (i64, Option<f64>) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM (SELECT 1 FROM ledger_dirty LIMIT 100000) q),
                EXTRACT(EPOCH FROM now() - (SELECT not_before FROM ledger_dirty
                                             ORDER BY not_before LIMIT 1))::float8",
    )
    .fetch_one(&state.db)
    .await?;
    let secs = |hns: i64| hns as f64 / 1e7;
    let _ = writeln!(
        out,
        "# HELP segcap_ledger_seconds Recorded time in the ledger, by where it stands.\n\
         # TYPE segcap_ledger_seconds gauge\n\
         segcap_ledger_seconds{{disposition=\"accepted\"}} {}\n\
         segcap_ledger_seconds{{disposition=\"adjusted\"}} {}\n\
         segcap_ledger_seconds{{disposition=\"rejected\"}} {}\n\
         segcap_ledger_seconds{{disposition=\"pending\"}} {}\n\
         # HELP segcap_ledger_sessions Sessions with a ledger.\n\
         # TYPE segcap_ledger_sessions gauge\n\
         segcap_ledger_sessions {sessions}\n\
         # HELP segcap_ledger_sessions_below_zero Sessions whose accepted time plus adjustments is below zero.\n\
         # TYPE segcap_ledger_sessions_below_zero gauge\n\
         segcap_ledger_sessions_below_zero {below_zero}\n\
         # HELP segcap_ledger_rejected_seconds Rejected time, by reason.\n\
         # TYPE segcap_ledger_rejected_seconds gauge",
        secs(accepted),
        secs(adjusted),
        secs(rejected),
        secs(pending)
    );
    for reason in REASONS {
        let v = by_reason
            .iter()
            .find(|(k, _)| k == reason)
            .map_or(0, |r| r.1);
        let _ = writeln!(
            out,
            "segcap_ledger_rejected_seconds{{reason=\"{reason}\"}} {}",
            secs(v)
        );
    }
    let _ = writeln!(
        out,
        "# HELP segcap_ledger_signal_sessions Sessions showing a signal, by kind.\n\
         # TYPE segcap_ledger_signal_sessions gauge"
    );
    for kind in SIGNAL_KINDS {
        let v = by_signal.iter().find(|(k, _)| k == kind).map_or(0, |r| r.1);
        let _ = writeln!(out, "segcap_ledger_signal_sessions{{kind=\"{kind}\"}} {v}");
    }
    let _ = writeln!(
        out,
        "# HELP segcap_ledger_queue_sessions Sessions waiting to be assessed.\n\
         # TYPE segcap_ledger_queue_sessions gauge\n\
         segcap_ledger_queue_sessions {queued}\n\
         # HELP segcap_ledger_queue_oldest_seconds How long the longest-waiting session has been due.\n\
         # TYPE segcap_ledger_queue_oldest_seconds gauge\n\
         segcap_ledger_queue_oldest_seconds {}\n\
         # HELP segcap_ledger_assessments_total Assessments made by this process, by whether the ledger gained an entry.\n\
         # TYPE segcap_ledger_assessments_total counter\n\
         segcap_ledger_assessments_total{{result=\"entry\"}} {}\n\
         segcap_ledger_assessments_total{{result=\"unchanged\"}} {}",
        oldest.unwrap_or(0.0).max(0.0),
        m.ledger_entries.load(Ordering::Relaxed),
        m.ledger_unchanged.load(Ordering::Relaxed)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_escaped() {
        assert_eq!(label("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
    }

    #[test]
    fn counters_accumulate() {
        use axum::http::Method;
        let m = Metrics::default();
        m.request(&Method::GET, Some("/v1/sessions"), 200);
        m.request(&Method::GET, Some("/v1/sessions"), 200);
        m.verdict("verified");
        let r = m.requests.lock().unwrap();
        assert_eq!(r[&("GET", "/v1/sessions".to_owned(), "200")], 2);
        assert_eq!(m.verdicts.lock().unwrap()["verified"], 1);
    }

    #[test]
    fn every_label_is_from_a_closed_set() {
        use axum::http::Method;
        let m = Metrics::default();
        // Any token is a valid HTTP method; none of them becomes a label.
        for i in 0..10_000 {
            let method = Method::from_bytes(format!("X{i}").as_bytes()).unwrap();
            m.request(&method, None, 404);
            m.request(&method, Some("/v1/sessions/{session_id}"), 405);
        }
        assert_eq!(m.request_series(), 2);
        // Unusual status codes fold into their class.
        for status in 100..=999u16 {
            m.request(&Method::GET, None, status);
        }
        assert!(m.request_series() < 40, "{}", m.request_series());
        assert_eq!(method_label(&Method::CONNECT), LABEL_OTHER);
        assert_eq!(status_label(418), "4xx");
        assert_eq!(status_label(999), LABEL_OTHER);
    }

    #[test]
    fn the_series_map_is_capped_even_for_unexpected_routes() {
        use axum::http::Method;
        let m = Metrics::default();
        for i in 0..(MAX_REQUEST_SERIES * 3) {
            m.request(&Method::GET, Some(&format!("/route/{i}")), 200);
        }
        assert_eq!(m.request_series(), MAX_REQUEST_SERIES + 1);
        let r = m.requests.lock().unwrap();
        assert_eq!(
            r[&(LABEL_OTHER, LABEL_OTHER.to_owned(), LABEL_OTHER)],
            (MAX_REQUEST_SERIES * 2) as u64
        );
    }
}
