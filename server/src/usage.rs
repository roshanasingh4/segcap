//! Storage accounting: how many bytes each session and device has in the
//! bucket, and what that costs.
//!
//! The numbers come from the database, not from a bucket listing: every
//! session row carries the bytes of its verified, unexpired objects
//! (`stored_video_bytes`, `stored_events_bytes`), kept exact by a trigger
//! on `segments` (migration `0003_storage.sql`; `0004` fills them for existing rows). They are what the bucket
//! holds for good. What it holds in passing (uploads in flight, garbage
//! awaiting the storage job) is measured by the job's listing and
//! reported from its last run.
//!
//! Nothing derived is stored: HLS playlists are rendered from segment
//! rows on every request, and the fragment index lives in Postgres.
//! `derived_bytes` is therefore always 0; it is reported so the split
//! stays complete if a derived object is ever added.

use crate::lifecycle::{Reason, Refusal, RunStats};
use crate::AppState;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fmt::Write;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Bytes in the GB of a per GB-month price: a decimal gigabyte.
pub const BYTES_PER_GB: f64 = 1e9;

/// Devices that get a series of their own in `/metrics`; the rest are
/// summed under `device_id="other"`.
pub const TOP_DEVICES: i64 = 10;

/// How long `/metrics` reuses one reading of the totals.
pub const CACHE_TTL: Duration = Duration::from_secs(15);

/// Cost of keeping `bytes` stored for one month at `price_per_gb_month`.
///
/// Assumptions, all of them the caller's to check against the provider's
/// price list:
/// - storage is billed per GB-month with GB = 10^9 bytes
///   ([`BYTES_PER_GB`]), in proportion to the bytes stored;
/// - `bytes` stays what it is now for the whole month (the estimate is a
///   rate, not a forecast);
/// - only storage is counted: no request charges, no free allowance, no
///   minimum storage duration, no egress (Cloudflare R2 charges none; a
///   provider that does must be accounted for separately).
pub fn monthly_cost(bytes: u64, price_per_gb_month: f64) -> f64 {
    bytes as f64 / BYTES_PER_GB * price_per_gb_month
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct Stored {
    /// Verified segment files in the bucket.
    pub video_bytes: i64,
    /// Verified events files in the bucket.
    pub events_bytes: i64,
    /// Always 0: nothing derived is stored (see the module docs).
    pub derived_bytes: i64,
    /// Verified segments whose segment file is in the bucket.
    pub segments: i64,
}

impl Stored {
    pub fn total_bytes(&self) -> i64 {
        self.video_bytes + self.events_bytes + self.derived_bytes
    }
}

/// The newest finished run of the storage job, by any instance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LastRun {
    pub id: i64,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub mode: String,
    pub error: Option<String>,
    pub stats: RunStats,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub stored: Stored,
    /// The devices with the most stored bytes, largest first.
    pub top_devices: Vec<(Uuid, i64)>,
    pub last_run: Option<LastRun>,
}

pub async fn stored_total(db: &sqlx::PgPool) -> sqlx::Result<Stored> {
    sqlx::query_as(
        "SELECT COALESCE(sum(stored_video_bytes), 0)::BIGINT AS video_bytes,
                COALESCE(sum(stored_events_bytes), 0)::BIGINT AS events_bytes,
                0::BIGINT AS derived_bytes,
                COALESCE(sum(stored_segments), 0)::BIGINT AS segments
           FROM sessions
          WHERE stored_video_bytes > 0 OR stored_events_bytes > 0",
    )
    .fetch_one(db)
    .await
}

pub async fn last_run(db: &sqlx::PgPool) -> sqlx::Result<Option<LastRun>> {
    type Row = (
        i64,
        DateTime<Utc>,
        DateTime<Utc>,
        String,
        Option<String>,
        Option<sqlx::types::Json<RunStats>>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT id, started_at, finished_at, mode, error, stats
           FROM storage_runs WHERE finished_at IS NOT NULL
          ORDER BY id DESC LIMIT 1",
    )
    .fetch_optional(db)
    .await?;
    Ok(row.map(
        |(id, started_at, finished_at, mode, error, stats)| LastRun {
            id,
            started_at,
            finished_at,
            mode,
            error,
            stats: stats.map(|s| s.0).unwrap_or_default(),
        },
    ))
}

pub async fn snapshot(db: &sqlx::PgPool) -> sqlx::Result<Snapshot> {
    let stored = stored_total(db).await?;
    let top_devices: Vec<(Uuid, i64)> = sqlx::query_as(
        "SELECT device_id, sum(stored_video_bytes + stored_events_bytes)::BIGINT AS bytes
           FROM sessions
          WHERE stored_video_bytes > 0 OR stored_events_bytes > 0
          GROUP BY device_id ORDER BY bytes DESC, device_id LIMIT $1",
    )
    .bind(TOP_DEVICES)
    .fetch_all(db)
    .await?;
    Ok(Snapshot {
        stored,
        top_devices,
        last_run: last_run(db).await?,
    })
}

/// One reading of [`snapshot`], reused by `/metrics` for [`CACHE_TTL`]:
/// a scrape every few seconds does not sum the sessions table each time.
#[derive(Default)]
pub struct UsageCache(Mutex<Option<(Instant, Snapshot)>>);

impl UsageCache {
    /// Forget the reading, so the next scrape reads again.
    pub fn invalidate(&self) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    async fn get(&self, db: &sqlx::PgPool) -> sqlx::Result<Snapshot> {
        let cached = self.0.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some((at, snap)) = cached {
            if at.elapsed() < CACHE_TTL {
                return Ok(snap);
            }
        }
        let snap = snapshot(db).await?;
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Some((Instant::now(), snap.clone()));
        Ok(snap)
    }
}

/// The storage part of `/metrics`. Cardinality is fixed: three kinds,
/// four bucket classes, the closed set of reasons, and at most
/// [`TOP_DEVICES`] device ids plus `other`.
pub async fn render_metrics(state: &AppState, out: &mut String) -> sqlx::Result<()> {
    let snap = state.usage_cache.get(&state.db).await?;
    let cfg = &state.config.storage;
    let head = |out: &mut String, name: &str, help: &str| {
        let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} gauge");
    };

    head(
        out,
        "segcap_storage_stored_bytes",
        "Bytes of verified objects in the bucket, by kind (from segment rows).",
    );
    for (kind, bytes) in [
        ("video", snap.stored.video_bytes),
        ("events", snap.stored.events_bytes),
        ("derived", snap.stored.derived_bytes),
    ] {
        let _ = writeln!(
            out,
            "segcap_storage_stored_bytes{{kind=\"{kind}\"}} {bytes}"
        );
    }
    head(
        out,
        "segcap_storage_stored_segments",
        "Verified segments whose segment file is in the bucket.",
    );
    let _ = writeln!(
        out,
        "segcap_storage_stored_segments {}",
        snap.stored.segments
    );

    head(
        out,
        "segcap_storage_device_stored_bytes",
        "Bytes of verified objects by device: the largest devices, and the rest as other.",
    );
    let top: i64 = snap.top_devices.iter().map(|d| d.1).sum();
    for (device, bytes) in &snap.top_devices {
        let _ = writeln!(
            out,
            "segcap_storage_device_stored_bytes{{device_id=\"{device}\"}} {bytes}"
        );
    }
    let _ = writeln!(
        out,
        "segcap_storage_device_stored_bytes{{device_id=\"other\"}} {}",
        (snap.stored.total_bytes() - top).max(0)
    );

    if let Some(price) = cfg.price_per_gb_month {
        head(
            out,
            "segcap_storage_price_per_gb_month",
            "Configured price of one GB (10^9 bytes) stored for one month.",
        );
        let _ = writeln!(out, "segcap_storage_price_per_gb_month {price}");
        head(
            out,
            "segcap_storage_estimated_monthly_cost",
            "Stored bytes times the configured price: storage only, at the current size.",
        );
        let _ = writeln!(
            out,
            "segcap_storage_estimated_monthly_cost {:.6}",
            monthly_cost(snap.stored.total_bytes().max(0) as u64, price)
        );
    }

    head(
        out,
        "segcap_storage_job_mode",
        "Mode of the storage job in this process (1 for the active mode).",
    );
    for mode in ["off", "dry_run", "enforce"] {
        let _ = writeln!(
            out,
            "segcap_storage_job_mode{{mode=\"{mode}\"}} {}",
            u8::from(cfg.mode.as_str() == mode)
        );
    }

    // The rest describes the bucket as the last finished run listed it.
    let stats = snap.last_run.as_ref().map(|r| &r.stats);
    head(
        out,
        "segcap_storage_last_run_timestamp_seconds",
        "When the last run of the storage job finished (0: never).",
    );
    let _ = writeln!(
        out,
        "segcap_storage_last_run_timestamp_seconds {}",
        snap.last_run
            .as_ref()
            .map_or(0, |r| r.finished_at.timestamp())
    );
    let empty = RunStats::default();
    let stats = stats.unwrap_or(&empty);
    let classes = [
        ("uploads", stats.uploads),
        ("verified_video", stats.verified_video),
        ("verified_events", stats.verified_events),
        ("unknown", stats.unknown),
    ];
    head(
        out,
        "segcap_storage_bucket_bytes",
        "Bytes listed in the bucket by the last run, by key space.",
    );
    for (class, t) in classes {
        let _ = writeln!(
            out,
            "segcap_storage_bucket_bytes{{class=\"{class}\"}} {}",
            t.bytes
        );
    }
    head(
        out,
        "segcap_storage_bucket_objects",
        "Objects listed in the bucket by the last run, by key space.",
    );
    for (class, t) in classes {
        let _ = writeln!(
            out,
            "segcap_storage_bucket_objects{{class=\"{class}\"}} {}",
            t.objects
        );
    }
    head(
        out,
        "segcap_storage_multipart_uploads_in_progress",
        "Multipart uploads that were neither completed nor aborted at the last run.",
    );
    let _ = writeln!(
        out,
        "segcap_storage_multipart_uploads_in_progress {}",
        stats.multipart_uploads
    );
    head(
        out,
        "segcap_storage_reclaimable_bytes",
        "Bytes the last run found removable, by reason (in a dry run: what enforce would free).",
    );
    for reason in Reason::ALL {
        let _ = writeln!(
            out,
            "segcap_storage_reclaimable_bytes{{reason=\"{}\"}} {}",
            reason.as_str(),
            stats.eligible.get(reason.as_str()).map_or(0, |t| t.bytes)
        );
    }
    head(
        out,
        "segcap_storage_reclaimable_objects",
        "Objects and multipart uploads the last run found removable, by reason.",
    );
    for reason in Reason::ALL {
        let _ = writeln!(
            out,
            "segcap_storage_reclaimable_objects{{reason=\"{}\"}} {}",
            reason.as_str(),
            stats.eligible_objects(reason)
        );
    }
    head(
        out,
        "segcap_storage_missing_objects",
        "Objects of verified segments that the last run did not find in the bucket.",
    );
    let _ = writeln!(out, "segcap_storage_missing_objects {}", stats.missing);
    head(
        out,
        "segcap_storage_last_run_errors",
        "Deletes and aborts storage refused in the last run.",
    );
    let _ = writeln!(out, "segcap_storage_last_run_errors {}", stats.errors);
    head(
        out,
        "segcap_storage_last_run_refused",
        "1 if the last run declined to delete for this cause (see docs/storage.md), else 0.",
    );
    for refusal in Refusal::ALL {
        let _ = writeln!(
            out,
            "segcap_storage_last_run_refused{{cause=\"{}\"}} {}",
            refusal.as_str(),
            u8::from(stats.refused_by(refusal))
        );
    }
    head(
        out,
        "segcap_storage_adopt_setting_stale",
        "1 if the last run found SEGCAP_STORAGE_ADOPT_BUCKET set although the bucket is already bound: remove the setting.",
    );
    let _ = writeln!(
        out,
        "segcap_storage_adopt_setting_stale {}",
        u8::from(stats.adopt_setting_stale)
    );
    head(
        out,
        "segcap_storage_unexplained_copies",
        "Objects under verified/ that no row explains, as the last run listed them.",
    );
    let _ = writeln!(
        out,
        "segcap_storage_unexplained_copies {}",
        stats.unexplained_copies.objects
    );
    head(
        out,
        "segcap_storage_refused_objects",
        "Removable objects the last run withheld because it refused row-less deletes.",
    );
    let _ = writeln!(
        out,
        "segcap_storage_refused_objects {}",
        stats.refused.values().map(|t| t.objects).sum::<u64>()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cost_is_bytes_in_decimal_gb_times_price() {
        assert_eq!(monthly_cost(0, 0.015), 0.0);
        assert_eq!(monthly_cost(1_000_000_000, 0.015), 0.015);
        // The worked example in docs/storage.md: 3,762 GB at 0.015 per
        // GB-month is 56.44.
        let cost = monthly_cost(3_762_339_840_000, 0.015);
        assert!((cost - 56.435_097_6).abs() < 1e-9, "{cost}");
        assert_eq!(monthly_cost(5_000_000_000, 0.0), 0.0);
    }

    #[test]
    fn stored_total_adds_every_kind() {
        let s = Stored {
            video_bytes: 10,
            events_bytes: 2,
            derived_bytes: 0,
            segments: 1,
        };
        assert_eq!(s.total_bytes(), 12);
    }
}
