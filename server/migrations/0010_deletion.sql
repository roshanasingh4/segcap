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

CREATE FUNCTION deletion_records_stay() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION '% rows are never removed', TG_TABLE_NAME;
END
$$;

CREATE TRIGGER deletions_stay BEFORE DELETE ON deletions
    FOR EACH ROW EXECUTE FUNCTION deletion_records_stay();
CREATE TRIGGER deletions_stay_truncate BEFORE TRUNCATE ON deletions
    FOR EACH STATEMENT EXECUTE FUNCTION deletion_records_stay();
CREATE TRIGGER deleted_sessions_stay BEFORE DELETE ON deleted_sessions
    FOR EACH ROW EXECUTE FUNCTION deletion_records_stay();
CREATE TRIGGER deleted_sessions_stay_truncate BEFORE TRUNCATE ON deleted_sessions
    FOR EACH STATEMENT EXECUTE FUNCTION deletion_records_stay();
CREATE TRIGGER deleted_devices_stay BEFORE DELETE ON deleted_devices
    FOR EACH ROW EXECUTE FUNCTION deletion_records_stay();
CREATE TRIGGER deleted_devices_stay_truncate BEFORE TRUNCATE ON deleted_devices
    FOR EACH STATEMENT EXECUTE FUNCTION deletion_records_stay();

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
