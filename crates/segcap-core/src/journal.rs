//! Durable local record of every session and segment, in SQLite (WAL mode).
//! The journal is the single source of truth for crash recovery and for the
//! uploader. File operations always happen in this order:
//!   1. journal row inserted (`recording`)  2. file written
//!   3. file fsynced + hashed               4. journal updated (`sealed`)
//!
//! The connection runs with `synchronous=FULL`, so after any crash the
//! journal never points at a segment it thinks is sealed but whose bytes are
//! not on disk, and never loses a `begin_segment` row for a file that exists.
//!
//! Stability: the segmenter, recovery, uploader and app use the public
//! items of this module; extend them, do not change them.
//!
//! # Paths
//!
//! - Session dirs and segment paths are stored relative to the directory
//!   that holds the journal file, and resolved against it when read. Moving
//!   or renaming the whole data directory (or changing its drive letter)
//!   therefore keeps every row valid. Paths outside that directory are
//!   rejected. Rows and arguments always use absolute paths.
//!
//! # Concurrency
//!
//! - A `Journal` serializes its own calls through one connection. A second
//!   component (the uploader) should call [`Journal::open_additional`] to get
//!   its own connection, so it never waits on the segmenter's mutex. SQLite
//!   WAL allows one writer at a time; `busy_timeout` makes writers queue, and
//!   every write transaction here is a handful of statements.

use crate::events::EventsDigest;
use crate::fsutil::Absence;
use crate::model::{
    Hns, SegmentIndex, SegmentInfo, SegmentState, SessionId, SessionMeta, SessionState,
};
use anyhow::Context;
use rusqlite::{params, Connection, OptionalExtension, Row, Transaction, TransactionBehavior};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// Conventional file name of the journal inside the data directory.
pub const JOURNAL_FILE_NAME: &str = "journal.sqlite3";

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

/// What the server says it holds for a segment: the checksums and sizes
/// of its verified copies of the video file and of the events file. The
/// caller got them from the server for the purpose of the call they are
/// passed to, not from anything remembered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerCopy {
    /// Lowercase or uppercase hex.
    pub sha256: String,
    pub size_bytes: u64,
    /// `None`: the server did not say (an older server).
    pub events_sha256: Option<String>,
    pub events_size: Option<u64>,
}

/// One of the two files of a segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentFile {
    Video,
    Events,
}

/// What the journal remembers about files of a segment that were looked
/// for and certainly not there ([`Absence::Gone`]). Times are Unix
/// milliseconds on this machine's clock.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AbsenceRecord {
    /// When the video (or its session directory) was first seen gone, in
    /// the run of looks that all found it gone. Kept on a segment that
    /// was given up as lost for that reason: such a segment is taken up
    /// again if the file comes back ([`Journal::recover_lost`]).
    pub video_gone_ms: Option<i64>,
    /// When the video was last looked for and found gone.
    pub video_look_ms: Option<i64>,
    /// How long the video has been watched to be gone, in milliseconds:
    /// the time between looks that found it gone, without the stretches
    /// in which nobody looked (see [`Journal::note_gone`]).
    pub video_waited_ms: i64,
    /// The same three for the events sidecar.
    pub events_gone_ms: Option<i64>,
    pub events_look_ms: Option<i64>,
    pub events_waited_ms: i64,
    /// For a segment given up for a missing video whose place holds a
    /// file again that cannot be told from a copy in progress: when
    /// that was last looked at, and for how long its `segment_lost`
    /// event has been held back over it, counted like the waits above
    /// (see [`Journal::note_returned_undecided`]).
    pub returned_look_ms: Option<i64>,
    pub returned_waited_ms: i64,
    /// The sidecar was given up: the segment is uploaded with an empty
    /// events file declared `missing`, and an `events_lost` event says
    /// what the journal had sealed.
    pub events_lost: bool,
}

/// What [`Journal::note_gone`] returns: the wait of one file so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GoneWait {
    /// When the file was first seen gone in this run of looks (Unix ms).
    pub since_ms: i64,
    /// How much of the time since then counts as waited, in
    /// milliseconds: only time in which the file was being looked for.
    pub waited_ms: i64,
}

impl GoneWait {
    /// How much of a grace period of `grace` is left after this wait.
    /// `None`: it is over.
    pub fn left(&self, grace: Duration) -> Option<Duration> {
        grace_left(grace, self.waited_ms)
    }
}

/// How much of a grace period of `grace` is left after `waited_ms`
/// milliseconds of it, as the journal counts them. `None`: it is over.
/// A count below zero takes nothing off.
pub fn grace_left(grace: Duration, waited_ms: i64) -> Option<Duration> {
    let waited = Duration::from_millis(u64::try_from(waited_ms).unwrap_or(0));
    grace.checked_sub(waited).filter(|left| !left.is_zero())
}

/// A segment whose events sidecar was given up, with what it held at seal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventsLostRow {
    pub segment: SegmentRow,
    pub sealed: EventsDigest,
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
    #[error("path {path} is outside the journal directory {base}")]
    PathOutsideJournal { path: PathBuf, base: PathBuf },
    #[error(
        "the files of segment {session}/{index} cannot be reached right now; nothing was changed"
    )]
    FilesUnreachable {
        session: SessionId,
        index: SegmentIndex,
    },
    #[error(
        "the server does not hold the same bytes as the local files of segment {session}/{index} ({reason}); nothing was deleted"
    )]
    NotConfirmed {
        session: SessionId,
        index: SegmentIndex,
        reason: String,
    },
    #[error("a file of segment {session}/{index} could not be deleted ({reason})")]
    DeleteFailed {
        session: SessionId,
        index: SegmentIndex,
        reason: String,
    },
    #[error("segment {session}/{index} is {state:?}, a final state")]
    TerminalState {
        session: SessionId,
        index: SegmentIndex,
        state: SegmentState,
    },
}

/// One schema migration. Gets the journal's base directory so data
/// migrations can rewrite paths.
type Migration = fn(&Transaction<'_>, &Path) -> anyhow::Result<()>;

/// Schema migrations, applied in order. `PRAGMA user_version` records how
/// many have run. Append new entries; never edit an applied one.
const MIGRATIONS: &[Migration] = &[
    migrate_v1_schema,
    migrate_v2_relative_paths,
    migrate_v3_events_digest,
    migrate_v4_absence,
    migrate_v5_observed_wait,
    migrate_v6_returned_hold,
];

const SCHEMA_V1: &str = r#"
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
"#;

fn migrate_v1_schema(tx: &Transaction<'_>, _base: &Path) -> anyhow::Result<()> {
    tx.execute_batch(SCHEMA_V1)?;
    Ok(())
}

/// v1 stored absolute paths. Rewrite those under the base directory as
/// relative ones; anything else is kept verbatim (and still resolves,
/// because absolute stored paths are returned unchanged).
fn migrate_v2_relative_paths(tx: &Transaction<'_>, base: &Path) -> anyhow::Result<()> {
    let rel = |s: String| -> String {
        let p = Path::new(&s);
        if p.is_absolute() {
            stored_form(base, p).unwrap_or(s)
        } else {
            s
        }
    };
    let sessions: Vec<(String, String)> = tx
        .prepare("SELECT id, dir FROM sessions")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (id, dir) in sessions {
        tx.execute(
            "UPDATE sessions SET dir = ?2 WHERE id = ?1",
            params![id, rel(dir)],
        )?;
    }
    let segments: Vec<(String, i64, String, String)> = tx
        .prepare("SELECT session_id, idx, path, events_path FROM segments")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<_, _>>()?;
    for (id, idx, path, events) in segments {
        tx.execute(
            "UPDATE segments SET path = ?3, events_path = ?4 WHERE session_id = ?1 AND idx = ?2",
            params![id, idx, rel(path), rel(events)],
        )?;
    }
    Ok(())
}

/// v3: what the events file held when its segment was sealed, and whether
/// the uploader has pruned a verified segment's local files. Rows sealed
/// before this migration keep `NULL` digests: nothing is known about their
/// events file beyond what is on disk.
fn migrate_v3_events_digest(tx: &Transaction<'_>, _base: &Path) -> anyhow::Result<()> {
    tx.execute_batch(
        "ALTER TABLE segments ADD COLUMN events_sha256 TEXT;
         ALTER TABLE segments ADD COLUMN events_size INTEGER;
         ALTER TABLE segments ADD COLUMN events_count INTEGER;
         ALTER TABLE segments ADD COLUMN files_pruned INTEGER NOT NULL DEFAULT 0;",
    )?;
    Ok(())
}

/// v4: when a segment's files were first seen gone, and whether its
/// events sidecar was given up (see [`AbsenceRecord`]). Additive: rows
/// written before it read as "never seen gone".
fn migrate_v4_absence(tx: &Transaction<'_>, _base: &Path) -> anyhow::Result<()> {
    tx.execute_batch(
        "ALTER TABLE segments ADD COLUMN video_gone_ms INTEGER;
         ALTER TABLE segments ADD COLUMN events_gone_ms INTEGER;
         ALTER TABLE segments ADD COLUMN events_lost INTEGER NOT NULL DEFAULT 0;",
    )?;
    Ok(())
}

/// v5: the wait for a file that is gone counts only time in which it
/// was looked for: per file, when it was last looked for and how long
/// it has been waited for so far (see [`Journal::note_gone`]). Additive.
/// A wait that was running when the journal was written by an older
/// build goes on with nothing counted yet: the older build timed it by
/// the wall clock, which says nothing about how long anyone looked.
fn migrate_v5_observed_wait(tx: &Transaction<'_>, _base: &Path) -> anyhow::Result<()> {
    tx.execute_batch(
        "ALTER TABLE segments ADD COLUMN video_look_ms INTEGER;
         ALTER TABLE segments ADD COLUMN video_waited_ms INTEGER NOT NULL DEFAULT 0;
         ALTER TABLE segments ADD COLUMN events_look_ms INTEGER;
         ALTER TABLE segments ADD COLUMN events_waited_ms INTEGER NOT NULL DEFAULT 0;",
    )?;
    Ok(())
}

/// v6: for how long a `segment_lost` event has been held back over a
/// file that is back but not (yet) the sealed one (see
/// [`Journal::note_returned_undecided`]). Additive.
fn migrate_v6_returned_hold(tx: &Transaction<'_>, _base: &Path) -> anyhow::Result<()> {
    tx.execute_batch(
        "ALTER TABLE segments ADD COLUMN returned_look_ms INTEGER;
         ALTER TABLE segments ADD COLUMN returned_waited_ms INTEGER NOT NULL DEFAULT 0;",
    )?;
    Ok(())
}

/// Lexically normalize: drop `.`, fold `..` into its parent. Does not touch
/// the filesystem (so it works for paths that do not exist yet).
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(out.components().next_back(), Some(Component::Normal(_))) || !out.pop()
                {
                    out.push(c);
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn absolute_normalized(p: &Path) -> anyhow::Result<PathBuf> {
    let abs = std::path::absolute(p).with_context(|| format!("make {} absolute", p.display()))?;
    Ok(normalize(&abs))
}

/// The stored (base-relative, '/'-separated) form of an absolute normalized
/// path, or `None` if it is outside `base` or not UTF-8.
fn stored_form(base: &Path, abs: &Path) -> Option<String> {
    let rel = normalize(abs).strip_prefix(base).ok()?.to_path_buf();
    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(n) => parts.push(n.to_str()?.to_owned()),
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

/// `p` with its longest existing ancestor canonicalized (symlinks, and on
/// Windows short names and drive aliases, resolved) and the rest appended.
/// `None` if no ancestor can be canonicalized.
fn canonical_prefix(p: &Path) -> Option<PathBuf> {
    for a in p.ancestors() {
        if let Ok(c) = std::fs::canonicalize(a) {
            let rest = p.strip_prefix(a).ok()?;
            return Some(normalize(&c.join(rest)));
        }
    }
    None
}

/// Cheaply cloneable handle; internally an `Arc<Mutex<rusqlite::Connection>>`
/// so the segmenter thread and the uploader task can share one journal.
///
/// Every mutating method runs in an `IMMEDIATE` transaction, so a state
/// check and the update it guards cannot interleave with another writer,
/// even one in a different process sharing the database file.
#[derive(Clone)]
pub struct Journal {
    conn: Arc<Mutex<Connection>>,
    /// Absolute, normalized path of the database file.
    path: Arc<PathBuf>,
    /// Its directory: the root that stored paths are relative to.
    base: Arc<PathBuf>,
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
        let path = absolute_normalized(path)?;
        let base = path
            .parent()
            .context("journal path has no parent directory")?
            .to_path_buf();
        std::fs::create_dir_all(&base).with_context(|| format!("create {}", base.display()))?;
        let path = path.as_path();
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
        migrate(&mut conn, &base)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            path: Arc::new(path.to_path_buf()),
            base: Arc::new(base),
        })
    }

    /// A second, independent connection to the same database, for a
    /// component that should not share this handle's mutex (the uploader).
    pub fn open_additional(&self) -> anyhow::Result<Journal> {
        Journal::open(&self.path)
    }

    /// Location of the database file (absolute).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Directory that stored paths are relative to (absolute).
    pub fn base_dir(&self) -> &Path {
        &self.base
    }

    /// Stored form of a path we are about to write.
    fn to_stored(&self, p: &Path) -> anyhow::Result<String> {
        let abs = absolute_normalized(p)?;
        if abs.strip_prefix(self.base.as_path()).is_ok() {
            return stored_form(&self.base, &abs)
                .with_context(|| format!("path is not valid UTF-8: {}", abs.display()));
        }
        // Lexically outside: the same location may still be spelled
        // differently (a symlinked data dir, a Windows short name), so
        // compare the canonical forms where the paths exist.
        if let (Some(cb), Some(ca)) = (canonical_prefix(&self.base), canonical_prefix(&abs)) {
            if ca.strip_prefix(&cb).is_ok() {
                return stored_form(&cb, &ca)
                    .with_context(|| format!("path is not valid UTF-8: {}", abs.display()));
            }
        }
        Err(JournalError::PathOutsideJournal {
            path: abs,
            base: self.base.to_path_buf(),
        }
        .into())
    }

    /// Absolute path for a stored one. Legacy absolute values pass through.
    fn resolve(&self, stored: &Path) -> PathBuf {
        if stored.is_absolute() {
            return stored.to_path_buf();
        }
        let mut p = self.base.to_path_buf();
        if let Some(s) = stored.to_str() {
            for part in s.split('/').filter(|s| !s.is_empty()) {
                p.push(part);
            }
        }
        p
    }

    fn resolve_segment(&self, mut r: SegmentRow) -> SegmentRow {
        r.path = self.resolve(&r.path);
        r.events_path = self.resolve(&r.events_path);
        r
    }

    fn resolve_session(&self, mut r: SessionRow) -> SessionRow {
        r.dir = self.resolve(&r.dir);
        r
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
        self.transition_from(id, index, |_| true, to, extra)
    }

    /// Like [`Self::transition`], additionally restricting the source states
    /// to those accepted by `from_ok` (for operations narrower than the
    /// state machine, such as sealing, which only starts from `Recording`).
    fn transition_from(
        &self,
        id: SessionId,
        index: SegmentIndex,
        from_ok: impl FnOnce(SegmentState) -> bool,
        to: SegmentState,
        extra: impl FnOnce(&Transaction<'_>, SegmentState) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        self.write(|tx| {
            let from = segment_state(tx, id, index)?;
            if !from.can_transition_to(to) || !from_ok(from) {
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
        let dir = self.to_stored(dir)?;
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

    /// Put a session (back) into `Recording` and return the next free
    /// segment index, in one transaction. A recorder calls this before it
    /// writes anything, so pruning (which only deletes sessions that are
    /// not recording, re-checked in its own transaction) can never remove a
    /// session that is about to receive segments.
    pub fn resume_session(&self, id: SessionId) -> anyhow::Result<SegmentIndex> {
        self.write(|tx| {
            let n = tx.execute(
                "UPDATE sessions SET state = ?2, updated_ms = ?3 WHERE id = ?1",
                params![id.to_string(), SessionState::Recording.as_str(), now_ms()],
            )?;
            anyhow::ensure!(n == 1, JournalError::SessionNotFound(id));
            let next: Option<i64> = tx.query_row(
                "SELECT MAX(idx) + 1 FROM segments WHERE session_id = ?1",
                params![id.to_string()],
                |r| r.get(0),
            )?;
            Ok(SegmentIndex::try_from(next.unwrap_or(0))?)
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

    /// The server no longer knows the session (it answered 404): forget
    /// the acknowledgement so the uploader registers it again.
    pub fn clear_session_registered(&self, id: SessionId) -> anyhow::Result<()> {
        self.write(|tx| {
            let n = tx.execute(
                "UPDATE sessions SET registered = 0, updated_ms = ?2 WHERE id = ?1",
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
            .optional()?
            .map(|r| self.resolve_session(r)))
    }

    /// All sessions, oldest first.
    pub fn sessions(&self) -> anyhow::Result<Vec<SessionRow>> {
        let conn = self.lock();
        let mut st = conn.prepare(&format!(
            "SELECT {SESSION_COLS} FROM sessions ORDER BY started_at, id"
        ))?;
        let rows = st.query_map([], session_from_row)?;
        rows.map(|r| Ok(self.resolve_session(r?))).collect()
    }

    pub fn begin_segment(
        &self,
        id: SessionId,
        index: SegmentIndex,
        path: &Path,
        events_path: &Path,
    ) -> anyhow::Result<()> {
        let (path, events_path) = (self.to_stored(path)?, self.to_stored(events_path)?);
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

    /// `Recording -> Sealed` only: a sealed segment's facts never change.
    ///
    /// Also records the size, SHA-256 and event count of the segment's
    /// events file as it is right now (the caller has finished and fsynced
    /// it), so the uploader can later tell whether the sidecar it sends is
    /// the one that was sealed. No file, or a file that cannot be read,
    /// records nothing; sealing never fails because of the sidecar.
    pub fn seal_segment(&self, info: &SegmentInfo) -> anyhow::Result<()> {
        let size = i64::try_from(info.size_bytes).context("segment size out of range")?;
        let events = match self.segment(info.session_id, info.index)? {
            Some(row) => match crate::events::digest_file(&row.events_path) {
                Ok(d) => d.map(|d| d.0),
                Err(e) => {
                    tracing::warn!(path = %row.events_path.display(), error = %e, "events file unreadable at seal");
                    None
                }
            },
            None => None,
        };
        let events_size = events
            .as_ref()
            .map(|d| i64::try_from(d.size_bytes))
            .transpose()
            .context("events size out of range")?;
        let events_count = events.as_ref().map(|d| d.count as i64);
        let events_sha = events.map(|d| d.sha256);
        self.transition_from(
            info.session_id,
            info.index,
            |s| s == SegmentState::Recording,
            SegmentState::Sealed,
            |tx, _| {
                tx.execute(
                    "UPDATE segments SET start_hns = ?3, duration_hns = ?4, size_bytes = ?5,
                     sha256 = ?6, recovered = ?7, last_error = NULL,
                     events_sha256 = ?8, events_size = ?9, events_count = ?10
                 WHERE session_id = ?1 AND idx = ?2",
                    params![
                        info.session_id.to_string(),
                        info.index,
                        info.start_hns,
                        info.duration_hns,
                        size,
                        info.sha256,
                        info.recovered,
                        events_sha,
                        events_size,
                        events_count
                    ],
                )?;
                Ok(())
            },
        )
    }

    /// Tombstone a segment. Legal from `Recording` (crash) and from
    /// `Sealed`/`Uploading`/`Uploaded` (terminal failure). The reason goes
    /// to `last_error`; recorded parts are cleared. This tombstone is
    /// final: see [`Journal::mark_lost_absent`] for the one that is not.
    pub fn mark_lost(
        &self,
        id: SessionId,
        index: SegmentIndex,
        reason: &str,
    ) -> anyhow::Result<()> {
        self.transition(id, index, SegmentState::Lost, |tx, _| {
            tx.execute(
                "UPDATE segments SET last_error = ?3, video_gone_ms = NULL,
                        video_look_ms = NULL, video_waited_ms = 0
                 WHERE session_id = ?1 AND idx = ?2",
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
                "UPDATE segments SET last_error = ?3, video_gone_ms = NULL,
                        video_look_ms = NULL, video_waited_ms = 0
                 WHERE session_id = ?1 AND idx = ?2",
                params![id.to_string(), index, reason],
            )?;
            delete_parts(tx, id, index)?;
            event_id = insert_event(tx, id, "segment_lost", &detail)?;
            Ok(())
        })?;
        Ok(event_id)
    }

    /// [`Journal::mark_lost_with_event`] for a segment given up because
    /// its video file (or its whole session directory) is not there. The
    /// time it was first seen gone stays on the row (now, if none was
    /// recorded), which marks the tombstone as one that
    /// [`Journal::recover_lost`] may take back if the file returns.
    /// Returns the event id.
    pub fn mark_lost_absent(
        &self,
        id: SessionId,
        index: SegmentIndex,
        reason: &str,
    ) -> anyhow::Result<i64> {
        let detail = serde_json::json!({ "index": index, "reason": reason }).to_string();
        let mut event_id = 0;
        self.transition(id, index, SegmentState::Lost, |tx, _| {
            tx.execute(
                "UPDATE segments SET last_error = ?3,
                        video_gone_ms = COALESCE(video_gone_ms, ?4),
                        video_look_ms = NULL, video_waited_ms = 0,
                        returned_look_ms = NULL, returned_waited_ms = 0
                 WHERE session_id = ?1 AND idx = ?2",
                params![id.to_string(), index, reason, now_ms()],
            )?;
            delete_parts(tx, id, index)?;
            event_id = insert_event(tx, id, "segment_lost", &detail)?;
            Ok(())
        })?;
        Ok(event_id)
    }

    /// What the journal remembers about missing files of a segment.
    pub fn absence(&self, id: SessionId, index: SegmentIndex) -> anyhow::Result<AbsenceRecord> {
        let conn = self.lock();
        let row = conn
            .query_row(
                "SELECT video_gone_ms, events_gone_ms, events_lost,
                        video_look_ms, video_waited_ms, events_look_ms, events_waited_ms,
                        returned_look_ms, returned_waited_ms
                 FROM segments WHERE session_id = ?1 AND idx = ?2",
                params![id.to_string(), index],
                |r| {
                    Ok(AbsenceRecord {
                        video_gone_ms: r.get(0)?,
                        events_gone_ms: r.get(1)?,
                        events_lost: r.get::<_, i64>(2)? != 0,
                        video_look_ms: r.get(3)?,
                        video_waited_ms: r.get(4)?,
                        events_look_ms: r.get(5)?,
                        events_waited_ms: r.get(6)?,
                        returned_look_ms: r.get(7)?,
                        returned_waited_ms: r.get(8)?,
                    })
                },
            )
            .optional()?;
        Ok(row.ok_or(JournalError::SegmentNotFound { session: id, index })?)
    }

    /// Record that `file` of a segment was looked for and is certainly
    /// not there, and return how long it has been waited for.
    ///
    /// The first such look since the file was last seen (or since its
    /// absence was last in doubt, see [`Journal::clear_gone`]) starts
    /// the wait: nothing is waited yet. Every later look adds the time
    /// since the look before it, but never more than `max_gap`: a look
    /// vouches for the file being gone at that moment, and two looks
    /// vouch for the time between them only if they are close together.
    /// So the wait counts time in which the file was looked for, and
    /// not (beyond one `max_gap`) a stretch in which nobody looked: the
    /// process was not running, the machine was off or asleep, or the
    /// clock was set forward. A clock that was set back adds nothing.
    pub fn note_gone(
        &self,
        id: SessionId,
        index: SegmentIndex,
        file: SegmentFile,
        max_gap: Duration,
    ) -> anyhow::Result<GoneWait> {
        self.note_gone_at(id, index, file, max_gap, now_ms())
    }

    fn note_gone_at(
        &self,
        id: SessionId,
        index: SegmentIndex,
        file: SegmentFile,
        max_gap: Duration,
        now: i64,
    ) -> anyhow::Result<GoneWait> {
        let (gone, look, waited) = gone_columns(file);
        let max_gap = i64::try_from(max_gap.as_millis()).unwrap_or(i64::MAX);
        self.write(|tx| {
            let row: Option<(Option<i64>, Option<i64>, i64)> = tx
                .query_row(
                    &format!(
                        "SELECT {gone}, {look}, {waited} FROM segments
                         WHERE session_id = ?1 AND idx = ?2"
                    ),
                    params![id.to_string(), index],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let (since, last, so_far) =
                row.ok_or(JournalError::SegmentNotFound { session: id, index })?;
            let wait = match since {
                None => GoneWait {
                    since_ms: now,
                    waited_ms: 0,
                },
                Some(since) => {
                    // No look on record (a wait begun by an older
                    // build), or one in the future: nothing to add.
                    let gap = last.map_or(0, |l| now.saturating_sub(l)).clamp(0, max_gap);
                    GoneWait {
                        // A start in the future: the clock was set back.
                        since_ms: since.min(now),
                        waited_ms: so_far.max(0).saturating_add(gap),
                    }
                }
            };
            tx.execute(
                &format!(
                    "UPDATE segments SET {gone} = ?3, {look} = ?4, {waited} = ?5
                     WHERE session_id = ?1 AND idx = ?2"
                ),
                params![id.to_string(), index, wait.since_ms, now, wait.waited_ms],
            )?;
            Ok(wait)
        })
    }

    /// Forget that `file` of a segment was seen gone: it is there again,
    /// or it cannot be told any more whether it is (its storage is away).
    /// The next [`Journal::note_gone`] starts a new wait. Returns whether
    /// anything was recorded.
    pub fn clear_gone(
        &self,
        id: SessionId,
        index: SegmentIndex,
        file: SegmentFile,
    ) -> anyhow::Result<bool> {
        let (gone, look, waited) = gone_columns(file);
        self.write(|tx| {
            let n = tx.execute(
                &format!(
                    "UPDATE segments SET {gone} = NULL, {look} = NULL, {waited} = 0
                     WHERE session_id = ?1 AND idx = ?2 AND {gone} IS NOT NULL"
                ),
                params![id.to_string(), index],
            )?;
            Ok(n == 1)
        })
    }

    /// Record a look at a segment that was given up for a missing video
    /// ([`Journal::mark_lost_absent`]) and found a file in its place
    /// that is not the sealed one and may yet become it (a copy in
    /// progress): its `segment_lost` event is held back meanwhile.
    /// Returns for how long that has been so, in milliseconds, counted
    /// like [`Journal::note_gone`] counts a wait: each look adds the
    /// time since the look before it, and at most `max_gap`.
    ///
    /// The count belongs to the tombstone, not to the file as it is
    /// now: it goes on across restarts and whatever happens to the
    /// file (it grows, it is touched, it disappears and comes back),
    /// so the event cannot be held back for ever. It ends with the
    /// tombstone ([`Journal::recover_lost`]). Refused for any other row.
    pub fn note_returned_undecided(
        &self,
        id: SessionId,
        index: SegmentIndex,
        max_gap: Duration,
    ) -> anyhow::Result<i64> {
        self.note_returned_undecided_at(id, index, max_gap, now_ms())
    }

    fn note_returned_undecided_at(
        &self,
        id: SessionId,
        index: SegmentIndex,
        max_gap: Duration,
        now: i64,
    ) -> anyhow::Result<i64> {
        let max_gap = i64::try_from(max_gap.as_millis()).unwrap_or(i64::MAX);
        self.write(|tx| {
            let row: Option<(Option<i64>, i64)> = tx
                .query_row(
                    "SELECT returned_look_ms, returned_waited_ms FROM segments
                     WHERE session_id = ?1 AND idx = ?2 AND state = 'lost'
                       AND video_gone_ms IS NOT NULL",
                    params![id.to_string(), index],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((last, so_far)) = row else {
                anyhow::bail!("segment {id}/{index} was not given up for a missing file");
            };
            let gap = last.map_or(0, |l| now.saturating_sub(l)).clamp(0, max_gap);
            let waited = so_far.max(0).saturating_add(gap);
            tx.execute(
                "UPDATE segments SET returned_look_ms = ?3, returned_waited_ms = ?4
                 WHERE session_id = ?1 AND idx = ?2",
                params![id.to_string(), index, now, waited],
            )?;
            Ok(waited)
        })
    }

    /// Give up the events sidecar of a segment that is waiting to be
    /// uploaded: the row is flagged ([`AbsenceRecord::events_lost`]) and,
    /// in the same transaction, one `events_lost` event is logged with
    /// detail `{"index", "sealed_count", "sealed_size", "sealed_sha256"}`:
    /// what the journal recorded of the file when the segment was sealed.
    /// That record itself stays, so pruning still knows which events the
    /// server would have to hold. The event is logged by the call that
    /// sets the flag and by no other, so a segment has one such event
    /// per time its sidecar is given up: a second one only after the
    /// first was taken back ([`Journal::mark_uploaded_events_found`]).
    /// Returns whether the flag was set by this call. Refused for a
    /// segment without a seal-time record of a non-empty events file:
    /// nothing is known to be lost then.
    pub fn mark_events_lost(&self, id: SessionId, index: SegmentIndex) -> anyhow::Result<bool> {
        let sealed = self.events_digest(id, index)?;
        let Some(sealed) = sealed.filter(|d| d.size_bytes > 0) else {
            anyhow::bail!("segment {id}/{index} has no sealed events to give up");
        };
        self.write(|tx| {
            let state = segment_state(tx, id, index)?;
            anyhow::ensure!(
                matches!(state, SegmentState::Sealed | SegmentState::Uploading),
                "segment {id}/{index} is {state:?}; its events file is only given up before the upload"
            );
            let n = tx.execute(
                "UPDATE segments SET events_lost = 1,
                        events_gone_ms = COALESCE(events_gone_ms, ?3),
                        events_look_ms = NULL, events_waited_ms = 0
                 WHERE session_id = ?1 AND idx = ?2 AND events_lost = 0",
                params![id.to_string(), index, now_ms()],
            )?;
            if n == 1 {
                let detail = serde_json::json!({
                    "index": index,
                    "sealed_count": sealed.count,
                    "sealed_size": sealed.size_bytes,
                    "sealed_sha256": sealed.sha256,
                })
                .to_string();
                insert_event(tx, id, "events_lost", &detail)?;
            }
            Ok(n == 1)
        })
    }

    /// `Uploading -> Uploaded` (or `Sealed -> Uploaded`) for a segment
    /// whose events sidecar had been given up, and the server holds the
    /// events that were sealed after all: the file came back and went
    /// up, or the server turned out to have it from an earlier upload.
    /// Like [`Journal::mark_uploaded`], and in the same transaction the
    /// flag is taken back and an `events_found` event with detail
    /// `{"index"}` is logged, so the server's log says that the earlier
    /// `events_lost` no longer holds. The caller has checked that the
    /// events in question are, by their SHA-256, the ones the journal
    /// sealed: any other events file leaves the flag where it is.
    pub fn mark_uploaded_events_found(
        &self,
        id: SessionId,
        index: SegmentIndex,
    ) -> anyhow::Result<()> {
        self.transition(id, index, SegmentState::Uploaded, |tx, _| {
            let n = tx.execute(
                "UPDATE segments SET last_error = NULL, events_lost = 0, events_gone_ms = NULL,
                        events_look_ms = NULL, events_waited_ms = 0
                 WHERE session_id = ?1 AND idx = ?2 AND events_lost = 1",
                params![id.to_string(), index],
            )?;
            if n == 1 {
                let detail = serde_json::json!({ "index": index }).to_string();
                insert_event(tx, id, "events_found", &detail)?;
            } else {
                tx.execute(
                    "UPDATE segments SET last_error = NULL WHERE session_id = ?1 AND idx = ?2",
                    params![id.to_string(), index],
                )?;
            }
            Ok(())
        })
    }

    /// Segments whose events sidecar was given up
    /// ([`Journal::mark_events_lost`]), by session and index.
    pub fn events_lost_segments(&self) -> anyhow::Result<Vec<EventsLostRow>> {
        let conn = self.lock();
        let mut st = conn.prepare(&format!(
            "SELECT {SEGMENT_COLS}, g.events_sha256, g.events_size, g.events_count
             FROM segments g WHERE g.events_lost = 1 ORDER BY g.session_id, g.idx"
        ))?;
        let rows = st.query_map([], |r| {
            Ok(EventsLostRow {
                segment: segment_from_row(r)?,
                sealed: EventsDigest {
                    sha256: r.get::<_, Option<String>>(13)?.unwrap_or_default(),
                    size_bytes: r.get::<_, Option<i64>>(14)?.unwrap_or(0).max(0) as u64,
                    count: r.get::<_, Option<i64>>(15)?.unwrap_or(0).max(0) as u64,
                },
            })
        })?;
        rows.map(|r| {
            let mut r = r?;
            r.segment = self.resolve_segment(r.segment);
            Ok(r)
        })
        .collect()
    }

    /// How many segments that still wait to be uploaded have a file
    /// recorded as gone and not (yet) given up: they are waiting out
    /// their grace period.
    pub fn waiting_for_files(&self) -> anyhow::Result<u64> {
        let conn = self.lock();
        let n: i64 = conn.query_row(
            "SELECT count(*) FROM segments
             WHERE state IN ('sealed', 'uploading')
               AND (video_gone_ms IS NOT NULL
                    OR (events_gone_ms IS NOT NULL AND events_lost = 0))",
            [],
            |r| r.get(0),
        )?;
        Ok(n.max(0) as u64)
    }

    /// `lost` segments that were sealed and then given up because their
    /// video file was not there ([`Journal::mark_lost_absent`]): the ones
    /// [`Journal::recover_lost`] can take back. By session and index.
    pub fn lost_for_absence(&self) -> anyhow::Result<Vec<SegmentRow>> {
        let conn = self.lock();
        let mut st = conn.prepare(&format!(
            "SELECT {SEGMENT_COLS} FROM segments g
             WHERE g.state = 'lost' AND g.video_gone_ms IS NOT NULL AND g.sha256 IS NOT NULL
             ORDER BY g.session_id, g.idx"
        ))?;
        let rows = st.query_map([], segment_from_row)?;
        rows.map(|r| Ok(self.resolve_segment(r?))).collect()
    }

    /// Take back the tombstone of a segment that was given up because
    /// its video file was not there ([`Journal::mark_lost_absent`]): the
    /// file has been found again. `Lost -> Sealed`, which no other call
    /// allows. In one transaction the row is made `sealed` with a fresh
    /// upload, its `segment_lost` events that were not sent yet are
    /// deleted (so the server is never told of a loss that was taken
    /// back), and a `segment_recovered` event with detail `{"index"}` is
    /// logged. Returns `false`, changing nothing, for any other row.
    ///
    /// The caller has checked that the file on disk is the one that was
    /// sealed, and that the server does not hold the index as lost: a
    /// tombstone the server has applied is final there, and uploads for
    /// the index are refused.
    pub fn recover_lost(&self, id: SessionId, index: SegmentIndex) -> anyhow::Result<bool> {
        self.write(|tx| {
            let n = tx.execute(
                "UPDATE segments
                    SET state = 'sealed', upload_id = NULL, last_error = NULL,
                        video_gone_ms = NULL, video_look_ms = NULL, video_waited_ms = 0,
                        returned_look_ms = NULL, returned_waited_ms = 0,
                        updated_ms = ?3
                  WHERE session_id = ?1 AND idx = ?2 AND state = 'lost'
                    AND video_gone_ms IS NOT NULL AND sha256 IS NOT NULL",
                params![id.to_string(), index, now_ms()],
            )?;
            if n != 1 {
                return Ok(false);
            }
            delete_parts(tx, id, index)?;
            for event_id in events_about(tx, id, "segment_lost", index, true)? {
                tx.execute("DELETE FROM events WHERE id = ?1", params![event_id])?;
            }
            let detail = serde_json::json!({ "index": index }).to_string();
            insert_event(tx, id, "segment_recovered", &detail)?;
            Ok(true)
        })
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
        // Recording -> Sealed is sealing, never a reset.
        let not_recording = |s| s != SegmentState::Recording;
        self.transition_from(id, index, not_recording, SegmentState::Sealed, |tx, _| {
            tx.execute(
                "UPDATE segments SET upload_id = NULL, attempts = attempts + 1, last_error = ?3
                 WHERE session_id = ?1 AND idx = ?2",
                params![id.to_string(), index, error],
            )?;
            delete_parts(tx, id, index)
        })
    }

    /// A segment waits for something that is no failure of an upload (a
    /// file that is gone, during its grace period): store why in
    /// `last_error`, keep the state, count no attempt. Nothing is
    /// written when the row already says so. Returns whether it changed.
    pub fn note_waiting(
        &self,
        id: SessionId,
        index: SegmentIndex,
        why: &str,
    ) -> anyhow::Result<bool> {
        {
            // Read first: the common case is that nothing changes, and
            // that takes no write transaction.
            let conn = self.lock();
            let known: Option<Option<String>> = conn
                .query_row(
                    "SELECT last_error FROM segments WHERE session_id = ?1 AND idx = ?2",
                    params![id.to_string(), index],
                    |r| r.get(0),
                )
                .optional()?;
            match known {
                None => return Err(JournalError::SegmentNotFound { session: id, index }.into()),
                Some(Some(e)) if e == why => return Ok(false),
                Some(_) => {}
            }
        }
        self.write(|tx| {
            let n = tx.execute(
                "UPDATE segments SET last_error = ?3, updated_ms = ?4
                 WHERE session_id = ?1 AND idx = ?2 AND state IN ('sealed', 'uploading')
                   AND last_error IS NOT ?3",
                params![id.to_string(), index, why, now_ms()],
            )?;
            Ok(n == 1)
        })
    }

    /// A retryable failure: bump `attempts`, store the error, keep the state.
    /// Rejected for segments in a final state (`Lost`, `Verified`).
    pub fn record_attempt_error(
        &self,
        id: SessionId,
        index: SegmentIndex,
        error: &str,
    ) -> anyhow::Result<()> {
        self.write(|tx| {
            let state = segment_state(tx, id, index)?;
            if matches!(state, SegmentState::Lost | SegmentState::Verified) {
                return Err(JournalError::TerminalState {
                    session: id,
                    index,
                    state,
                }
                .into());
            }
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
            .optional()?
            .map(|r| self.resolve_segment(r)))
    }

    /// All segments of a session, by index.
    pub fn segments(&self, id: SessionId) -> anyhow::Result<Vec<SegmentRow>> {
        let conn = self.lock();
        let mut st = conn.prepare(&format!(
            "SELECT {SEGMENT_COLS} FROM segments g WHERE g.session_id = ?1 ORDER BY g.idx"
        ))?;
        let rows = st.query_map(params![id.to_string()], segment_from_row)?;
        rows.map(|r| Ok(self.resolve_segment(r?))).collect()
    }

    /// What the events file of a segment held when it was sealed. `None`
    /// for rows sealed without a readable events file, and for rows sealed
    /// before the journal recorded this (schema v2 and older).
    pub fn events_digest(
        &self,
        id: SessionId,
        index: SegmentIndex,
    ) -> anyhow::Result<Option<EventsDigest>> {
        let conn = self.lock();
        let row: Option<(Option<String>, Option<i64>, Option<i64>)> = conn
            .query_row(
                "SELECT events_sha256, events_size, events_count FROM segments
                 WHERE session_id = ?1 AND idx = ?2",
                params![id.to_string(), index],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        Ok(match row {
            Some((Some(sha256), Some(size), Some(count))) => Some(EventsDigest {
                size_bytes: size.max(0) as u64,
                sha256,
                count: count.max(0) as u64,
            }),
            _ => None,
        })
    }

    /// The highest sealed index of a session and the session time its
    /// segment ends at: how far the recorder has got.
    pub fn sealed_head(&self, id: SessionId) -> anyhow::Result<Option<(SegmentIndex, Hns)>> {
        let conn = self.lock();
        Ok(conn
            .query_row(
                "SELECT idx, start_hns + duration_hns FROM segments
                 WHERE session_id = ?1 AND sha256 IS NOT NULL
                 ORDER BY idx DESC LIMIT 1",
                params![id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// `verified` segments whose local files have not been pruned yet and
    /// that were last touched (verified) at least `min_age` ago, by session
    /// and index.
    pub fn verified_with_files(&self, min_age: Duration) -> anyhow::Result<Vec<SegmentRow>> {
        let before =
            now_ms().saturating_sub(i64::try_from(min_age.as_millis()).unwrap_or(i64::MAX));
        let conn = self.lock();
        let mut st = conn.prepare(&format!(
            "SELECT {SEGMENT_COLS} FROM segments g
             WHERE g.state = 'verified' AND g.files_pruned = 0 AND g.updated_ms <= ?1
             ORDER BY g.session_id, g.idx"
        ))?;
        let rows = st.query_map(params![before], segment_from_row)?;
        rows.map(|r| Ok(self.resolve_segment(r?))).collect()
    }

    /// What it means that `path` (a recorded file of this journal) is not
    /// there: see [`crate::fsutil::classify_absence`].
    pub fn classify_absence(&self, path: &Path) -> Absence {
        crate::fsutil::classify_absence(path, self.base_dir(), self.path())
    }

    /// Delete the local files of one `verified` segment and remember that
    /// they are gone. Returns the bytes freed. The row stays: the journal
    /// still knows the segment was recorded and verified. Any other state
    /// is refused: only the server's verdict makes local bytes disposable.
    ///
    /// The files are the video and the events sidecar, and nothing else:
    /// a segment has no other file. Neither is deleted unless `server`
    /// (what the server answered for this call) covers the very bytes
    /// that are on disk now. Both files are read and hashed here, at
    /// prune time, and all of this must hold:
    ///
    /// - the video file has the SHA-256 and size the journal recorded at
    ///   seal, and the server names the same;
    /// - the events file has the SHA-256 and size the server names, and,
    ///   where the journal recorded a digest of it at seal, that one too.
    ///   Rows sealed before the journal recorded events digests (schema
    ///   v2 and older) have none: for them the hash taken now is what
    ///   the server's answer is held against;
    /// - an events file that is certainly not there needs no
    ///   confirmation of its own, but if the journal knows what it held
    ///   at seal, the server has to hold exactly that.
    ///
    /// If any of it fails, both files stay and the call fails with
    /// [`JournalError::NotConfirmed`]: a video whose events the server
    /// does not have is kept together with them.
    ///
    /// A file that is not there counts as gone only when that is certain
    /// ([`Absence::Gone`]). While the storage it is on cannot be seen (an
    /// unplugged or not yet mounted volume, a share that is down), nothing
    /// is deleted and nothing is recorded: the call fails with
    /// [`JournalError::FilesUnreachable`] and can be repeated later. A
    /// file that is there but cannot be deleted (in use) fails the call
    /// with [`JournalError::DeleteFailed`]; it can be repeated as well.
    pub fn prune_segment_files(
        &self,
        id: SessionId,
        index: SegmentIndex,
        server: &ServerCopy,
    ) -> anyhow::Result<u64> {
        let row = self
            .segment(id, index)?
            .ok_or(JournalError::SegmentNotFound { session: id, index })?;
        anyhow::ensure!(
            row.state == SegmentState::Verified,
            "segment {id}/{index} is {:?}; only verified segments are pruned",
            row.state
        );
        let unreachable = || JournalError::FilesUnreachable { session: id, index };
        let not_confirmed = |reason: String| JournalError::NotConfirmed {
            session: id,
            index,
            reason,
        };
        let Some(info) = &row.info else {
            return Err(not_confirmed("the journal has no checksum for the video".into()).into());
        };
        if !server.sha256.eq_ignore_ascii_case(&info.sha256) || server.size_bytes != info.size_bytes
        {
            return Err(
                not_confirmed("the server's video is not the one sealed here".to_owned()).into(),
            );
        }
        let sealed_events = self.events_digest(id, index)?;

        // Look at both files, and hash both, before touching either.
        // `Some(size)`: there, and the server holds these bytes. `None`:
        // certainly gone, nothing to delete.
        //
        // The video is looked at first and hashed last. Everything
        // cheaper that can keep the files (storage that is away, a video
        // of another size, an events file the server does not hold) is
        // settled before the whole video is read, so a segment that is
        // asked about again and again for such a reason costs a look,
        // not a read of the recording. Nothing is deleted before the
        // hash has matched.
        let video_there = match std::fs::metadata(&row.path) {
            Ok(m) => {
                if m.len() != info.size_bytes {
                    return Err(not_confirmed(
                        "the video file changed after it was sealed".to_owned(),
                    )
                    .into());
                }
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if self.classify_absence(&row.path) != Absence::Gone {
                    return Err(unreachable().into());
                }
                false
            }
            Err(e) => {
                return Err(e).with_context(|| format!("read {}", row.path.display()));
            }
        };
        let server_events = match (&server.events_sha256, server.events_size) {
            (Some(sha), Some(size)) => Some((size, sha.as_str())),
            _ => None,
        };
        let same = |a: (u64, &str), b: (u64, &str)| a.0 == b.0 && a.1.eq_ignore_ascii_case(b.1);
        let events = match hash_local(&row.events_path) {
            Ok(Some((size, sha))) => {
                let Some(remote) = server_events else {
                    return Err(not_confirmed(
                        "the server does not say which events file it holds".to_owned(),
                    )
                    .into());
                };
                if !same((size, &sha), remote) {
                    return Err(not_confirmed(format!(
                        "the events file here ({size} bytes) is not the one the server holds ({} bytes)",
                        remote.0
                    ))
                    .into());
                }
                if let Some(sealed) = &sealed_events {
                    if !same((sealed.size_bytes, &sealed.sha256), remote) {
                        return Err(not_confirmed(format!(
                            "the server's events file ({} bytes) is not the one sealed here ({} bytes)",
                            remote.0, sealed.size_bytes
                        ))
                        .into());
                    }
                }
                Some(size)
            }
            Ok(None) if self.classify_absence(&row.events_path) == Absence::Gone => {
                // Nothing here to delete. What was sealed must still be
                // on the server before the video goes.
                if let Some(sealed) = &sealed_events {
                    if !server_events
                        .is_some_and(|remote| same((sealed.size_bytes, &sealed.sha256), remote))
                    {
                        return Err(not_confirmed(format!(
                            "the events file sealed here ({} bytes) is neither on disk nor on the server",
                            sealed.size_bytes
                        ))
                        .into());
                    }
                }
                None
            }
            Ok(None) => return Err(unreachable().into()),
            Err(e) => {
                return Err(e).with_context(|| format!("read {}", row.events_path.display()));
            }
        };

        let video = if !video_there {
            None
        } else {
            match hash_local(&row.path) {
                Ok(Some((size, sha))) => {
                    if size != info.size_bytes || !sha.eq_ignore_ascii_case(&info.sha256) {
                        return Err(not_confirmed(
                            "the video file changed after it was sealed".to_owned(),
                        )
                        .into());
                    }
                    Some(size)
                }
                // It was there a moment ago.
                Ok(None) => return Err(unreachable().into()),
                Err(e) => {
                    return Err(e).with_context(|| format!("read {}", row.path.display()));
                }
            }
        };

        let mut freed = 0;
        for (size, p) in [(video, &row.path), (events, &row.events_path)] {
            let Some(size) = size else { continue };
            match std::fs::remove_file(p) {
                Ok(()) => freed += size,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if self.classify_absence(p) != Absence::Gone {
                        // It was there a moment ago: the storage went away.
                        return Err(unreachable().into());
                    }
                }
                Err(e) => {
                    return Err(JournalError::DeleteFailed {
                        session: id,
                        index,
                        reason: format!("{}: {e}", p.display()),
                    }
                    .into());
                }
            }
        }
        self.write(|tx| {
            tx.execute(
                "UPDATE segments SET files_pruned = 1
                 WHERE session_id = ?1 AND idx = ?2 AND state = 'verified'",
                params![id.to_string(), index],
            )?;
            Ok(())
        })?;
        Ok(freed)
    }

    /// Whether none of a session's `verified` segments has local files
    /// left: each was pruned ([`Journal::prune_segment_files`]) or its
    /// files are certainly gone ([`Absence::Gone`]). `false` on any doubt,
    /// in particular while the storage holding them cannot be seen.
    pub fn verified_files_all_gone(&self, id: SessionId) -> anyhow::Result<bool> {
        let rows: Vec<SegmentRow> = {
            let conn = self.lock();
            let mut st = conn.prepare(&format!(
                "SELECT {SEGMENT_COLS} FROM segments g
                 WHERE g.session_id = ?1 AND g.state = 'verified' AND g.files_pruned = 0
                 ORDER BY g.idx"
            ))?;
            let rows = st.query_map(params![id.to_string()], segment_from_row)?;
            rows.map(|r| Ok(self.resolve_segment(r?)))
                .collect::<anyhow::Result<_>>()?
        };
        Ok(rows.iter().all(|r| {
            self.classify_absence(&r.path) == Absence::Gone
                && self.classify_absence(&r.events_path) == Absence::Gone
        }))
    }

    /// Whether none of a session's segments that were given up for a
    /// missing video file ([`Journal::mark_lost_absent`]) has that file
    /// on disk: each is certainly gone ([`Absence::Gone`]). `false` on
    /// any doubt. While such a file is there, the journal row is all
    /// that says what it is, so the uploader keeps the session's rows.
    pub fn lost_files_all_gone(&self, id: SessionId) -> anyhow::Result<bool> {
        Ok(self
            .lost_for_absence()?
            .iter()
            .filter(|r| r.session_id == id)
            .all(|r| self.classify_absence(&r.path) == Absence::Gone))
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
        rows.map(|r| Ok(self.resolve_segment(r?))).collect()
    }

    /// How many segments [`Self::pending_uploads`] would return and
    /// their size in bytes, counted by the database: no row is loaded.
    /// For callers that ask often (the disk limits of the app).
    pub fn pending_upload_totals(&self) -> anyhow::Result<(u64, u64)> {
        let conn = self.lock();
        let (count, bytes): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(size_bytes), 0) FROM segments
             WHERE state IN ('sealed', 'uploading', 'uploaded')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((count.max(0) as u64, bytes.max(0) as u64))
    }

    /// Sessions crash recovery must look at: still `recording`, or holding a
    /// segment in `recording`, `sealed` or `uploading` (whose file must
    /// exist). Finished, fully uploaded sessions are skipped, so startup cost
    /// does not grow with history. Oldest first.
    pub fn sessions_needing_recovery(&self) -> anyhow::Result<Vec<SessionRow>> {
        let conn = self.lock();
        let mut st = conn.prepare(&format!(
            "SELECT {SESSION_COLS} FROM sessions s
             WHERE s.state = 'recording'
                OR EXISTS (SELECT 1 FROM segments g WHERE g.session_id = s.id
                           AND g.state IN ('recording', 'sealed', 'uploading'))
             ORDER BY s.started_at, s.id"
        ))?;
        let rows = st.query_map([], session_from_row)?;
        rows.map(|r| Ok(self.resolve_session(r?))).collect()
    }

    /// Delete the rows of finished sessions whose segments are all
    /// `verified` or `lost` and whose events were all sent, keeping the
    /// `keep_latest` most recent such sessions. With `delete_files`, the
    /// files of their `verified` segments are removed first, so a crash
    /// midway leaves rows without files, never files without rows; files of
    /// `lost` rows are never touched. The session dir is removed after its
    /// rows, if it is empty. Returns the pruned session ids.
    ///
    /// With `delete_files` this trusts the journal's `verified` state
    /// alone: it asks no server and compares no bytes, and that state
    /// speaks for the video only, not for the events sidecar. The
    /// uploader never passes `delete_files`: it deletes files through
    /// [`Journal::prune_segment_files`], which holds every file against
    /// what the server confirms at that moment.
    pub fn prune_verified(
        &self,
        keep_latest: usize,
        delete_files: bool,
    ) -> anyhow::Result<Vec<SessionId>> {
        self.prune_verified_where(keep_latest, delete_files, |_| true)
    }

    /// [`Journal::prune_verified`], restricted to the sessions `eligible`
    /// accepts (asked after the `keep_latest` most recent candidates are
    /// set aside). The uploader uses it to prune only what the server has
    /// confirmed complete and what is past the local retention window.
    pub fn prune_verified_where(
        &self,
        keep_latest: usize,
        delete_files: bool,
        eligible: impl Fn(&SessionRow) -> bool,
    ) -> anyhow::Result<Vec<SessionId>> {
        let candidates: Vec<SessionRow> = {
            let conn = self.lock();
            let mut st = conn.prepare(&format!(
                "SELECT {SESSION_COLS} FROM sessions s
                 WHERE s.state IN ('stopped', 'interrupted')
                   AND NOT EXISTS (SELECT 1 FROM segments g WHERE g.session_id = s.id
                                   AND g.state NOT IN ('verified', 'lost'))
                   AND NOT EXISTS (SELECT 1 FROM events e WHERE e.session_id = s.id
                                   AND e.sent = 0)
                 ORDER BY s.started_at DESC, s.id DESC"
            ))?;
            let rows = st.query_map([], session_from_row)?;
            rows.map(|r| r.map(|r| self.resolve_session(r)))
                .collect::<Result<_, _>>()?
        };
        let mut pruned = Vec::new();
        for session in candidates.into_iter().skip(keep_latest) {
            if !eligible(&session) {
                continue;
            }
            let id = session.meta.session_id;
            if delete_files {
                // Only files the server has verified. A `lost` row's file
                // is never deleted: if it exists, it reappeared after the
                // row was tombstoned and is kept for a human to look at.
                for seg in self.segments(id)? {
                    if seg.state == SegmentState::Verified {
                        crate::fsutil::remove_file_if_exists(&seg.path)?;
                        crate::fsutil::remove_file_if_exists(&seg.events_path)?;
                    }
                }
            }
            let mut deleted = false;
            self.write(|tx| {
                // Re-check inside the transaction: another connection may
                // have changed the session since the candidate query.
                let n = tx.execute(
                    "DELETE FROM sessions WHERE id = ?1
                       AND state IN ('stopped', 'interrupted')
                       AND NOT EXISTS (SELECT 1 FROM segments g WHERE g.session_id = ?1
                                       AND g.state NOT IN ('verified', 'lost'))
                       AND NOT EXISTS (SELECT 1 FROM events e WHERE e.session_id = ?1
                                       AND e.sent = 0)",
                    params![id.to_string()],
                )?;
                deleted = n == 1;
                Ok(())
            })?;
            if deleted {
                pruned.push(id);
                // After the rows are gone, so a recorder resuming the
                // session (which makes the delete above a no-op) never
                // loses its directory. Only succeeds if it is empty.
                if delete_files {
                    let _ = std::fs::remove_dir(&session.dir);
                }
            }
        }
        Ok(pruned)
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

/// Size and lowercase hex SHA-256 of the file at `path`, read now.
/// `Ok(None)`: there is no such file (which may or may not mean it is
/// gone: see [`Journal::classify_absence`]).
fn hash_local(path: &Path) -> std::io::Result<Option<(u64, String)>> {
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let size = f.metadata()?.len();
    let sha = crate::fsutil::sha256_reader(&mut f)?;
    Ok(Some((size, sha)))
}

/// Ids of a session's events of `kind` whose detail names segment
/// `index`; with `unsent_only`, only those the server has not taken yet.
fn events_about(
    tx: &Transaction<'_>,
    id: SessionId,
    kind: &str,
    index: SegmentIndex,
    unsent_only: bool,
) -> anyhow::Result<Vec<i64>> {
    let mut st = tx.prepare(
        "SELECT id, detail FROM events
         WHERE session_id = ?1 AND kind = ?2 AND (sent = 0 OR NOT ?3) ORDER BY id",
    )?;
    let rows = st.query_map(params![id.to_string(), kind, unsent_only], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (event_id, detail) = row?;
        let detail: serde_json::Value = serde_json::from_str(&detail).unwrap_or_default();
        if detail["index"] == index {
            out.push(event_id);
        }
    }
    Ok(out)
}

/// The columns of one file's wait: first seen gone, last looked for,
/// waited so far.
fn gone_columns(file: SegmentFile) -> (&'static str, &'static str, &'static str) {
    match file {
        SegmentFile::Video => ("video_gone_ms", "video_look_ms", "video_waited_ms"),
        SegmentFile::Events => ("events_gone_ms", "events_look_ms", "events_waited_ms"),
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

fn migrate(conn: &mut Connection, base: &Path) -> anyhow::Result<()> {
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
    for (i, m) in MIGRATIONS.iter().enumerate().skip(version.max(0) as usize) {
        m(&tx, base).with_context(|| format!("journal migration {}", i + 1))?;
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

    /// `info`, with the checksum and size of the bytes really written.
    fn info_of(id: SessionId, index: SegmentIndex, video: &[u8]) -> SegmentInfo {
        use sha2::{Digest, Sha256};
        SegmentInfo {
            size_bytes: video.len() as u64,
            sha256: hex::encode(Sha256::digest(video)),
            ..info(id, index)
        }
    }

    /// What a server that verified `info` with this events file answers.
    fn server_copy(info: &SegmentInfo, events: Option<&[u8]>) -> ServerCopy {
        use sha2::{Digest, Sha256};
        ServerCopy {
            sha256: info.sha256.clone(),
            size_bytes: info.size_bytes,
            events_sha256: events.map(|e| hex::encode(Sha256::digest(e))),
            events_size: events.map(|e| e.len() as u64),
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
            &j.base_dir().join(format!("seg{i}.mp4")),
            &j.base_dir().join(format!("seg{i}.jsonl")),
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
        let (x, y) = (j.base_dir().join("x"), j.base_dir().join("y"));
        assert!(j.begin_segment(id, 0, &x, &y).is_err());
        assert!(j.begin_segment(SessionId::new(), 0, &x, &y).is_err());
        let r = j.segment(id, 0).unwrap().unwrap();
        assert_eq!(r.state, SegmentState::Recording);
        assert_eq!(r.info, None);
        assert_eq!(r.path, j.base_dir().join("seg0.mp4"));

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
    fn the_backlog_totals_match_the_rows_without_loading_them() {
        let (_d, j, id) = setup();
        assert_eq!(j.pending_upload_totals().unwrap(), (0, 0));
        // One still recording (not counted), three sealed.
        for idx in 0..3 {
            begin(&j, id, idx);
            j.seal_segment(&info(id, idx)).unwrap();
        }
        begin(&j, id, 3);
        let from_rows = |j: &Journal| {
            let rows = j.pending_uploads().unwrap();
            let bytes: u64 = rows
                .iter()
                .filter_map(|r| r.info.as_ref())
                .map(|i| i.size_bytes)
                .sum();
            (rows.len() as u64, bytes)
        };
        assert_eq!(j.pending_upload_totals().unwrap(), (3, 3 * 1234));
        assert_eq!(j.pending_upload_totals().unwrap(), from_rows(&j));
        // Uploaded still waits for the server; verified is done.
        j.mark_uploaded(id, 0).unwrap();
        assert_eq!(j.pending_upload_totals().unwrap(), (3, 3 * 1234));
        j.mark_verified(id, 0).unwrap();
        assert_eq!(j.pending_upload_totals().unwrap(), (2, 2 * 1234));
        assert_eq!(j.pending_upload_totals().unwrap(), from_rows(&j));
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

    #[test]
    fn seal_only_from_recording_and_no_errors_on_final_states() {
        let (_d, j, id) = setup();
        begin(&j, id, 0);
        j.seal_segment(&info(id, 0)).unwrap();
        j.start_upload(id, 0, "u").unwrap();
        // Uploading -> Sealed is legal for a reset, but sealing must not
        // overwrite the stored hash and size.
        let mut other = info(id, 0);
        other.sha256 = "cd".repeat(32);
        assert!(illegal(j.seal_segment(&other)));
        j.mark_uploaded(id, 0).unwrap();
        assert!(illegal(j.seal_segment(&other)));
        assert_eq!(j.segment(id, 0).unwrap().unwrap().info, Some(info(id, 0)));
        j.mark_verified(id, 0).unwrap();
        let terminal = |r: anyhow::Result<()>| {
            matches!(
                r.unwrap_err().downcast_ref::<JournalError>(),
                Some(JournalError::TerminalState { .. })
            )
        };
        assert!(terminal(j.record_attempt_error(id, 0, "x")));
        begin(&j, id, 1);
        j.mark_lost(id, 1, "crash").unwrap();
        assert!(terminal(j.record_attempt_error(id, 1, "x")));
    }

    #[test]
    fn paths_are_relative_to_the_journal_dir() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let (id, seg_path, sdir) = {
            let j = Journal::open(&data.join(JOURNAL_FILE_NAME)).unwrap();
            let m = meta("2026-01-01T00:00:00Z");
            let sdir = data.join("sessions").join(m.session_id.to_string());
            j.create_session(&m, &sdir).unwrap();
            // A path with `.` and `..` is normalized before storing.
            let messy = sdir.join(".").join("x").join("..").join("seg_000000.mp4");
            j.begin_segment(
                m.session_id,
                0,
                &messy,
                &sdir.join("seg_000000.events.jsonl"),
            )
            .unwrap();
            let raw: String = j
                .lock()
                .query_row("SELECT path FROM segments", [], |r| r.get(0))
                .unwrap();
            assert_eq!(raw, format!("sessions/{}/seg_000000.mp4", m.session_id));
            // Outside the journal directory: rejected.
            let err = j
                .begin_segment(m.session_id, 1, &root.path().join("a.mp4"), &sdir.join("b"))
                .unwrap_err();
            assert!(matches!(
                err.downcast_ref::<JournalError>(),
                Some(JournalError::PathOutsideJournal { .. })
            ));
            let row = j.segment(m.session_id, 0).unwrap().unwrap();
            assert_eq!(row.path, sdir.join("seg_000000.mp4"));
            (m.session_id, row.path, sdir)
        };
        assert!(seg_path.starts_with(&data));
        assert!(sdir.starts_with(&data));

        // Move the whole data directory: every row follows it.
        let moved = root.path().join("moved");
        std::fs::rename(&data, &moved).unwrap();
        let j = Journal::open(&moved.join(JOURNAL_FILE_NAME)).unwrap();
        let s = j.session(id).unwrap().unwrap();
        assert_eq!(s.dir, moved.join("sessions").join(id.to_string()));
        let row = j.segment(id, 0).unwrap().unwrap();
        assert_eq!(row.path, s.dir.join("seg_000000.mp4"));
        assert_eq!(row.events_path, s.dir.join("seg_000000.events.jsonl"));
    }

    #[test]
    fn v1_absolute_paths_are_migrated() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("j.db");
        let base = absolute_normalized(dir.path()).unwrap();
        {
            let mut c = Connection::open(&db).unwrap();
            let tx = c.transaction().unwrap();
            migrate_v1_schema(&tx, &base).unwrap();
            tx.execute_batch("PRAGMA user_version = 1").unwrap();
            let m = meta("2026-01-01T00:00:00Z");
            let sdir = base.join("sessions").join("s1");
            tx.execute(
                "INSERT INTO sessions (id, started_at, meta, state, dir, updated_ms)
                 VALUES (?1, ?2, ?3, 'recording', ?4, 0)",
                params![
                    m.session_id.to_string(),
                    m.started_at,
                    serde_json::to_string(&m).unwrap(),
                    sdir.to_str().unwrap()
                ],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO segments (session_id, idx, state, path, events_path, updated_ms)
                 VALUES (?1, 0, 'recording', ?2, '/elsewhere/e.jsonl', 0)",
                params![
                    m.session_id.to_string(),
                    sdir.join("seg_000000.mp4").to_str().unwrap()
                ],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        let j = Journal::open(&db).unwrap();
        let (dir_raw, path_raw, events_raw): (String, String, String) = j
            .lock()
            .query_row(
                "SELECT s.dir, g.path, g.events_path FROM sessions s JOIN segments g",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(dir_raw, "sessions/s1");
        assert_eq!(path_raw, "sessions/s1/seg_000000.mp4");
        // Outside the base: kept verbatim and still returned as stored.
        assert_eq!(events_raw, "/elsewhere/e.jsonl");
        let s = &j.sessions().unwrap()[0];
        assert_eq!(s.dir, base.join("sessions").join("s1"));
    }

    #[test]
    fn additional_connection_sees_the_same_data() {
        let (_d, j, id) = setup();
        let other = j.open_additional().unwrap();
        begin(&j, id, 0);
        j.seal_segment(&info(id, 0)).unwrap();
        assert_eq!(other.pending_uploads().unwrap().len(), 1);
        other.start_upload(id, 0, "u").unwrap();
        assert_eq!(
            j.segment(id, 0).unwrap().unwrap().state,
            SegmentState::Uploading
        );
    }

    #[test]
    fn recovery_candidates_and_pruning() {
        let dir = tempfile::tempdir().unwrap();
        let j = Journal::open(&dir.path().join("j.db")).unwrap();
        let mk = |day: u32| {
            let m = meta(&format!("2026-01-{day:02}T00:00:00Z"));
            let sdir = dir.path().join(m.session_id.to_string());
            std::fs::create_dir_all(&sdir).unwrap();
            j.create_session(&m, &sdir).unwrap();
            (m.session_id, sdir)
        };
        let finish = |id: SessionId, sdir: &Path| {
            let p = sdir.join("seg_000000.mp4");
            let e = sdir.join("seg_000000.events.jsonl");
            std::fs::write(&p, b"x").unwrap();
            std::fs::write(&e, b"").unwrap();
            j.begin_segment(id, 0, &p, &e).unwrap();
            j.seal_segment(&info(id, 0)).unwrap();
            j.mark_uploaded(id, 0).unwrap();
            j.mark_verified(id, 0).unwrap();
            j.set_session_state(id, SessionState::Stopped).unwrap();
        };
        let (old1, d1) = mk(1);
        finish(old1, &d1);
        let (old2, d2) = mk(2);
        finish(old2, &d2);
        let (recent, d3) = mk(3);
        finish(recent, &d3);
        let (pending, d4) = mk(4); // stopped but not uploaded
        finish(pending, &d4);
        begin(&j, pending, 1);
        j.seal_segment(&info(pending, 1)).unwrap();
        let (live, _) = mk(5); // still recording
        let (unsent, d6) = mk(0); // finished but an event is not forwarded yet
        finish(unsent, &d6);
        j.log_event(unsent, "crash_recovered", &serde_json::json!({}))
            .unwrap();

        let ids = |rows: Vec<SessionRow>| -> Vec<SessionId> {
            rows.into_iter().map(|r| r.meta.session_id).collect()
        };
        assert_eq!(
            ids(j.sessions_needing_recovery().unwrap()),
            vec![pending, live]
        );

        let pruned = j.prune_verified(1, true).unwrap();
        assert_eq!(pruned, vec![old2, old1]);
        assert!(j.session(old1).unwrap().is_none());
        assert!(j.segments(old1).unwrap().is_empty());
        assert!(!d1.exists() && !d2.exists());
        for kept in [recent, pending, live, unsent] {
            assert!(j.session(kept).unwrap().is_some());
        }
        assert!(d3.join("seg_000000.mp4").exists());
        assert!(j.prune_verified(1, true).unwrap().is_empty());
    }

    #[test]
    fn pruning_keeps_files_of_lost_rows_and_skips_resumed_sessions() {
        let (d, j, id) = setup();
        let sdir = j.session(id).unwrap().unwrap().dir;
        std::fs::create_dir_all(&sdir).unwrap();
        let files = |i: u32| {
            let p = sdir.join(crate::model::segment_file_name(i));
            let e = sdir.join(crate::model::events_file_name(i));
            std::fs::write(&p, b"x").unwrap();
            std::fs::write(&e, b"").unwrap();
            j.begin_segment(id, i, &p, &e).unwrap();
            (p, e)
        };
        let (p0, e0) = files(0);
        j.seal_segment(&info(id, 0)).unwrap();
        j.mark_uploaded(id, 0).unwrap();
        j.mark_verified(id, 0).unwrap();
        // Tombstoned while its file was out of sight; the file came back.
        let (p1, e1) = files(1);
        j.mark_lost(id, 1, "segment file missing").unwrap();
        for (eid, ..) in j.unsent_events().unwrap() {
            j.mark_event_sent(eid).unwrap();
        }
        j.set_session_state(id, SessionState::Stopped).unwrap();

        // A recorder resumes the session first: pruning leaves it alone.
        assert_eq!(j.resume_session(id).unwrap(), 2);
        assert!(j.prune_verified(0, true).unwrap().is_empty());
        assert!(j.session(id).unwrap().is_some() && sdir.exists());
        j.set_session_state(id, SessionState::Stopped).unwrap();

        assert_eq!(j.prune_verified(0, true).unwrap(), vec![id]);
        assert!(!p0.exists() && !e0.exists());
        assert!(
            p1.exists() && e1.exists(),
            "files of a lost row were deleted"
        );
        assert!(sdir.exists()); // not empty, so kept
        drop(d);
    }

    #[test]
    fn resume_session_numbers_after_existing_segments() {
        let (_d, j, id) = setup();
        assert_eq!(j.resume_session(id).unwrap(), 0);
        begin(&j, id, 0);
        begin(&j, id, 1);
        j.set_session_state(id, SessionState::Interrupted).unwrap();
        assert_eq!(j.resume_session(id).unwrap(), 2);
        assert_eq!(
            j.session(id).unwrap().unwrap().state,
            SessionState::Recording
        );
        assert!(j.resume_session(SessionId::new()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn paths_through_a_symlinked_base_are_stored_relative() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir_all(real.join("sessions")).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        // Journal opened through the link, session given by the real path.
        let j = Journal::open(&link.join("j.db")).unwrap();
        let m = meta("2026-01-01T00:00:00Z");
        j.create_session(&m, &real.join("sessions").join("s"))
            .unwrap();
        let s = j.session(m.session_id).unwrap().unwrap();
        assert_eq!(s.dir, link.join("sessions").join("s"));
        // Genuinely outside is still refused.
        let m2 = meta("2026-01-02T00:00:00Z");
        assert!(j
            .create_session(&m2, &dir.path().join("elsewhere"))
            .is_err());
    }
    #[test]
    fn seal_records_the_events_digest_and_old_rows_still_read() {
        let (dir, j, id) = setup();
        // With an events file: its digest is recorded at seal.
        begin(&j, id, 0);
        let events = b"{\"t_hns\":1,\"type\":\"key\"}\n{\"t_hns\":2,\"type\":\"key\"}\n";
        std::fs::write(j.base_dir().join("seg0.jsonl"), events).unwrap();
        j.seal_segment(&info(id, 0)).unwrap();
        let d = j.events_digest(id, 0).unwrap().unwrap();
        assert_eq!(d, crate::events::digest_bytes(events).0);
        assert_eq!(d.count, 2);
        // Without one: nothing recorded, and sealing still works.
        begin(&j, id, 1);
        j.seal_segment(&info(id, 1)).unwrap();
        assert!(j.events_digest(id, 1).unwrap().is_none());
        assert!(j.events_digest(id, 9).unwrap().is_none());
        assert_eq!(j.sealed_head(id).unwrap(), Some((1, 20)));
        drop(j);

        // A v2 journal (no digest columns) is migrated in place and its
        // rows read back unchanged.
        let old = dir.path().join("old.db");
        let base = absolute_normalized(dir.path()).unwrap();
        let m = meta("2026-01-02T00:00:00Z");
        {
            let mut c = Connection::open(&old).unwrap();
            let tx = c.transaction().unwrap();
            migrate_v1_schema(&tx, &base).unwrap();
            migrate_v2_relative_paths(&tx, &base).unwrap();
            tx.execute_batch("PRAGMA user_version = 2").unwrap();
            tx.execute(
                "INSERT INTO sessions (id, started_at, meta, state, dir, registered, updated_ms)
                 VALUES (?1, ?2, ?3, 'stopped', 's', 1, 0)",
                params![
                    m.session_id.to_string(),
                    m.started_at,
                    serde_json::to_string(&m).unwrap()
                ],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO segments (session_id, idx, state, path, events_path, start_hns,
                                       duration_hns, size_bytes, sha256, recovered, updated_ms)
                 VALUES (?1, 0, 'sealed', 's/seg0.mp4', 's/seg0.jsonl', 0, 10, 1234, ?2, 0, 0)",
                params![m.session_id.to_string(), "ab".repeat(32)],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        let j = Journal::open(&old).unwrap();
        let row = j.segment(m.session_id, 0).unwrap().unwrap();
        assert_eq!(row.state, SegmentState::Sealed);
        assert_eq!(row.info, Some(info(m.session_id, 0)));
        assert!(j.events_digest(m.session_id, 0).unwrap().is_none());
        assert_eq!(j.pending_uploads().unwrap().len(), 1);
        assert_eq!(j.sealed_head(m.session_id).unwrap(), Some((0, 10)));
        // The registered flag can be withdrawn.
        assert!(j.session(m.session_id).unwrap().unwrap().registered);
        j.clear_session_registered(m.session_id).unwrap();
        assert!(!j.session(m.session_id).unwrap().unwrap().registered);
        assert!(j.clear_session_registered(SessionId::new()).is_err());
    }

    #[test]
    fn a_v3_journal_gains_the_absence_record() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.db");
        let base = absolute_normalized(dir.path()).unwrap();
        let m = meta("2026-01-02T00:00:00Z");
        {
            let mut c = Connection::open(&old).unwrap();
            let tx = c.transaction().unwrap();
            migrate_v1_schema(&tx, &base).unwrap();
            migrate_v2_relative_paths(&tx, &base).unwrap();
            migrate_v3_events_digest(&tx, &base).unwrap();
            tx.execute_batch("PRAGMA user_version = 3").unwrap();
            tx.execute(
                "INSERT INTO sessions (id, started_at, meta, state, dir, registered, updated_ms)
                 VALUES (?1, ?2, ?3, 'stopped', 's', 1, 0)",
                params![
                    m.session_id.to_string(),
                    m.started_at,
                    serde_json::to_string(&m).unwrap()
                ],
            )
            .unwrap();
            for (idx, state) in [(0, "sealed"), (1, "lost")] {
                tx.execute(
                    "INSERT INTO segments (session_id, idx, state, path, events_path, start_hns,
                                           duration_hns, size_bytes, sha256, recovered, updated_ms,
                                           events_sha256, events_size, events_count)
                     VALUES (?1, ?2, ?3, 's/seg.mp4', 's/seg.jsonl', 0, 10, 1234, ?4, 0, 0,
                             ?4, 20, 2)",
                    params![m.session_id.to_string(), idx, state, "ab".repeat(32)],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        let j = Journal::open(&old).unwrap();
        let id = m.session_id;
        assert_eq!(j.absence(id, 0).unwrap(), AbsenceRecord::default());
        assert_eq!(j.events_digest(id, 0).unwrap().unwrap().count, 2);
        // A tombstone from before the record is final: nothing says it
        // was about a missing file.
        assert!(j.lost_for_absence().unwrap().is_empty());
        assert!(!j.recover_lost(id, 1).unwrap());
        assert_eq!(j.segment(id, 1).unwrap().unwrap().state, SegmentState::Lost);
        assert!(j.absence(id, 9).is_err());
    }

    #[test]
    fn a_v4_journal_with_a_running_wait_gains_the_observed_wait() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.db");
        let base = absolute_normalized(dir.path()).unwrap();
        let m = meta("2026-01-02T00:00:00Z");
        let long_ago = now_ms() - 86_400_000;
        {
            let mut c = Connection::open(&old).unwrap();
            let tx = c.transaction().unwrap();
            migrate_v1_schema(&tx, &base).unwrap();
            migrate_v2_relative_paths(&tx, &base).unwrap();
            migrate_v3_events_digest(&tx, &base).unwrap();
            migrate_v4_absence(&tx, &base).unwrap();
            tx.execute_batch("PRAGMA user_version = 4").unwrap();
            tx.execute(
                "INSERT INTO sessions (id, started_at, meta, state, dir, registered, updated_ms)
                 VALUES (?1, ?2, ?3, 'stopped', 's', 1, 0)",
                params![
                    m.session_id.to_string(),
                    m.started_at,
                    serde_json::to_string(&m).unwrap()
                ],
            )
            .unwrap();
            // 0: its video was seen gone a day ago. 1: its events file
            // was given up. 2: lost for a missing video. 3: untouched.
            for (idx, state, video_gone, events_gone, events_lost) in [
                (0, "sealed", Some(long_ago), None, 0),
                (1, "sealed", None, Some(long_ago), 1),
                (2, "lost", Some(long_ago), None, 0),
                (3, "sealed", None, None, 0),
            ] {
                tx.execute(
                    "INSERT INTO segments (session_id, idx, state, path, events_path, start_hns,
                                           duration_hns, size_bytes, sha256, recovered, updated_ms,
                                           events_sha256, events_size, events_count,
                                           video_gone_ms, events_gone_ms, events_lost,
                                           attempts, last_error)
                     VALUES (?1, ?2, ?3, 's/seg.mp4', 's/seg.jsonl', 0, 10, 1234, ?4, 0, 0,
                             ?4, 20, 2, ?5, ?6, ?7, 7, 'kept')",
                    params![
                        m.session_id.to_string(),
                        idx,
                        state,
                        "ab".repeat(32),
                        video_gone,
                        events_gone,
                        events_lost
                    ],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        let j = Journal::open(&old).unwrap();
        let id = m.session_id;
        let version: i64 = j
            .lock()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, MIGRATIONS.len() as i64);
        // Everything that was there is still there.
        let record = j.absence(id, 0).unwrap();
        assert_eq!(
            record,
            AbsenceRecord {
                video_gone_ms: Some(long_ago),
                ..AbsenceRecord::default()
            }
        );
        let record = j.absence(id, 1).unwrap();
        assert!(record.events_lost);
        assert_eq!(record.events_gone_ms, Some(long_ago));
        assert_eq!(j.absence(id, 3).unwrap(), AbsenceRecord::default());
        let row = j.segment(id, 0).unwrap().unwrap();
        assert_eq!((row.attempts, row.last_error.as_deref()), (7, Some("kept")));
        assert_eq!(j.events_digest(id, 0).unwrap().unwrap().count, 2);
        assert_eq!(j.events_lost_segments().unwrap().len(), 1);
        assert_eq!(j.waiting_for_files().unwrap(), 1);
        let lost: Vec<u32> = j
            .lost_for_absence()
            .unwrap()
            .iter()
            .map(|r| r.index)
            .collect();
        assert_eq!(lost, [2]);
        // The wait that was running goes on, and the day in which this
        // build did not look does not count: the first look credits
        // nothing, the next one the time since.
        let gap = Duration::from_secs(120);
        let now = now_ms();
        let wait = j.note_gone_at(id, 0, SegmentFile::Video, gap, now).unwrap();
        assert_eq!((wait.since_ms, wait.waited_ms), (long_ago, 0));
        let wait = j
            .note_gone_at(id, 0, SegmentFile::Video, gap, now + 60_000)
            .unwrap();
        assert_eq!((wait.since_ms, wait.waited_ms), (long_ago, 60_000));
        // A tombstone for a missing file can still be taken back.
        assert!(j.recover_lost(id, 2).unwrap());
        assert_eq!(j.absence(id, 2).unwrap(), AbsenceRecord::default());
    }

    #[test]
    fn a_v5_journal_with_waits_and_tombstones_gains_the_held_tombstone_record() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.db");
        let base = absolute_normalized(dir.path()).unwrap();
        let m = meta("2026-01-02T00:00:00Z");
        let t0 = now_ms() - 600_000;
        {
            let mut c = Connection::open(&old).unwrap();
            let tx = c.transaction().unwrap();
            for migration in &MIGRATIONS[..5] {
                migration(&tx, &base).unwrap();
            }
            tx.execute_batch("PRAGMA user_version = 5").unwrap();
            tx.execute(
                "INSERT INTO sessions (id, started_at, meta, state, dir, registered, updated_ms)
                 VALUES (?1, ?2, ?3, 'stopped', 's', 1, 0)",
                params![
                    m.session_id.to_string(),
                    m.started_at,
                    serde_json::to_string(&m).unwrap()
                ],
            )
            .unwrap();
            // 0: waits for its video, five minutes of it counted.
            // 1: waits for its events file. 2: lost for a missing
            // video, its tombstone not sent. 3: verified.
            for (idx, state, video, events) in [
                (0, "sealed", Some((t0, t0 + 300_000, 300_000)), None),
                (1, "sealed", None, Some((t0, t0 + 120_000, 120_000))),
                (2, "lost", Some((t0, t0 + 60_000, 0)), None),
                (3, "verified", None, None),
            ] {
                let video: Option<(i64, i64, i64)> = video;
                let events: Option<(i64, i64, i64)> = events;
                tx.execute(
                    "INSERT INTO segments (session_id, idx, state, path, events_path, start_hns,
                                           duration_hns, size_bytes, sha256, recovered, updated_ms,
                                           events_sha256, events_size, events_count,
                                           video_gone_ms, video_look_ms, video_waited_ms,
                                           events_gone_ms, events_look_ms, events_waited_ms,
                                           attempts, last_error)
                     VALUES (?1, ?2, ?3, 's/seg.mp4', 's/seg.jsonl', 0, 10, 1234, ?4, 0, 0,
                             ?4, 20, 2, ?5, ?6, ?7, ?8, ?9, ?10, 3, 'kept')",
                    params![
                        m.session_id.to_string(),
                        idx,
                        state,
                        "ab".repeat(32),
                        video.map(|v| v.0),
                        video.map(|v| v.1),
                        video.map_or(0, |v| v.2),
                        events.map(|e| e.0),
                        events.map(|e| e.1),
                        events.map_or(0, |e| e.2),
                    ],
                )
                .unwrap();
            }
            tx.execute(
                "INSERT INTO events (session_id, kind, detail, created_ms)
                 VALUES (?1, 'segment_lost', '{\"index\":2,\"reason\":\"segment file is missing\"}', 0)",
                params![m.session_id.to_string()],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        let j = Journal::open(&old).unwrap();
        let id = m.session_id;
        let version: i64 = j
            .lock()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, MIGRATIONS.len() as i64);
        // The waits that were running are as they were.
        assert_eq!(
            j.absence(id, 0).unwrap(),
            AbsenceRecord {
                video_gone_ms: Some(t0),
                video_look_ms: Some(t0 + 300_000),
                video_waited_ms: 300_000,
                ..AbsenceRecord::default()
            }
        );
        assert_eq!(
            j.absence(id, 1).unwrap(),
            AbsenceRecord {
                events_gone_ms: Some(t0),
                events_look_ms: Some(t0 + 120_000),
                events_waited_ms: 120_000,
                ..AbsenceRecord::default()
            }
        );
        assert_eq!(j.absence(id, 3).unwrap(), AbsenceRecord::default());
        assert_eq!(j.waiting_for_files().unwrap(), 2);
        let row = j.segment(id, 0).unwrap().unwrap();
        assert_eq!((row.attempts, row.last_error.as_deref()), (3, Some("kept")));
        assert_eq!(j.events_digest(id, 1).unwrap().unwrap().count, 2);
        assert_eq!(j.unsent_events().unwrap().len(), 1);
        // And they go on: a look a minute after the last one adds it.
        let gap = Duration::from_secs(180);
        let wait = j
            .note_gone_at(id, 0, SegmentFile::Video, gap, t0 + 360_000)
            .unwrap();
        assert_eq!((wait.since_ms, wait.waited_ms), (t0, 360_000));
        // The tombstone that was there has not been held back yet, and
        // can be: the hold is timed from its first look.
        let record = j.absence(id, 2).unwrap();
        assert_eq!(
            (record.returned_look_ms, record.returned_waited_ms),
            (None, 0)
        );
        let lost: Vec<u32> = j
            .lost_for_absence()
            .unwrap()
            .iter()
            .map(|r| r.index)
            .collect();
        assert_eq!(lost, [2]);
        assert_eq!(
            j.note_returned_undecided_at(id, 2, gap, t0 + 400_000)
                .unwrap(),
            0
        );
        assert_eq!(
            j.note_returned_undecided_at(id, 2, gap, t0 + 460_000)
                .unwrap(),
            60_000
        );
        // Not for rows that are no such tombstone.
        assert!(j.note_returned_undecided_at(id, 0, gap, t0).is_err());
        assert!(j.recover_lost(id, 2).unwrap());
        assert_eq!(j.absence(id, 2).unwrap(), AbsenceRecord::default());
        assert!(j
            .unsent_events()
            .unwrap()
            .iter()
            .all(|e| e.2 != "segment_lost"));
    }

    #[test]
    fn a_wait_counts_only_the_time_between_looks_that_are_close() {
        let (_d, j, id) = setup();
        begin(&j, id, 0);
        j.seal_segment(&info(id, 0)).unwrap();
        assert_eq!(j.waiting_for_files().unwrap(), 0);
        let gap = Duration::from_secs(180);
        let t0 = 1_000_000_000_000;
        let look =
            |j: &Journal, at: i64| j.note_gone_at(id, 0, SegmentFile::Events, gap, at).unwrap();
        // The first look starts the wait.
        assert_eq!(
            look(&j, t0),
            GoneWait {
                since_ms: t0,
                waited_ms: 0
            }
        );
        assert_eq!(j.waiting_for_files().unwrap(), 1);
        // Looks a minute apart count in full.
        assert_eq!(look(&j, t0 + 60_000).waited_ms, 60_000);
        assert_eq!(look(&j, t0 + 120_000).waited_ms, 120_000);
        let record = j.absence(id, 0).unwrap();
        assert_eq!(
            (
                record.events_gone_ms,
                record.events_look_ms,
                record.events_waited_ms
            ),
            (Some(t0), Some(t0 + 120_000), 120_000)
        );
        assert_eq!((record.video_gone_ms, record.video_waited_ms), (None, 0));
        // The machine was off for a night (or the clock jumped ahead):
        // the next look, by a second connection as after a restart,
        // counts one gap and no more.
        let night = 8 * 3_600_000;
        let again = j.open_additional().unwrap();
        let wait = look(&again, t0 + 120_000 + night);
        assert_eq!((wait.since_ms, wait.waited_ms), (t0, 300_000));
        assert_eq!(look(&again, t0 + 180_000 + night).waited_ms, 360_000);
        // The clock was set back: nothing is added, nothing is taken.
        assert_eq!(look(&j, t0 + 60_000).waited_ms, 360_000);
        assert_eq!(look(&j, t0 + 90_000).waited_ms, 390_000);
        // Set back to before the wait began: it began now at the latest.
        let wait = look(&j, t0 - 5_000);
        assert_eq!((wait.since_ms, wait.waited_ms), (t0 - 5_000, 390_000));
        // Seen again, or in doubt: the next absence is a new wait.
        assert!(j.clear_gone(id, 0, SegmentFile::Events).unwrap());
        assert!(!j.clear_gone(id, 0, SegmentFile::Events).unwrap());
        assert_eq!(j.absence(id, 0).unwrap(), AbsenceRecord::default());
        assert_eq!(j.waiting_for_files().unwrap(), 0);
        assert_eq!(
            look(&j, t0 + 500_000),
            GoneWait {
                since_ms: t0 + 500_000,
                waited_ms: 0
            }
        );
        // The two files are timed apart, and by the real clock too.
        let wait = j.note_gone(id, 0, SegmentFile::Video, gap).unwrap();
        assert_eq!(wait.waited_ms, 0);
        assert!(wait.since_ms <= now_ms());
        assert!(j.note_gone(id, 9, SegmentFile::Video, gap).is_err());
    }

    /// The guarantee that a restart does not start a wait over, without
    /// a clock: the journal is closed and opened again in the middle of
    /// a wait, and what is left of the grace period is the grace period
    /// less what was waited before.
    #[test]
    fn a_wait_carries_over_when_the_journal_is_opened_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j.db");
        let m = meta("2026-01-01T00:00:00Z");
        let id = m.session_id;
        let gap = Duration::from_secs(180);
        let grace = Duration::from_secs(3600);
        let t0 = 1_000_000_000_000;
        {
            let j = Journal::open(&path).unwrap();
            j.create_session(&m, &dir.path().join("s")).unwrap();
            begin(&j, id, 0);
            j.seal_segment(&info(id, 0)).unwrap();
            for (file, minutes) in [(SegmentFile::Video, 10), (SegmentFile::Events, 25)] {
                for minute in 0..=minutes {
                    j.note_gone_at(id, 0, file, gap, t0 + minute * 60_000)
                        .unwrap();
                }
            }
        }
        let j = Journal::open(&path).unwrap();
        let record = j.absence(id, 0).unwrap();
        assert_eq!(
            (record.video_gone_ms, record.video_waited_ms),
            (Some(t0), 600_000)
        );
        assert_eq!(
            (record.events_gone_ms, record.events_waited_ms),
            (Some(t0), 1_500_000)
        );
        assert_eq!(
            grace_left(grace, record.video_waited_ms),
            Some(Duration::from_secs(3000))
        );
        // The first look of the new process, a minute after the last
        // one of the old: the wait goes on from where it was.
        let wait = j
            .note_gone_at(id, 0, SegmentFile::Video, gap, t0 + 11 * 60_000)
            .unwrap();
        assert_eq!((wait.since_ms, wait.waited_ms), (t0, 660_000));
        assert_eq!(wait.left(grace), Some(grace - Duration::from_secs(660)));
        let wait = j
            .note_gone_at(id, 0, SegmentFile::Events, gap, t0 + 26 * 60_000)
            .unwrap();
        assert_eq!(wait.left(grace), Some(grace - Duration::from_secs(1560)));
        // And it ends when the looks add up to the grace period, not a
        // grace period after the restart.
        let mut left = wait.left(grace);
        let mut minute = 26;
        while left.is_some() {
            minute += 1;
            left = j
                .note_gone_at(id, 0, SegmentFile::Events, gap, t0 + minute * 60_000)
                .unwrap()
                .left(grace);
        }
        assert_eq!(minute, 60);
        assert_eq!(grace_left(grace, 0), Some(grace));
        assert_eq!(grace_left(grace, -5), Some(grace));
        assert_eq!(grace_left(grace, i64::MAX), None);
        assert_eq!(grace_left(Duration::ZERO, 0), None);
    }

    #[test]
    fn a_held_tombstone_is_timed_across_restarts_and_whatever_the_file_does() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j.db");
        let m = meta("2026-01-01T00:00:00Z");
        let id = m.session_id;
        let gap = Duration::from_secs(180);
        let t0 = 1_000_000_000_000;
        {
            let j = Journal::open(&path).unwrap();
            j.create_session(&m, &dir.path().join("s")).unwrap();
            for i in 0..2 {
                begin(&j, id, i);
                j.seal_segment(&info(id, i)).unwrap();
            }
            // Only a tombstone for a missing file is held back.
            assert!(j.note_returned_undecided_at(id, 0, gap, t0).is_err());
            j.mark_lost_with_event(id, 1, "rejected").unwrap();
            assert!(j.note_returned_undecided_at(id, 1, gap, t0).is_err());
            j.note_gone(id, 0, SegmentFile::Video, gap).unwrap();
            j.mark_lost_absent(id, 0, "segment file is missing")
                .unwrap();
            let record = j.absence(id, 0).unwrap();
            assert_eq!((record.video_look_ms, record.video_waited_ms), (None, 0));
            assert_eq!(j.note_returned_undecided_at(id, 0, gap, t0).unwrap(), 0);
            assert_eq!(
                j.note_returned_undecided_at(id, 0, gap, t0 + 60_000)
                    .unwrap(),
                60_000
            );
        }
        // A restart, and a night: the hold goes on, by one gap.
        let j = Journal::open(&path).unwrap();
        let night = 8 * 3_600_000;
        assert_eq!(
            j.note_returned_undecided_at(id, 0, gap, t0 + night)
                .unwrap(),
            240_000
        );
        assert_eq!(
            j.note_returned_undecided_at(id, 0, gap, t0 + night + 60_000)
                .unwrap(),
            300_000
        );
        let record = j.absence(id, 0).unwrap();
        assert_eq!(
            (record.returned_look_ms, record.returned_waited_ms),
            (Some(t0 + night + 60_000), 300_000)
        );
        // It ends with the tombstone, and a later one starts afresh.
        assert!(j.recover_lost(id, 0).unwrap());
        assert_eq!(j.absence(id, 0).unwrap(), AbsenceRecord::default());
        j.mark_lost_absent(id, 0, "segment file is missing")
            .unwrap();
        assert_eq!(j.note_returned_undecided_at(id, 0, gap, t0).unwrap(), 0);
    }

    #[test]
    fn waiting_is_written_once_and_is_not_an_attempt() {
        let (_d, j, id) = setup();
        begin(&j, id, 0);
        j.seal_segment(&info(id, 0)).unwrap();
        assert!(j.note_waiting(id, 0, "the file is missing").unwrap());
        let row = j.segment(id, 0).unwrap().unwrap();
        assert_eq!(
            (row.attempts, row.last_error.as_deref()),
            (0, Some("the file is missing"))
        );
        // Said again: nothing is written.
        let changes = || j.lock().total_changes();
        let before = changes();
        for _ in 0..5 {
            assert!(!j.note_waiting(id, 0, "the file is missing").unwrap());
        }
        assert_eq!(changes(), before);
        // Another reason replaces it, still without an attempt.
        assert!(j.note_waiting(id, 0, "the events file is missing").unwrap());
        j.record_attempt_error(id, 0, "network").unwrap();
        assert!(j.note_waiting(id, 0, "the events file is missing").unwrap());
        let row = j.segment(id, 0).unwrap().unwrap();
        assert_eq!(
            (row.attempts, row.last_error.as_deref()),
            (1, Some("the events file is missing"))
        );
        // Only a segment that waits to be uploaded waits for a file.
        j.mark_lost(id, 0, "gone").unwrap();
        assert!(!j.note_waiting(id, 0, "the file is missing").unwrap());
        assert_eq!(
            j.segment(id, 0).unwrap().unwrap().last_error.as_deref(),
            Some("gone")
        );
        assert!(j.note_waiting(id, 9, "the file is missing").is_err());
    }

    #[test]
    fn a_sidecar_is_given_up_once_and_its_seal_record_stays() {
        let (_d, j, id) = setup();
        begin(&j, id, 0);
        let events = b"{\"t_hns\":1,\"type\":\"key\"}\n{\"t_hns\":2,\"type\":\"key\"}\n";
        std::fs::write(j.base_dir().join("seg0.jsonl"), events).unwrap();
        j.seal_segment(&info(id, 0)).unwrap();
        let sealed = j.events_digest(id, 0).unwrap().unwrap();
        // No sealed events: nothing to give up.
        begin(&j, id, 1);
        j.seal_segment(&info(id, 1)).unwrap();
        assert!(j.mark_events_lost(id, 1).is_err());

        assert!(j.mark_events_lost(id, 0).unwrap());
        assert!(!j.mark_events_lost(id, 0).unwrap());
        let record = j.absence(id, 0).unwrap();
        assert!(record.events_lost && record.events_gone_ms.is_some());
        assert_eq!((record.events_look_ms, record.events_waited_ms), (None, 0));
        assert_eq!(j.events_digest(id, 0).unwrap().unwrap(), sealed);
        let logged: Vec<_> = j
            .events(id)
            .unwrap()
            .into_iter()
            .filter(|e| e.1 == "events_lost")
            .collect();
        assert_eq!(logged.len(), 1);
        assert_eq!(
            logged[0].2,
            serde_json::json!({
                "index": 0,
                "sealed_count": 2,
                "sealed_size": events.len(),
                "sealed_sha256": sealed.sha256,
            })
        );
        let rows = j.events_lost_segments().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].segment.index, &rows[0].sealed), (0, &sealed));
        assert_eq!(j.waiting_for_files().unwrap(), 0);

        // Uploaded with the real file after all: the flag goes, and the
        // log says so.
        j.start_upload(id, 0, "u").unwrap();
        j.mark_uploaded_events_found(id, 0).unwrap();
        assert_eq!(j.absence(id, 0).unwrap(), AbsenceRecord::default());
        assert!(j.events_lost_segments().unwrap().is_empty());
        let kinds: Vec<String> = j.events(id).unwrap().into_iter().map(|e| e.1).collect();
        assert_eq!(kinds, ["events_lost", "events_found"]);
        // Not while uploaded: the server has been given its events.
        assert!(j.mark_events_lost(id, 0).is_err());
        // The upload is rejected and the file is gone again when it is
        // retried: given up a second time, and said a second time.
        j.reset_upload(id, 0, "rejected").unwrap();
        assert!(j.mark_events_lost(id, 0).unwrap());
        assert!(!j.mark_events_lost(id, 0).unwrap());
        let kinds: Vec<String> = j.events(id).unwrap().into_iter().map(|e| e.1).collect();
        assert_eq!(kinds, ["events_lost", "events_found", "events_lost"]);
        j.start_upload(id, 0, "u2").unwrap();
        j.mark_uploaded_events_found(id, 0).unwrap();
        // Without the flag it is a plain `mark_uploaded`.
        j.start_upload(id, 1, "u").unwrap();
        j.mark_uploaded_events_found(id, 1).unwrap();
        assert_eq!(j.events(id).unwrap().len(), 4);
    }

    #[test]
    fn only_a_tombstone_for_a_missing_file_is_taken_back() {
        let (_d, j, id) = setup();
        for i in 0..3 {
            begin(&j, id, i);
            j.seal_segment(&info(id, i)).unwrap();
        }
        // 0: given up for a missing file, tombstone not sent yet.
        let gap = Duration::from_secs(60);
        let since = j
            .note_gone(id, 0, SegmentFile::Video, gap)
            .unwrap()
            .since_ms;
        j.start_upload(id, 0, "u").unwrap();
        j.record_part(id, 0, &part(1)).unwrap();
        j.reset_upload(id, 0, "segment file went missing").unwrap();
        j.mark_lost_absent(id, 0, "segment file is missing")
            .unwrap();
        assert_eq!(j.absence(id, 0).unwrap().video_gone_ms, Some(since));
        // 1: the same, and the server has taken its tombstone.
        let sent = j
            .mark_lost_absent(id, 1, "segment file is missing")
            .unwrap();
        j.mark_event_sent(sent).unwrap();
        // 2: given up for another reason, though it was seen gone before.
        j.note_gone(id, 2, SegmentFile::Video, gap).unwrap();
        j.mark_lost_with_event(id, 2, "rejected by the server")
            .unwrap();
        assert_eq!(j.absence(id, 2).unwrap().video_gone_ms, None);

        let candidates: Vec<u32> = j
            .lost_for_absence()
            .unwrap()
            .iter()
            .map(|r| r.index)
            .collect();
        assert_eq!(candidates, [0, 1]);
        assert!(!j.recover_lost(id, 2).unwrap());
        assert_eq!(j.segment(id, 2).unwrap().unwrap().state, SegmentState::Lost);

        assert!(j.recover_lost(id, 0).unwrap());
        assert!(!j.recover_lost(id, 0).unwrap());
        let row = j.segment(id, 0).unwrap().unwrap();
        assert_eq!(row.state, SegmentState::Sealed);
        assert_eq!((row.upload_id, row.last_error), (None, None));
        assert_eq!(row.info, Some(info(id, 0)));
        assert_eq!(j.absence(id, 0).unwrap(), AbsenceRecord::default());
        assert!(j.parts(id, 0).unwrap().is_empty());
        // Its unsent tombstone is gone; the others are untouched.
        let unsent: Vec<(String, serde_json::Value)> = j
            .unsent_events()
            .unwrap()
            .into_iter()
            .map(|e| (e.2, e.3["index"].clone()))
            .collect();
        assert_eq!(
            unsent,
            [
                ("segment_lost".to_owned(), serde_json::json!(2)),
                ("segment_recovered".to_owned(), serde_json::json!(0)),
            ]
        );
        assert_eq!(j.pending_uploads().unwrap().len(), 1);
        // It can be given up again later, like any sealed segment.
        j.mark_lost_absent(id, 0, "segment file is missing")
            .unwrap();
        assert!(j.absence(id, 0).unwrap().video_gone_ms.is_some());
    }

    #[test]
    fn a_video_of_another_size_is_not_read_to_be_kept() {
        let (_d, j, id) = setup();
        begin(&j, id, 0);
        let video = j.base_dir().join("seg0.mp4");
        std::fs::write(&video, b"video-0").unwrap();
        let events = b"{\"t_hns\":1,\"type\":\"key\"}\n";
        std::fs::write(j.base_dir().join("seg0.jsonl"), events).unwrap();
        let info = info_of(id, 0, b"video-0");
        j.seal_segment(&info).unwrap();
        j.start_upload(id, 0, "u").unwrap();
        j.mark_uploaded(id, 0).unwrap();
        j.mark_verified(id, 0).unwrap();
        let server = server_copy(&info, Some(events));
        let reason = |r: anyhow::Result<u64>| match r.unwrap_err().downcast::<JournalError>() {
            Ok(JournalError::NotConfirmed { reason, .. }) => reason,
            other => panic!("{other:?}"),
        };
        // Another size, the same size with other bytes: both keep the
        // files, with the same reason.
        std::fs::write(&video, b"video-0 and more").unwrap();
        let grown = reason(j.prune_segment_files(id, 0, &server));
        std::fs::write(&video, b"video-1").unwrap();
        assert_eq!(reason(j.prune_segment_files(id, 0, &server)), grown);
        assert!(grown.contains("changed after it was sealed"));
        assert!(video.exists() && j.base_dir().join("seg0.jsonl").exists());
        // An events file the server does not hold keeps both files too.
        std::fs::write(&video, b"video-0").unwrap();
        std::fs::write(j.base_dir().join("seg0.jsonl"), b"{}\n").unwrap();
        let other = reason(j.prune_segment_files(id, 0, &server));
        assert!(other.contains("events file here"), "{other}");
        std::fs::write(j.base_dir().join("seg0.jsonl"), events).unwrap();
        assert_eq!(
            j.prune_segment_files(id, 0, &server).unwrap(),
            (b"video-0".len() + events.len()) as u64
        );
    }

    #[test]
    fn segment_files_are_pruned_only_once_verified() {
        let (_d, j, id) = setup();
        for i in 0..2 {
            begin(&j, id, i);
            std::fs::write(j.base_dir().join(format!("seg{i}.mp4")), b"video").unwrap();
            std::fs::write(j.base_dir().join(format!("seg{i}.jsonl")), b"{}\n").unwrap();
            j.seal_segment(&info_of(id, i, b"video")).unwrap();
        }
        let server = server_copy(&info_of(id, 0, b"video"), Some(b"{}\n"));
        assert!(
            j.prune_segment_files(id, 0, &server).is_err(),
            "sealed, not verified"
        );
        assert!(j.base_dir().join("seg0.mp4").exists());
        j.start_upload(id, 0, "u").unwrap();
        j.mark_uploaded(id, 0).unwrap();
        j.mark_verified(id, 0).unwrap();

        // Too young for a one hour window; due with no window.
        assert!(j
            .verified_with_files(Duration::from_secs(3600))
            .unwrap()
            .is_empty());
        let due = j.verified_with_files(Duration::ZERO).unwrap();
        assert_eq!(due.iter().map(|r| r.index).collect::<Vec<_>>(), vec![0]);
        assert_eq!(j.prune_segment_files(id, 0, &server).unwrap(), 8);
        assert!(!j.base_dir().join("seg0.mp4").exists());
        assert!(!j.base_dir().join("seg0.jsonl").exists());
        assert!(j.base_dir().join("seg1.mp4").exists());
        // Remembered, and the row is still there.
        assert!(j.verified_with_files(Duration::ZERO).unwrap().is_empty());
        assert_eq!(
            j.segment(id, 0).unwrap().unwrap().state,
            SegmentState::Verified
        );
        // Pruning again is harmless.
        assert_eq!(j.prune_segment_files(id, 0, &server).unwrap(), 0);
    }

    /// A verified segment whose storage is away (here: the session
    /// directory is a link to a volume that cannot be seen) is neither
    /// deleted nor recorded as pruned, and its session does not count as
    /// emptied. When the storage is back, pruning works as usual.
    #[cfg(unix)]
    #[test]
    fn unreachable_files_are_not_recorded_as_pruned() {
        let (_d, j, id) = setup();
        let elsewhere = tempfile::tempdir().unwrap();
        let volume = elsewhere.path().join("volume");
        std::fs::create_dir(&volume).unwrap();
        let dir = j.base_dir().join("linked");
        std::os::unix::fs::symlink(&volume, &dir).unwrap();
        let (video, events) = (dir.join("seg0.mp4"), dir.join("seg0.jsonl"));
        j.begin_segment(id, 0, &video, &events).unwrap();
        std::fs::write(&video, b"video").unwrap();
        std::fs::write(&events, b"{}\n").unwrap();
        j.seal_segment(&info_of(id, 0, b"video")).unwrap();
        j.start_upload(id, 0, "u").unwrap();
        j.mark_uploaded(id, 0).unwrap();
        j.mark_verified(id, 0).unwrap();
        assert!(!j.verified_files_all_gone(id).unwrap(), "files are there");

        // The volume goes away.
        let parked = elsewhere.path().join("detached");
        std::fs::rename(&volume, &parked).unwrap();
        assert!(!video.exists(), "the test needs the file out of sight");
        let server = server_copy(&info_of(id, 0, b"video"), Some(b"{}\n"));
        let err = j.prune_segment_files(id, 0, &server).unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<JournalError>(),
                Some(JournalError::FilesUnreachable { .. })
            ),
            "{err:#}"
        );
        assert_eq!(
            j.verified_with_files(Duration::ZERO).unwrap().len(),
            1,
            "not recorded as pruned"
        );
        assert!(!j.verified_files_all_gone(id).unwrap(), "only out of sight");

        // It comes back with everything on it.
        std::fs::rename(&parked, &volume).unwrap();
        assert!(video.exists() && events.exists());
        assert_eq!(j.prune_segment_files(id, 0, &server).unwrap(), 8);
        assert!(!video.exists() && !events.exists());
        assert!(j.verified_with_files(Duration::ZERO).unwrap().is_empty());
        assert!(j.verified_files_all_gone(id).unwrap());
    }

    /// Files deleted by hand from a directory that is there are gone, not
    /// unreachable.
    #[test]
    fn files_deleted_by_hand_count_as_gone() {
        let (_d, j, id) = setup();
        begin(&j, id, 0);
        std::fs::write(j.base_dir().join("seg0.mp4"), b"video").unwrap();
        j.seal_segment(&info_of(id, 0, b"video")).unwrap();
        j.start_upload(id, 0, "u").unwrap();
        j.mark_uploaded(id, 0).unwrap();
        j.mark_verified(id, 0).unwrap();
        assert!(!j.verified_files_all_gone(id).unwrap());
        std::fs::remove_file(j.base_dir().join("seg0.mp4")).unwrap();
        assert!(j.verified_files_all_gone(id).unwrap());
        let server = server_copy(&info_of(id, 0, b"video"), None);
        assert_eq!(j.prune_segment_files(id, 0, &server).unwrap(), 0);
    }

    /// Nothing is deleted unless the server holds the bytes that are on
    /// disk: a video whose events file the server does not have stays,
    /// and so does that events file.
    #[test]
    fn files_are_pruned_only_against_the_bytes_the_server_holds() {
        let (_d, j, id) = setup();
        let (video, events) = (b"video".as_slice(), b"{\"k\":1}\n".as_slice());
        let paths = |i: u32| {
            (
                j.base_dir().join(format!("seg{i}.mp4")),
                j.base_dir().join(format!("seg{i}.jsonl")),
            )
        };
        // 0: sealed with events. 1: sealed while its events file was out
        // of sight (no digest, as in rows of schema v2); it is back now.
        for (i, at_seal) in [(0, true), (1, false)] {
            begin(&j, id, i);
            std::fs::write(paths(i).0, video).unwrap();
            if at_seal {
                std::fs::write(paths(i).1, events).unwrap();
            }
            j.seal_segment(&info_of(id, i, video)).unwrap();
            std::fs::write(paths(i).1, events).unwrap();
            j.start_upload(id, i, "u").unwrap();
            j.mark_uploaded(id, i).unwrap();
            j.mark_verified(id, i).unwrap();
        }
        assert!(j.events_digest(id, 0).unwrap().is_some());
        assert!(j.events_digest(id, 1).unwrap().is_none());
        let info0 = info_of(id, 0, video);
        let kept = |i: u32, server: &ServerCopy, why: &str| {
            let err = j.prune_segment_files(id, i, server).unwrap_err();
            assert!(
                matches!(
                    err.downcast_ref::<JournalError>(),
                    Some(JournalError::NotConfirmed { .. })
                ),
                "{why}: {err:#}"
            );
            assert!(paths(i).0.exists() && paths(i).1.exists(), "{why}");
            let unpruned = j.verified_with_files(Duration::ZERO).unwrap();
            assert!(unpruned.iter().any(|r| r.index == i), "{why}");
        };
        for i in 0..2 {
            // The server verified an empty events file ("missing").
            kept(i, &server_copy(&info0, Some(b"")), "empty on the server");
            kept(i, &server_copy(&info0, None), "the server does not say");
            let mut other_video = server_copy(&info0, Some(events));
            other_video.sha256 = "0".repeat(64);
            kept(i, &other_video, "another video on the server");
            let mut other_size = server_copy(&info0, Some(events));
            other_size.events_size = Some(1);
            kept(i, &other_size, "another events size");
        }

        // The events file changed after sealing and the server holds the
        // changed one: it is not what was sealed, so everything stays.
        std::fs::write(paths(0).1, b"{}\n").unwrap();
        kept(0, &server_copy(&info0, Some(b"{}\n")), "not as sealed");
        // Sealed events that are neither here nor there keep the video.
        std::fs::remove_file(paths(0).1).unwrap();
        let err = j
            .prune_segment_files(id, 0, &server_copy(&info0, Some(b"")))
            .unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<JournalError>(),
                Some(JournalError::NotConfirmed { .. })
            ),
            "{err:#}"
        );
        assert!(paths(0).0.exists());
        // The server does hold what was sealed: the video may go.
        let server = server_copy(&info0, Some(events));
        assert_eq!(j.prune_segment_files(id, 0, &server).unwrap(), 5);

        // A video that changed on disk is not the one the server holds.
        std::fs::write(paths(1).0, b"other").unwrap();
        kept(1, &server, "video changed");
        std::fs::write(paths(1).0, video).unwrap();
        // Same bytes on both sides, hashed now: both files go.
        assert_eq!(
            j.prune_segment_files(id, 1, &server).unwrap(),
            (video.len() + events.len()) as u64
        );
        assert!(!paths(1).0.exists() && !paths(1).1.exists());
        assert!(j.verified_files_all_gone(id).unwrap());
    }

    #[test]
    fn filtered_prune_skips_ineligible_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let j = Journal::open(&dir.path().join("j.db")).unwrap();
        let mut ids = Vec::new();
        for day in 1..=3 {
            let m = meta(&format!("2026-01-0{day}T00:00:00Z"));
            j.create_session(&m, &dir.path().join(format!("s{day}")))
                .unwrap();
            j.set_session_state(m.session_id, SessionState::Stopped)
                .unwrap();
            ids.push(m.session_id);
        }
        let keep = ids[1];
        let pruned = j
            .prune_verified_where(0, false, |s| s.meta.session_id != keep)
            .unwrap();
        assert_eq!(pruned.len(), 2);
        assert!(!pruned.contains(&keep));
        assert_eq!(j.sessions().unwrap().len(), 1);
    }
}
