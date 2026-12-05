-- Storage lifecycle: per-session accounting of stored bytes, retention
-- marks on segments, and the bookkeeping of the storage job (runs and an
-- audit trail). See `docs/storage.md` and `server/src/lifecycle.rs`.
--
-- Schema only: every statement here changes the catalog and nothing
-- else, so the exclusive locks it takes on `segments` and `sessions` are
-- held for milliseconds whatever the size of the tables. The work that
-- reads rows is in the migrations after this one (`0004` fills the
-- counters, `0005` and `0006` build the retention indexes without
-- blocking writes). `docs/deploy.md` says what each costs.

ALTER TABLE segments
    -- When retention removed the verified segment file. The row stays
    -- `verified` (final states never change); the media route answers 410.
    ADD COLUMN video_expired_at  TIMESTAMPTZ,
    -- The same for the verified events file.
    ADD COLUMN events_expired_at TIMESTAMPTZ,
    -- When the session's processed watermark passed this segment: the
    -- moment it was first offered to consumers of the watermark feed, and
    -- the moment from which a recorder may prune its local copy. Set by
    -- `watermark::advance` in the transaction that moves the watermark.
    -- Retention windows count from here. NULL below the watermark means
    -- "before this migration": such a segment counts as offered when the
    -- migration ran (`storage_deployment.created_at`), never earlier.
    ADD COLUMN offered_at        TIMESTAMPTZ;

ALTER TABLE sessions
    -- Bytes of this session's verified objects that are in the bucket:
    -- segment files and events files, by their registered (and verified)
    -- sizes. Maintained by the trigger below, in the transaction that
    -- changes a segment, so a sum over sessions is always exact.
    ADD COLUMN stored_video_bytes  BIGINT  NOT NULL DEFAULT 0,
    ADD COLUMN stored_events_bytes BIGINT  NOT NULL DEFAULT 0,
    -- Verified segments whose segment file is in the bucket.
    ADD COLUMN stored_segments     INTEGER NOT NULL DEFAULT 0;

-- A segment counts while it is `verified` and not expired. Only a change
-- of that contribution touches the session row, and every statement that
-- changes it (the verifier's verdict, a retention expiry) has locked the
-- session row first, which is the lock order everywhere. Statements that
-- leave the contribution alone (upload start, complete, a failed verdict,
-- a tombstone) do not touch the session row here.
CREATE FUNCTION segments_account() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    old_video  BIGINT  := 0;
    old_events BIGINT  := 0;
    old_count  INTEGER := 0;
    new_video  BIGINT  := 0;
    new_events BIGINT  := 0;
    new_count  INTEGER := 0;
BEGIN
    IF TG_OP <> 'INSERT' AND OLD.state = 'verified' THEN
        IF OLD.video_expired_at IS NULL THEN
            old_video := COALESCE(OLD.size_bytes, 0);
            old_count := 1;
        END IF;
        IF OLD.events_expired_at IS NULL THEN
            old_events := COALESCE(OLD.events_size, 0);
        END IF;
    END IF;
    IF TG_OP <> 'DELETE' AND NEW.state = 'verified' THEN
        IF NEW.video_expired_at IS NULL THEN
            new_video := COALESCE(NEW.size_bytes, 0);
            new_count := 1;
        END IF;
        IF NEW.events_expired_at IS NULL THEN
            new_events := COALESCE(NEW.events_size, 0);
        END IF;
    END IF;
    IF TG_OP = 'UPDATE' AND OLD.session_id = NEW.session_id THEN
        IF new_video <> old_video OR new_events <> old_events OR new_count <> old_count THEN
            UPDATE sessions
               SET stored_video_bytes  = stored_video_bytes  + new_video  - old_video,
                   stored_events_bytes = stored_events_bytes + new_events - old_events,
                   stored_segments     = stored_segments     + new_count  - old_count
             WHERE id = NEW.session_id;
        END IF;
        RETURN NULL;
    END IF;
    IF old_video <> 0 OR old_events <> 0 OR old_count <> 0 THEN
        -- No row to update when the session itself is being deleted.
        UPDATE sessions
           SET stored_video_bytes  = stored_video_bytes  - old_video,
               stored_events_bytes = stored_events_bytes - old_events,
               stored_segments     = stored_segments     - old_count
         WHERE id = OLD.session_id;
    END IF;
    IF new_video <> 0 OR new_events <> 0 OR new_count <> 0 THEN
        UPDATE sessions
           SET stored_video_bytes  = stored_video_bytes  + new_video,
               stored_events_bytes = stored_events_bytes + new_events,
               stored_segments     = stored_segments     + new_count
         WHERE id = NEW.session_id;
    END IF;
    RETURN NULL;
END;
$$;

CREATE TRIGGER segments_account
    AFTER INSERT OR UPDATE OR DELETE ON segments
    FOR EACH ROW EXECUTE FUNCTION segments_account();

-- Per-device sums walk a device's sessions; the totals and the
-- "sessions that should have objects" scan walk this index.
CREATE INDEX sessions_stored ON sessions (id)
    WHERE stored_video_bytes > 0 OR stored_events_bytes > 0;

-- One row: which deployment this database is. The storage job writes the
-- id into a marker object in the bucket and refuses to delete anything
-- when the bucket's marker names another database, or names a later
-- `enforce_seq` than this one has (the database was restored from a
-- backup taken before the bucket's current state).
CREATE TABLE storage_deployment (
    singleton     BOOLEAN PRIMARY KEY DEFAULT true CHECK (singleton),
    deployment_id UUID NOT NULL DEFAULT gen_random_uuid(),
    -- Counts the enforcing runs this database has admitted.
    enforce_seq   BIGINT NOT NULL DEFAULT 0,
    -- When this migration ran. Segments already inside a watermark then
    -- count as offered at this time.
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
INSERT INTO storage_deployment DEFAULT VALUES;

-- One row per run of the storage job. The newest row tells every server
-- instance when the job last started, so the interval is kept across
-- instances; the run itself is serialized by an advisory lock.
CREATE TABLE storage_runs (
    id          BIGSERIAL PRIMARY KEY,
    started_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    finished_at TIMESTAMPTZ,
    -- dry_run or enforce.
    mode        TEXT NOT NULL CHECK (mode IN ('dry_run', 'enforce')),
    -- Counters of the run (see `RunStats` in `server/src/lifecycle.rs`).
    stats       JSONB,
    -- Set when the run ended early.
    error       TEXT
);

-- Audit trail: one row for every object the storage job deleted, every
-- multipart upload it aborted, and every segment whose data retention
-- expired. No foreign keys: the trail outlives sessions and devices.
CREATE TABLE storage_audit (
    id           BIGSERIAL PRIMARY KEY,
    run_id       BIGINT NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- delete: an object was deleted. abort: a multipart upload was
    -- aborted. missing: a verified row's object is not in the bucket
    -- (an observation; nothing was deleted). refused: the run declined
    -- to delete what the row describes (one row per refusal, not per
    -- object; `object_key` is the prefix and `detail` says why).
    action       TEXT NOT NULL
                 CHECK (action IN ('delete', 'abort', 'missing', 'refused')),
    -- Why (see `Reason` in `server/src/lifecycle.rs`).
    reason       TEXT NOT NULL,
    object_key   TEXT NOT NULL,
    -- `abort` only.
    upload_id    TEXT,
    -- Size of the object, or of the parts of the aborted upload, if known.
    bytes        BIGINT,
    session_id   UUID,
    idx          INTEGER,
    device_id    UUID,
    -- The job ran in dry-run mode: this is what it would have done.
    dry_run      BOOLEAN NOT NULL,
    -- When storage confirmed the delete or abort. NULL on a `delete` or
    -- `abort` row that is not a dry run: the call failed or its outcome
    -- is unknown, and a later run tries again.
    completed_at TIMESTAMPTZ,
    detail       TEXT
);

CREATE INDEX storage_audit_session ON storage_audit (session_id, id);
-- Dry runs and `missing` observations repeat every run: one row per
-- finding, however often it is found again.
CREATE UNIQUE INDEX storage_audit_repeat
    ON storage_audit (object_key, action, reason, COALESCE(upload_id, ''))
    WHERE dry_run OR action = 'missing';
