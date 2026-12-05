//! Durable local record of every session and segment, in SQLite (WAL mode).
//! The journal is the single source of truth for crash recovery and for the
//! uploader. File operations always happen in this order:
//!   1. journal row inserted (`recording`)  2. file written
//!   3. file fsynced + hashed               4. journal updated (`sealed`)
//!
//! The connection runs with `synchronous=FULL`, so after any crash the journal never points at a segment it thinks is
//! sealed but whose bytes are not on disk, and never loses a `begin_segment`
//! row for a file that exists.
//!
//! CONTRACT (used by segmenter, recovery, uploader, app; keep stable):

use crate::model::{SegmentIndex, SegmentInfo, SegmentState, SessionId, SessionMeta, SessionState};
use anyhow::Context;
use rusqlite::{params, Connection, OptionalExtension, Row, Transaction, TransactionBehavior};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentRow {
    pub session_id: SessionId,
    pub index: SegmentIndex,
    pub state: SegmentState,
    pub path: PathBuf,
    pub events_path: PathBuf,
    /// Present once sealed.
    pub info: Option<SegmentInfo>,
    /// Multipart upload id assigned by the server, once uploading.
    pub upload_id: Option<String>,
    pub attempts: u32,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartRow {
    pub part_number: u32,
    pub etag: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionRow {
    pub meta: SessionMeta,
    pub state: SessionState,
    pub dir: PathBuf,
    /// Set when the server has acknowledged the session.
    pub registered: bool,
}

/// Typed failures callers may want to match on (via `anyhow::Error::downcast_ref`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JournalError {
    #[error("session {0} not found")]
    SessionNotFound(SessionId),
    #[error("segment {session}/{index} not found")]
    SegmentNotFound {
        session: SessionId,
        index: SegmentIndex,
    },
    #[error("illegal segment transition {from:?} -> {to:?} for {session}/{index}")]
    IllegalTransition {
        session: SessionId,
        index: SegmentIndex,
        from: SegmentState,
        to: SegmentState,
    },
    #[error("segment {session}/{index} is {state:?}; parts can only be recorded while uploading")]
    NotUploading {
        session: SessionId,
        index: SegmentIndex,
        state: SegmentState,
    },
    #[error("journal schema version {found} is newer than this build supports ({supported})")]
    SchemaTooNew { found: i64, supported: i64 },
}

/// Schema migrations, applied in order. `PRAGMA user_version` records how
/// many have run. Append new entries; never edit an applied one.
const MIGRATIONS: &[&str] = &[
    // v1
    r#"
    CREATE TABLE sessions (
        id          TEXT PRIMARY KEY,
        started_at  TEXT NOT NULL,
        meta        TEXT NOT NULL,           -- SessionMeta as JSON
        state       TEXT NOT NULL CHECK (state IN ('recording', 'stopped', 'interrupted')),
        dir         TEXT NOT NULL,
        registered  INTEGER NOT NULL DEFAULT 0,
        updated_ms  INTEGER NOT NULL
    );
    CREATE TABLE segments (
        session_id   TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
        idx          INTEGER NOT NULL CHECK (idx >= 0),
        state        TEXT NOT NULL CHECK (state IN
                        ('recording', 'sealed', 'uploading', 'uploaded', 'verified', 'lost')),
        path         TEXT NOT NULL,
        events_path  TEXT NOT NULL,
        -- SegmentInfo, set together when sealed
        start_hns    INTEGER,
        duration_hns INTEGER,
        size_bytes   INTEGER,
        sha256       TEXT,
        recovered    INTEGER,
        upload_id    TEXT,
        attempts     INTEGER NOT NULL DEFAULT 0,
        last_error   TEXT,
        updated_ms   INTEGER NOT NULL,
        PRIMARY KEY (session_id, idx)
    ) WITHOUT ROWID;
    CREATE INDEX segments_by_state ON segments(state);
    CREATE TABLE parts (
        session_id  TEXT NOT NULL,
        idx         INTEGER NOT NULL,
        part_number INTEGER NOT NULL CHECK (part_number >= 1),
        etag        TEXT NOT NULL,
        size        INTEGER NOT NULL,
        PRIMARY KEY (session_id, idx, part_number),
        FOREIGN KEY (session_id, idx) REFERENCES segments(session_id, idx) ON DELETE CASCADE
    ) WITHOUT ROWID;
    CREATE TABLE events (
        id          INTEGER PRIMARY KEY AUTOINCREMENT,
        session_id  TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
        kind        TEXT NOT NULL,
        detail      TEXT NOT NULL,           -- JSON
        created_ms  INTEGER NOT NULL,
        sent        INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX events_unsent ON events(id) WHERE sent = 0;
    "#,
];

/// Cheaply cloneable handle; internally an `Arc<Mutex<rusqlite::Connection>>`
/// so the segmenter thread and the uploader task can share one journal.
///
/// Every mutating method runs in an `IMMEDIATE` transaction, so a state
/// check and the update it guards cannot interleave with another writer,
/// even one in a different process sharing the database file.
#[derive(Clone)]
pub struct Journal {
    conn: Arc<Mutex<Connection>>,
    path: Arc<PathBuf>,
}

impl std::fmt::Debug for Journal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Journal").field("path", &self.path).finish()
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Paths are stored as UTF-8 text. Refusing non-UTF-8 paths (possible on
/// Windows and Unix) beats silently storing a lossy name we can never reopen.
fn path_str(p: &Path) -> anyhow::Result<&str> {
    p.to_str()
        .with_context(|| format!("path is not valid UTF-8: {}", p.display()))
}

fn conversion_err(msg: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, msg.into())
}

fn parse_session_id(s: &str) -> rusqlite::Result<SessionId> {
    s.parse()
        .map_err(|e| conversion_err(format!("bad session id {s}: {e}")))
}

const SEGMENT_COLS: &str = "g.session_id, g.idx, g.state, g.path, g.events_path, g.start_hns, \
     g.duration_hns, g.size_bytes, g.sha256, g.recovered, g.upload_id, g.attempts, g.last_error";

fn segment_from_row(r: &Row<'_>) -> rusqlite::Result<SegmentRow> {
    let session_id = parse_session_id(&r.get::<_, String>(0)?)?;
    let index: SegmentIndex = r.get(1)?;
    let state_s: String = r.get(2)?;
    let state = SegmentState::parse(&state_s)
        .ok_or_else(|| conversion_err(format!("unknown segment state {state_s}")))?;
    let sha256: Option<String> = r.get(8)?;
    let info = match sha256 {
        Some(sha256) => Some(SegmentInfo {
            session_id,
            index,
            start_hns: r.get(5)?,
            duration_hns: r.get(6)?,
            size_bytes: r.get::<_, i64>(7)? as u64,
            sha256,
            recovered: r.get::<_, i64>(9)? != 0,
        }),
        None => None,
    };
    Ok(SegmentRow {
        session_id,
        index,
        state,
        path: PathBuf::from(r.get::<_, String>(3)?),
        events_path: PathBuf::from(r.get::<_, String>(4)?),
        info,
        upload_id: r.get(10)?,
        attempts: r.get(11)?,
        last_error: r.get(12)?,
    })
}

const SESSION_COLS: &str = "meta, state, dir, registered";

fn session_from_row(r: &Row<'_>) -> rusqlite::Result<SessionRow> {
    let meta_s: String = r.get(0)?;
    let meta: SessionMeta = serde_json::from_str(&meta_s)
        .map_err(|e| conversion_err(format!("bad session meta: {e}")))?;
    let state_s: String = r.get(1)?;
    let state = SessionState::parse(&state_s)
        .ok_or_else(|| conversion_err(format!("unknown session state {state_s}")))?;
    Ok(SessionRow {
        meta,
        state,
        dir: PathBuf::from(r.get::<_, String>(2)?),
        registered: r.get::<_, i64>(3)? != 0,
    })
}

fn segment_state(
    tx: &Transaction<'_>,
    id: SessionId,
    index: SegmentIndex,
) -> anyhow::Result<SegmentState> {
    let s: Option<String> = tx
        .query_row(
            "SELECT state FROM segments WHERE session_id = ?1 AND idx = ?2",
            params![id.to_string(), index],
            |r| r.get(0),
        )
        .optional()?;
    let s = s.ok_or(JournalError::SegmentNotFound { session: id, index })?;
    SegmentState::parse(&s).with_context(|| format!("unknown segment state {s}"))
}

impl Journal {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
        let mut conn =
            Connection::open(path).with_context(|| format!("open journal {}", path.display()))?;
        conn.busy_timeout(Duration::from_secs(10))?;
        let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        anyhow::ensure!(
            mode.eq_ignore_ascii_case("wal"),
            "journal {} could not enter WAL mode (got {mode})",
            path.display()
        );
        // FULL: every commit is fsynced, including in WAL mode. NORMAL would
        // let a power loss roll back a committed `sealed` transition.
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        migrate(&mut conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            path: Arc::new(path.to_path_buf()),
        })
    }

    /// Location of the database file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        // A panic while holding the lock drops any open rusqlite Transaction,
        // which rolls it back, so the connection is consistent and safe to reuse.
        self.conn.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Run `f` in an IMMEDIATE transaction and commit if it succeeds.
    fn write<T>(&self, f: impl FnOnce(&Transaction<'_>) -> anyhow::Result<T>) -> anyhow::Result<T> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// Check the state machine and move a segment to `to`, then run `extra`
    /// in the same transaction. `extra` gets the previous state.
    fn transition(
        &self,
        id: SessionId,
        index: SegmentIndex,
        to: SegmentState,
        extra: impl FnOnce(&Transaction<'_>, SegmentState) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        self.write(|tx| {
            let from = segment_state(tx, id, index)?;
            if !from.can_transition_to(to) {
                return Err(JournalError::IllegalTransition {
                    session: id,
                    index,
                    from,
                    to,
                }
                .into());
            }
            tx.execute(
                "UPDATE segments SET state = ?3, updated_ms = ?4 WHERE session_id = ?1 AND idx = ?2",
                params![id.to_string(), index, to.as_str(), now_ms()],
            )?;
            extra(tx, from)
        })
    }

    pub fn create_session(&self, meta: &SessionMeta, dir: &Path) -> anyhow::Result<()> {
        let meta_json = serde_json::to_string(meta)?;
        let dir = path_str(dir)?;
        self.write(|tx| {
            tx.execute(
                "INSERT INTO sessions (id, started_at, meta, state, dir, registered, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6)",
                params![
                    meta.session_id.to_string(),
                    meta.started_at,
                    meta_json,
                    SessionState::Recording.as_str(),
                    dir,
                    now_ms()
                ],
            )
            .with_context(|| format!("create session {}", meta.session_id))?;
            Ok(())
        })
    }

    pub fn set_session_state(&self, id: SessionId, state: SessionState) -> anyhow::Result<()> {
        self.write(|tx| {
            let n = tx.execute(
                "UPDATE sessions SET state = ?2, updated_ms = ?3 WHERE id = ?1",
                params![id.to_string(), state.as_str(), now_ms()],
            )?;
            anyhow::ensure!(n == 1, JournalError::SessionNotFound(id));
            Ok(())
        })
    }

    /// Mark a session `Interrupted` and log an event about it in one
    /// transaction, so a crash during recovery can neither lose the event
    /// nor log it twice. Returns the event id.
    pub fn interrupt_session(
        &self,
        id: SessionId,
        kind: &str,
        detail: &serde_json::Value,
    ) -> anyhow::Result<i64> {
        let detail = serde_json::to_string(detail)?;
        self.write(|tx| {
            let n = tx.execute(
                "UPDATE sessions SET state = ?2, updated_ms = ?3 WHERE id = ?1",
                params![id.to_string(), SessionState::Interrupted.as_str(), now_ms()],
            )?;
            anyhow::ensure!(n == 1, JournalError::SessionNotFound(id));
            insert_event(tx, id, kind, &detail)
        })
    }

    pub fn mark_session_registered(&self, id: SessionId) -> anyhow::Result<()> {
        self.write(|tx| {
            let n = tx.execute(
                "UPDATE sessions SET registered = 1, updated_ms = ?2 WHERE id = ?1",
                params![id.to_string(), now_ms()],
            )?;
            anyhow::ensure!(n == 1, JournalError::SessionNotFound(id));
            Ok(())
        })
    }

    pub fn session(&self, id: SessionId) -> anyhow::Result<Option<SessionRow>> {
        let conn = self.lock();
        Ok(conn
            .query_row(
                &format!("SELECT {SESSION_COLS} FROM sessions WHERE id = ?1"),
                params![id.to_string()],
                session_from_row,
            )
            .optional()?)
    }

    /// All sessions, oldest first.
    pub fn sessions(&self) -> anyhow::Result<Vec<SessionRow>> {
        let conn = self.lock();
        let mut st = conn.prepare(&format!(
            "SELECT {SESSION_COLS} FROM sessions ORDER BY started_at, id"
        ))?;
        let rows = st.query_map([], session_from_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn begin_segment(
        &self,
        id: SessionId,
        index: SegmentIndex,
        path: &Path,
        events_path: &Path,
    ) -> anyhow::Result<()> {
        let (path, events_path) = (path_str(path)?, path_str(events_path)?);
        self.write(|tx| {
            let exists: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM sessions WHERE id = ?1)",
                params![id.to_string()],
                |r| r.get(0),
            )?;
            anyhow::ensure!(exists, JournalError::SessionNotFound(id));
            tx.execute(
                "INSERT INTO segments (session_id, idx, state, path, events_path, updated_ms)
                 VALUES (?1, ?2, 'recording', ?3, ?4, ?5)",
                params![id.to_string(), index, path, events_path, now_ms()],
            )
            .with_context(|| format!("begin segment {id}/{index}"))?;
            Ok(())
        })
    }

    pub fn seal_segment(&self, info: &SegmentInfo) -> anyhow::Result<()> {
        let size = i64::try_from(info.size_bytes).context("segment size out of range")?;
        self.transition(
            info.session_id,
            info.index,
            SegmentState::Sealed,
            |tx, _| {
                tx.execute(
                    "UPDATE segments SET start_hns = ?3, duration_hns = ?4, size_bytes = ?5,
                     sha256 = ?6, recovered = ?7, last_error = NULL
                 WHERE session_id = ?1 AND idx = ?2",
                    params![
                        info.session_id.to_string(),
                        info.index,
                        info.start_hns,
                        info.duration_hns,
                        size,
                        info.sha256,
                        info.recovered
                    ],
                )?;
                Ok(())
            },
        )
    }

    /// Tombstone a segment. Legal from `Recording` (crash) and from
    /// `Sealed`/`Uploading`/`Uploaded` (terminal failure). The reason goes
    /// to `last_error`; recorded parts are cleared.
    pub fn mark_lost(
        &self,
        id: SessionId,
        index: SegmentIndex,
        reason: &str,
    ) -> anyhow::Result<()> {
        self.transition(id, index, SegmentState::Lost, |tx, _| {
            tx.execute(
                "UPDATE segments SET last_error = ?3 WHERE session_id = ?1 AND idx = ?2",
                params![id.to_string(), index, reason],
            )?;
            delete_parts(tx, id, index)
        })
    }

    /// [`Journal::mark_lost`] plus a `segment_lost` event with detail
    /// `{"index": n, "reason": "..."}`, in one transaction so the server is
    /// told about exactly the tombstones the journal holds. Returns the event id.
    pub fn mark_lost_with_event(
        &self,
        id: SessionId,
        index: SegmentIndex,
        reason: &str,
    ) -> anyhow::Result<i64> {
        let detail = serde_json::json!({ "index": index, "reason": reason }).to_string();
        let mut event_id = 0;
        self.transition(id, index, SegmentState::Lost, |tx, _| {
            tx.execute(
                "UPDATE segments SET last_error = ?3 WHERE session_id = ?1 AND idx = ?2",
                params![id.to_string(), index, reason],
            )?;
            delete_parts(tx, id, index)?;
            event_id = insert_event(tx, id, "segment_lost", &detail)?;
            Ok(())
        })?;
        Ok(event_id)
    }

    /// `Sealed -> Uploading`, or `Uploading -> Uploading` to resume. If the
    /// upload id changes, parts recorded under the old id are discarded.
    pub fn start_upload(
        &self,
        id: SessionId,
        index: SegmentIndex,
        upload_id: &str,
    ) -> anyhow::Result<()> {
        self.transition(id, index, SegmentState::Uploading, |tx, _| {
            let old: Option<String> = tx.query_row(
                "SELECT upload_id FROM segments WHERE session_id = ?1 AND idx = ?2",
                params![id.to_string(), index],
                |r| r.get(0),
            )?;
            if old.as_deref() != Some(upload_id) {
                delete_parts(tx, id, index)?;
            }
            tx.execute(
                "UPDATE segments SET upload_id = ?3 WHERE session_id = ?1 AND idx = ?2",
                params![id.to_string(), index, upload_id],
            )?;
            Ok(())
        })
    }

    /// Record (or overwrite) a completed part. Only legal while `Uploading`.
    pub fn record_part(
        &self,
        id: SessionId,
        index: SegmentIndex,
        part: &PartRow,
    ) -> anyhow::Result<()> {
        let size = i64::try_from(part.size).context("part size out of range")?;
        self.write(|tx| {
            let state = segment_state(tx, id, index)?;
            if state != SegmentState::Uploading {
                return Err(JournalError::NotUploading {
                    session: id,
                    index,
                    state,
                }
                .into());
            }
            tx.execute(
                "INSERT INTO parts (session_id, idx, part_number, etag, size)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (session_id, idx, part_number)
                 DO UPDATE SET etag = excluded.etag, size = excluded.size",
                params![id.to_string(), index, part.part_number, part.etag, size],
            )?;
            Ok(())
        })
    }

    /// Recorded parts, by part number.
    pub fn parts(&self, id: SessionId, index: SegmentIndex) -> anyhow::Result<Vec<PartRow>> {
        let conn = self.lock();
        let mut st = conn.prepare(
            "SELECT part_number, etag, size FROM parts
             WHERE session_id = ?1 AND idx = ?2 ORDER BY part_number",
        )?;
        let rows = st.query_map(params![id.to_string(), index], |r| {
            Ok(PartRow {
                part_number: r.get(0)?,
                etag: r.get(1)?,
                size: r.get::<_, i64>(2)? as u64,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// `Uploading -> Uploaded`, or `Sealed -> Uploaded` when the server
    /// reports it already has this exact segment.
    pub fn mark_uploaded(&self, id: SessionId, index: SegmentIndex) -> anyhow::Result<()> {
        self.transition(id, index, SegmentState::Uploaded, |tx, _| {
            tx.execute(
                "UPDATE segments SET last_error = NULL WHERE session_id = ?1 AND idx = ?2",
                params![id.to_string(), index],
            )?;
            Ok(())
        })
    }

    pub fn mark_verified(&self, id: SessionId, index: SegmentIndex) -> anyhow::Result<()> {
        self.transition(id, index, SegmentState::Verified, |_, _| Ok(()))
    }

    /// Upload failed hard (e.g. upload id expired): back to `sealed`, parts cleared.
    /// Also legal from `Uploaded` (server verification failed). Counts as an attempt.
    pub fn reset_upload(
        &self,
        id: SessionId,
        index: SegmentIndex,
        error: &str,
    ) -> anyhow::Result<()> {
        self.transition(id, index, SegmentState::Sealed, |tx, from| {
            // Recording -> Sealed is legal for sealing, never for a reset.
            if from == SegmentState::Recording {
                return Err(JournalError::IllegalTransition {
                    session: id,
                    index,
                    from,
                    to: SegmentState::Sealed,
                }
                .into());
            }
            tx.execute(
                "UPDATE segments SET upload_id = NULL, attempts = attempts + 1, last_error = ?3
                 WHERE session_id = ?1 AND idx = ?2",
                params![id.to_string(), index, error],
            )?;
            delete_parts(tx, id, index)
        })
    }

    /// A retryable failure: bump `attempts`, store the error, keep the state.
    pub fn record_attempt_error(
        &self,
        id: SessionId,
        index: SegmentIndex,
        error: &str,
    ) -> anyhow::Result<()> {
        self.write(|tx| {
            let n = tx.execute(
                "UPDATE segments SET attempts = attempts + 1, last_error = ?3, updated_ms = ?4
                 WHERE session_id = ?1 AND idx = ?2",
                params![id.to_string(), index, error, now_ms()],
            )?;
            anyhow::ensure!(n == 1, JournalError::SegmentNotFound { session: id, index });
            Ok(())
        })
    }

    pub fn segment(
        &self,
        id: SessionId,
        index: SegmentIndex,
    ) -> anyhow::Result<Option<SegmentRow>> {
        let conn = self.lock();
        Ok(conn
            .query_row(
                &format!(
                    "SELECT {SEGMENT_COLS} FROM segments g WHERE g.session_id = ?1 AND g.idx = ?2"
                ),
                params![id.to_string(), index],
                segment_from_row,
            )
            .optional()?)
    }

    /// All segments of a session, by index.
    pub fn segments(&self, id: SessionId) -> anyhow::Result<Vec<SegmentRow>> {
        let conn = self.lock();
        let mut st = conn.prepare(&format!(
            "SELECT {SEGMENT_COLS} FROM segments g WHERE g.session_id = ?1 ORDER BY g.idx"
        ))?;
        let rows = st.query_map(params![id.to_string()], segment_from_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Segments in `sealed`, `uploading` or `uploaded`, oldest first, across all sessions.
    pub fn pending_uploads(&self) -> anyhow::Result<Vec<SegmentRow>> {
        let conn = self.lock();
        let mut st = conn.prepare(&format!(
            "SELECT {SEGMENT_COLS} FROM segments g JOIN sessions s ON s.id = g.session_id
             WHERE g.state IN ('sealed', 'uploading', 'uploaded')
             ORDER BY s.started_at, s.id, g.idx"
        ))?;
        let rows = st.query_map([], segment_from_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Append a client-side event (crash recovered, encoder fallback, ...) to
    /// forward to the server. Returns its id.
    pub fn log_event(
        &self,
        id: SessionId,
        kind: &str,
        detail: &serde_json::Value,
    ) -> anyhow::Result<i64> {
        let detail = serde_json::to_string(detail)?;
        self.write(|tx| insert_event(tx, id, kind, &detail))
    }

    /// Events not yet acknowledged by the server, oldest first.
    pub fn unsent_events(
        &self,
    ) -> anyhow::Result<Vec<(i64, SessionId, String, serde_json::Value)>> {
        let conn = self.lock();
        let mut st = conn.prepare(
            "SELECT id, session_id, kind, detail FROM events WHERE sent = 0 ORDER BY id",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get(0)?,
                parse_session_id(&r.get::<_, String>(1)?)?,
                r.get(2)?,
                parse_detail(&r.get::<_, String>(3)?)?,
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Idempotent: marking an already-sent event again is not an error.
    pub fn mark_event_sent(&self, event_id: i64) -> anyhow::Result<()> {
        self.write(|tx| {
            let n = tx.execute(
                "UPDATE events SET sent = 1 WHERE id = ?1",
                params![event_id],
            )?;
            anyhow::ensure!(n == 1, "event {event_id} not found");
            Ok(())
        })
    }

    /// Events of one session (sent or not), oldest first: `(id, kind, detail)`.
    pub fn events(&self, id: SessionId) -> anyhow::Result<Vec<(i64, String, serde_json::Value)>> {
        let conn = self.lock();
        let mut st =
            conn.prepare("SELECT id, kind, detail FROM events WHERE session_id = ?1 ORDER BY id")?;
        let rows = st.query_map(params![id.to_string()], |r| {
            Ok((r.get(0)?, r.get(1)?, parse_detail(&r.get::<_, String>(2)?)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}

fn parse_detail(s: &str) -> rusqlite::Result<serde_json::Value> {
    serde_json::from_str(s).map_err(|e| conversion_err(format!("bad event detail: {e}")))
}

fn insert_event(
    tx: &Transaction<'_>,
    id: SessionId,
    kind: &str,
    detail: &str,
) -> anyhow::Result<i64> {
    tx.execute(
        "INSERT INTO events (session_id, kind, detail, created_ms) VALUES (?1, ?2, ?3, ?4)",
        params![id.to_string(), kind, detail, now_ms()],
    )
    .with_context(|| format!("log event {kind} for session {id}"))?;
    Ok(tx.last_insert_rowid())
}

fn delete_parts(tx: &Transaction<'_>, id: SessionId, index: SegmentIndex) -> anyhow::Result<()> {
    tx.execute(
        "DELETE FROM parts WHERE session_id = ?1 AND idx = ?2",
        params![id.to_string(), index],
    )?;
    Ok(())
}

fn migrate(conn: &mut Connection) -> anyhow::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let supported = MIGRATIONS.len() as i64;
    if version > supported {
        return Err(JournalError::SchemaTooNew {
            found: version,
            supported,
        }
        .into());
    }
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(version.max(0) as usize) {
        tx.execute_batch(sql)
            .with_context(|| format!("journal migration {}", i + 1))?;
    }
    if version < supported {
        // PRAGMA does not take bound parameters; `supported` is a constant.
        tx.execute_batch(&format!("PRAGMA user_version = {supported}"))?;
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::VideoCodec;

    fn meta(started_at: &str) -> SessionMeta {
        SessionMeta {
            session_id: SessionId::new(),
            started_at: started_at.into(),
            device_name: "test".into(),
            os_version: "test".into(),
            width: 640,
            height: 360,
            fps: 30,
            video_codec: VideoCodec::H264,
            encoder_name: "x264".into(),
            hardware_encoder: false,
            audio: true,
            input_events: true,
            segment_target_hns: 60 * crate::model::HNS_PER_SEC,
        }
    }

    fn info(id: SessionId, index: SegmentIndex) -> SegmentInfo {
        SegmentInfo {
            session_id: id,
            index,
            start_hns: i64::from(index) * 10,
            duration_hns: 10,
            size_bytes: 1234,
            sha256: "ab".repeat(32),
            recovered: false,
        }
    }

    fn part(n: u32) -> PartRow {
        PartRow {
            part_number: n,
            etag: format!("e{n}"),
            size: 10,
        }
    }

    fn setup() -> (tempfile::TempDir, Journal, SessionId) {
        let dir = tempfile::tempdir().unwrap();
        let j = Journal::open(&dir.path().join("j.db")).unwrap();
        let m = meta("2026-01-01T00:00:00Z");
        j.create_session(&m, &dir.path().join("s")).unwrap();
        (dir, j, m.session_id)
    }

    fn begin(j: &Journal, id: SessionId, i: SegmentIndex) {
        j.begin_segment(
            id,
            i,
            Path::new(&format!("seg{i}.mp4")),
            Path::new(&format!("seg{i}.jsonl")),
        )
        .unwrap();
    }

    fn illegal(r: anyhow::Result<()>) -> bool {
        matches!(
            r.unwrap_err().downcast_ref::<JournalError>(),
            Some(JournalError::IllegalTransition { .. })
        )
    }

    #[test]
    fn pragmas_and_schema() {
        let (dir, j, _) = setup();
        {
            let c = j.lock();
            let mode: String = c
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .unwrap();
            assert_eq!(mode, "wal");
            let sync: i64 = c.query_row("PRAGMA synchronous", [], |r| r.get(0)).unwrap();
            assert_eq!(sync, 2); // FULL
            let fk: i64 = c
                .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
                .unwrap();
            assert_eq!(fk, 1);
            let v: i64 = c
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(v, MIGRATIONS.len() as i64);
        }
        drop(j);
        // Reopening does not re-run migrations.
        let j = Journal::open(&dir.path().join("j.db")).unwrap();
        assert_eq!(j.sessions().unwrap().len(), 1);
        drop(j);
        // A database from the future is refused.
        let c = Connection::open(dir.path().join("j.db")).unwrap();
        c.execute_batch("PRAGMA user_version = 99").unwrap();
        drop(c);
        let err = Journal::open(&dir.path().join("j.db")).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<JournalError>(),
            Some(JournalError::SchemaTooNew { found: 99, .. })
        ));
    }

    #[test]
    fn sessions_roundtrip() {
        let (dir, j, id) = setup();
        let s = j.session(id).unwrap().unwrap();
        assert_eq!(s.state, SessionState::Recording);
        assert_eq!(s.dir, dir.path().join("s"));
        assert!(!s.registered);
        j.mark_session_registered(id).unwrap();
        j.set_session_state(id, SessionState::Stopped).unwrap();
        let s = j.session(id).unwrap().unwrap();
        assert!(s.registered);
        assert_eq!(s.state, SessionState::Stopped);
        assert_eq!(s.meta.session_id, id);
        assert!(j.session(SessionId::new()).unwrap().is_none());
        assert!(j
            .set_session_state(SessionId::new(), SessionState::Stopped)
            .is_err());
        // Duplicate session id is rejected.
        assert!(j.create_session(&s.meta, dir.path()).is_err());
    }

    #[test]
    fn segment_lifecycle_and_parts() {
        let (_d, j, id) = setup();
        begin(&j, id, 0);
        assert!(j
            .begin_segment(id, 0, Path::new("x"), Path::new("y"))
            .is_err());
        assert!(j
            .begin_segment(SessionId::new(), 0, Path::new("x"), Path::new("y"))
            .is_err());
        let r = j.segment(id, 0).unwrap().unwrap();
        assert_eq!(r.state, SegmentState::Recording);
        assert_eq!(r.info, None);
        assert_eq!(r.path, PathBuf::from("seg0.mp4"));

        // Cannot upload, verify or reset before sealing.
        assert!(illegal(j.start_upload(id, 0, "u1")));
        assert!(illegal(j.mark_verified(id, 0)));
        assert!(illegal(j.reset_upload(id, 0, "x")));
        assert!(j.record_part(id, 0, &part(1)).is_err());

        j.seal_segment(&info(id, 0)).unwrap();
        assert!(illegal(j.seal_segment(&info(id, 0))));
        assert_eq!(j.segment(id, 0).unwrap().unwrap().info, Some(info(id, 0)));

        j.start_upload(id, 0, "u1").unwrap();
        for n in [2u32, 1, 2] {
            j.record_part(id, 0, &part(n)).unwrap();
        }
        let numbers: Vec<_> = j
            .parts(id, 0)
            .unwrap()
            .iter()
            .map(|p| p.part_number)
            .collect();
        assert_eq!(numbers, vec![1, 2]);
        // Resuming with the same upload id keeps parts; a new id drops them.
        j.start_upload(id, 0, "u1").unwrap();
        assert_eq!(j.parts(id, 0).unwrap().len(), 2);
        j.start_upload(id, 0, "u2").unwrap();
        assert!(j.parts(id, 0).unwrap().is_empty());

        j.record_part(id, 0, &part(1)).unwrap();
        j.record_attempt_error(id, 0, "timeout").unwrap();
        j.reset_upload(id, 0, "expired").unwrap();
        let r = j.segment(id, 0).unwrap().unwrap();
        assert_eq!(r.state, SegmentState::Sealed);
        assert_eq!(r.upload_id, None);
        assert_eq!(r.attempts, 2);
        assert_eq!(r.last_error.as_deref(), Some("expired"));
        assert!(j.parts(id, 0).unwrap().is_empty());

        j.start_upload(id, 0, "u3").unwrap();
        j.mark_uploaded(id, 0).unwrap();
        j.mark_verified(id, 0).unwrap();
        assert!(illegal(j.mark_lost(id, 0, "x")));
        assert!(illegal(j.reset_upload(id, 0, "x")));
        assert_eq!(
            j.segment(id, 0).unwrap().unwrap().state,
            SegmentState::Verified
        );

        // Sealed -> Uploaded (server already had it), then terminal Lost.
        begin(&j, id, 1);
        j.seal_segment(&info(id, 1)).unwrap();
        j.mark_uploaded(id, 1).unwrap();
        j.mark_lost(id, 1, "server rejected").unwrap();
        let r = j.segment(id, 1).unwrap().unwrap();
        assert_eq!(r.state, SegmentState::Lost);
        assert_eq!(r.last_error.as_deref(), Some("server rejected"));
        assert!(illegal(j.seal_segment(&info(id, 1))));

        // Recording -> Lost, and Sealed/Uploading -> Lost.
        begin(&j, id, 2);
        j.mark_lost(id, 2, "crash").unwrap();
        begin(&j, id, 3);
        j.seal_segment(&info(id, 3)).unwrap();
        j.mark_lost(id, 3, "file missing").unwrap();
        begin(&j, id, 4);
        j.seal_segment(&info(id, 4)).unwrap();
        j.start_upload(id, 4, "u").unwrap();
        j.record_part(id, 4, &part(1)).unwrap();
        j.mark_lost(id, 4, "rejected").unwrap();
        assert!(j.parts(id, 4).unwrap().is_empty());
        assert!(matches!(
            j.mark_lost(id, 9, "x")
                .unwrap_err()
                .downcast_ref::<JournalError>(),
            Some(JournalError::SegmentNotFound { index: 9, .. })
        ));
        assert_eq!(j.segments(id).unwrap().len(), 5);
    }

    #[test]
    fn pending_uploads_order() {
        let dir = tempfile::tempdir().unwrap();
        let j = Journal::open(&dir.path().join("j.db")).unwrap();
        let late = meta("2026-01-02T00:00:00Z");
        let early = meta("2026-01-01T00:00:00Z");
        j.create_session(&late, dir.path()).unwrap();
        j.create_session(&early, dir.path()).unwrap();
        for m in [&late, &early] {
            for i in [1, 0, 2, 3] {
                begin(&j, m.session_id, i);
            }
            for i in [1, 0, 3] {
                j.seal_segment(&info(m.session_id, i)).unwrap();
            }
            j.start_upload(m.session_id, 3, "u").unwrap();
            j.mark_uploaded(m.session_id, 3).unwrap();
            j.mark_verified(m.session_id, 3).unwrap();
        }
        j.start_upload(early.session_id, 1, "u").unwrap();
        let got: Vec<_> = j
            .pending_uploads()
            .unwrap()
            .iter()
            .map(|r| (r.session_id, r.index, r.state))
            .collect();
        use SegmentState::*;
        assert_eq!(
            got,
            vec![
                (early.session_id, 0, Sealed),
                (early.session_id, 1, Uploading),
                (late.session_id, 0, Sealed),
                (late.session_id, 1, Sealed),
            ]
        );
        let order: Vec<_> = j
            .sessions()
            .unwrap()
            .iter()
            .map(|s| s.meta.session_id)
            .collect();
        assert_eq!(order, vec![early.session_id, late.session_id]);
    }

    #[test]
    fn events_and_interrupt() {
        let (_d, j, id) = setup();
        let a = j
            .log_event(id, "encoder_fallback", &serde_json::json!({"to": "sw"}))
            .unwrap();
        let detail = serde_json::json!({"salvaged": [0], "lost": []});
        let b = j.interrupt_session(id, "crash_recovered", &detail).unwrap();
        assert!(b > a);
        assert_eq!(
            j.session(id).unwrap().unwrap().state,
            SessionState::Interrupted
        );
        let ev = j.unsent_events().unwrap();
        assert_eq!(ev.len(), 2);
        assert_eq!(ev[1].2, "crash_recovered");
        assert_eq!(ev[1].3["salvaged"][0], 0);
        j.mark_event_sent(a).unwrap();
        j.mark_event_sent(a).unwrap();
        assert_eq!(j.unsent_events().unwrap().len(), 1);
        assert_eq!(j.events(id).unwrap().len(), 2);
        assert!(j.mark_event_sent(9999).is_err());
        assert!(j
            .log_event(SessionId::new(), "x", &serde_json::json!({}))
            .is_err());
    }

    #[test]
    fn shared_across_threads() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Journal>();
        let (_d, j, id) = setup();
        let handles: Vec<_> = (0..4u32)
            .map(|t| {
                let j = j.clone();
                std::thread::spawn(move || {
                    for i in 0..25 {
                        let idx = t * 100 + i;
                        begin(&j, id, idx);
                        j.seal_segment(&info(id, idx)).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(j.pending_uploads().unwrap().len(), 100);
    }
}
