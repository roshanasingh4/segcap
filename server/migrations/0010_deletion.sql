-- Deleting a session, or everything of a device, on request (see
-- "Deletion" in docs/storage.md).
--
-- `deletions`: one row per request, dry runs included. It is the job
-- (a worker takes it under a lease and works through it) and the audit
-- record: who asked, why, what was removed. Rows are never deleted.
CREATE TABLE deletions (
    id              BIGSERIAL PRIMARY KEY,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    scope           TEXT NOT NULL CHECK (scope IN ('session', 'device')),
    -- The session (scope `session`), and the device it belongs to or
    -- the device whose data goes (scope `device`).
    session_id      UUID,
    device_id       UUID NOT NULL,
    actor           TEXT NOT NULL,
    reason          TEXT NOT NULL,
    dry_run         BOOLEAN NOT NULL,
    -- `preview`: a dry run, nothing to do. `pending`: rows not removed
    -- yet. `sweeping`: rows removed, objects being removed; the last
    -- sweep waits until no presigned URL issued before can still write.
    -- `completed`: done.
    state           TEXT NOT NULL
                    CHECK (state IN ('preview', 'pending', 'sweeping', 'completed')),
    -- What the request found when it was made.
    found           JSONB NOT NULL DEFAULT '{}'::jsonb,
    -- What was removed so far.
    removed         JSONB NOT NULL DEFAULT '{}'::jsonb,
    rows_deleted_at TIMESTAMPTZ,
    not_before      TIMESTAMPTZ NOT NULL DEFAULT now(),
    completed_at    TIMESTAMPTZ,
    lease_until     TIMESTAMPTZ,
    lease_token     UUID,
    attempts        INTEGER NOT NULL DEFAULT 0,
    last_error      TEXT,
    CHECK ((scope = 'session') = (session_id IS NOT NULL))
);

CREATE INDEX deletions_open ON deletions (not_before)
    WHERE state IN ('pending', 'sweeping');
-- At most one deletion at work per session and per device, whatever
-- asks for it and however many ask at once.
CREATE UNIQUE INDEX deletions_one_open_per_session ON deletions (session_id)
    WHERE state IN ('pending', 'sweeping') AND scope = 'session';
CREATE UNIQUE INDEX deletions_one_open_per_device ON deletions (device_id)
    WHERE state IN ('pending', 'sweeping') AND scope = 'device';

-- Tombstones: a session that was deleted stays deleted. Its id cannot
-- be registered again and uploads for it are refused. `swept_at` is set
-- when the last sweep of its objects is done; until then the storage
-- job leaves whatever is under its keys to the deletion.
CREATE TABLE deleted_sessions (
    session_id  UUID PRIMARY KEY,
    device_id   UUID NOT NULL,
    deletion_id BIGINT NOT NULL REFERENCES deletions (id),
    deleted_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    swept_at    TIMESTAMPTZ
);

CREATE INDEX deleted_sessions_deletion ON deleted_sessions (deletion_id, session_id);
CREATE INDEX deleted_sessions_open ON deleted_sessions (session_id) WHERE swept_at IS NULL;

CREATE TABLE deleted_devices (
    device_id   UUID PRIMARY KEY,
    deletion_id BIGINT NOT NULL REFERENCES deletions (id),
    deleted_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Work table: the objects and multipart uploads a deletion has counted,
-- so that each is counted once however many workers come by and however
-- often a step is repeated. An object written again under the same key
-- has another modification time and is another row. Emptied when the
-- deletion completes; not part of the record.
CREATE TABLE deletion_objects (
    deletion_id BIGINT NOT NULL REFERENCES deletions (id),
    object_key  TEXT NOT NULL,
    -- The object's modification time, or the id of a multipart upload.
    version     TEXT NOT NULL,
    bytes       BIGINT NOT NULL,
    PRIMARY KEY (deletion_id, object_key, version)
);

-- The record stays, and stays as it was written. Rows are never
-- removed. Of a deletion, only what the worker must advance may change:
-- its state (forwards), what it removed, its times, its lease and its
-- last error; once it is completed, or if it was a dry run, nothing.
-- Of a tombstone, only `swept_at`, once.
CREATE FUNCTION deletion_records_stay() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION '% rows are never removed', TG_TABLE_NAME;
END
$$;

CREATE FUNCTION deletions_change_forwards_only() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF (NEW.id, NEW.created_at, NEW.scope, NEW.session_id, NEW.device_id, NEW.actor,
        NEW.reason, NEW.dry_run, NEW.found)
       IS DISTINCT FROM
       (OLD.id, OLD.created_at, OLD.scope, OLD.session_id, OLD.device_id, OLD.actor,
        OLD.reason, OLD.dry_run, OLD.found) THEN
        RAISE EXCEPTION 'a deletion''s request cannot be changed';
    END IF;
    IF OLD.state IN ('preview', 'completed') THEN
        -- Finished: only the lease a worker still holds may be let go.
        IF (NEW.state, NEW.removed, NEW.rows_deleted_at, NEW.completed_at, NEW.attempts)
           IS DISTINCT FROM
           (OLD.state, OLD.removed, OLD.rows_deleted_at, OLD.completed_at, OLD.attempts)
           OR OLD.state = 'preview' THEN
            RAISE EXCEPTION 'a % deletion cannot be changed', OLD.state;
        END IF;
    ELSIF NOT ((OLD.state, NEW.state) IN (('pending', 'pending'), ('pending', 'sweeping'),
                                          ('sweeping', 'sweeping'), ('sweeping', 'completed')))
    THEN
        RAISE EXCEPTION 'a deletion cannot go from % to %', OLD.state, NEW.state;
    END IF;
    RETURN NEW;
END
$$;

CREATE FUNCTION deleted_sessions_swept_once() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF (NEW.session_id, NEW.device_id, NEW.deletion_id, NEW.deleted_at)
       IS DISTINCT FROM (OLD.session_id, OLD.device_id, OLD.deletion_id, OLD.deleted_at)
       OR OLD.swept_at IS NOT NULL THEN
        RAISE EXCEPTION 'a tombstone cannot be changed';
    END IF;
    RETURN NEW;
END
$$;

CREATE FUNCTION deletion_records_unchanged() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION '% rows are never changed', TG_TABLE_NAME;
END
$$;

CREATE TRIGGER deletions_stay BEFORE DELETE ON deletions
    FOR EACH ROW EXECUTE FUNCTION deletion_records_stay();
CREATE TRIGGER deletions_stay_truncate BEFORE TRUNCATE ON deletions
    FOR EACH STATEMENT EXECUTE FUNCTION deletion_records_stay();
CREATE TRIGGER deletions_forwards BEFORE UPDATE ON deletions
    FOR EACH ROW EXECUTE FUNCTION deletions_change_forwards_only();
CREATE TRIGGER deleted_sessions_stay BEFORE DELETE ON deleted_sessions
    FOR EACH ROW EXECUTE FUNCTION deletion_records_stay();
CREATE TRIGGER deleted_sessions_stay_truncate BEFORE TRUNCATE ON deleted_sessions
    FOR EACH STATEMENT EXECUTE FUNCTION deletion_records_stay();
CREATE TRIGGER deleted_sessions_swept BEFORE UPDATE ON deleted_sessions
    FOR EACH ROW EXECUTE FUNCTION deleted_sessions_swept_once();
CREATE TRIGGER deleted_devices_stay BEFORE DELETE ON deleted_devices
    FOR EACH ROW EXECUTE FUNCTION deletion_records_stay();
CREATE TRIGGER deleted_devices_stay_truncate BEFORE TRUNCATE ON deleted_devices
    FOR EACH STATEMENT EXECUTE FUNCTION deletion_records_stay();
CREATE TRIGGER deleted_devices_unchanged BEFORE UPDATE ON deleted_devices
    FOR EACH ROW EXECUTE FUNCTION deletion_records_unchanged();

-- The key both a registration and a deletion of a session id take, so
-- that one of them sees the other.
CREATE FUNCTION session_deletion_key(id UUID) RETURNS BIGINT
LANGUAGE sql IMMUTABLE AS $$
    SELECT hashtextextended('segcap-session-deletion:' || id::text, 0)
$$;

-- No session row for a deleted id, whatever inserts it. The lock makes
-- an insert that races the deletion wait for it; the check then sees
-- the tombstone (each statement of the function reads afresh).
CREATE FUNCTION sessions_refuse_deleted() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_advisory_xact_lock(session_deletion_key(NEW.id));
    IF EXISTS (SELECT 1 FROM deleted_sessions WHERE session_id = NEW.id) THEN
        RAISE EXCEPTION 'session % was deleted', NEW.id USING ERRCODE = 'SC410';
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER sessions_refuse_deleted BEFORE INSERT ON sessions
    FOR EACH ROW EXECUTE FUNCTION sessions_refuse_deleted();
