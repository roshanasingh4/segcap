//! Process-local counters and the `/metrics` text (Prometheus exposition
//! format, version 0.0.4). Counters restart at zero with the process;
//! queue gauges are read from the database when the page is requested.

use crate::AppState;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Mutex;

#[derive(Default)]
pub struct Metrics {
    /// (method, route template, status) -> requests answered.
    requests: Mutex<BTreeMap<(String, String, u16), u64>>,
    /// Verdict (`verified`, or the failure code) -> segments.
    verdicts: Mutex<BTreeMap<String, u64>>,
    watermark_advances: AtomicU64,
    long_polls: AtomicI64,
    stale_copies_deleted: AtomicU64,
}

impl Metrics {
    pub fn request(&self, method: &str, route: &str, status: u16) {
        let mut m = self.requests.lock().unwrap_or_else(|p| p.into_inner());
        *m.entry((method.to_owned(), route.to_owned(), status))
            .or_default() += 1;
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
        (state.config.limits.max_concurrent_requests - state.request_slots.available_permits())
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
            label(&method),
            label(&route)
        );
    }
    Ok(out)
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
        let m = Metrics::default();
        m.request("GET", "/v1/sessions", 200);
        m.request("GET", "/v1/sessions", 200);
        m.verdict("verified");
        let r = m.requests.lock().unwrap();
        assert_eq!(r[&("GET".into(), "/v1/sessions".into(), 200)], 2);
        assert_eq!(m.verdicts.lock().unwrap()["verified"], 1);
    }
}
