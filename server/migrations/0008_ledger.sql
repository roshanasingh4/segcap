-- The accepted-hours ledger (see docs/ledger.md).
--
-- `segment_facts`: what one verified segment's events file says, reduced
-- to numbers and short spans. Derived data: it can be computed again
-- from the events file while that is stored, and it goes with its
-- session. The events file is the device's to write, so the size of a
-- row is bounded here as well as in the code that writes it.
CREATE TABLE segment_facts (
    session_id    UUID NOT NULL REFERENCES sessions (id) ON DELETE CASCADE,
    idx           INTEGER NOT NULL,
    -- The upload the facts were read from. A segment uploaded again gets
    -- new facts.
    upload_id     TEXT NOT NULL,
    -- The version of the code that computed `facts`, and the newest
    -- version that looked at the row. They differ when the events file
    -- was gone by the time a newer version came by: the old facts stay.
    facts_version   INTEGER NOT NULL,
    checked_version INTEGER NOT NULL,
    facts           JSONB NOT NULL CHECK (octet_length(facts::text) <= 32768),
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (session_id, idx)
);

-- One row per session ever assessed: where its ledger stands. This is
-- the sum of the session's entries, kept so that lists and totals do not
-- add entries up. No foreign key: the row outlives the session.
CREATE TABLE ledger_sessions (
    session_id       UUID PRIMARY KEY,
    device_id        UUID NOT NULL,
    started_at       TIMESTAMPTZ NOT NULL,
    -- Assessed time, in 100 ns units: accepted, and rejected by reason.
    accepted_hns     BIGINT NOT NULL DEFAULT 0,
    rejected         JSONB NOT NULL DEFAULT '{}'::jsonb,
    rejected_hns     BIGINT NOT NULL DEFAULT 0,
    -- Time uploaded or declared but not final yet, as of `assessed_at`.
    pending_hns      BIGINT NOT NULL DEFAULT 0,
    -- The sum of manual adjustments.
    adjusted_hns     BIGINT NOT NULL DEFAULT 0,
    -- Segments below this index are assessed.
    assessed_through INTEGER NOT NULL DEFAULT 0,
    rule_key         TEXT NOT NULL DEFAULT '',
    signals          JSONB NOT NULL DEFAULT '[]'::jsonb,
    -- The wall-clock span the session's assessed segments cover.
    wall_start       TIMESTAMPTZ,
    wall_end         TIMESTAMPTZ,
    entries          INTEGER NOT NULL DEFAULT 0,
    -- Counts the assessments written. An assessment reads the session
    -- without holding a lock and writes only if this still has the
    -- value it read.
    assessments      BIGINT NOT NULL DEFAULT 0,
    assessed_at      TIMESTAMPTZ,
    deleted_at       TIMESTAMPTZ,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX ledger_sessions_device ON ledger_sessions (device_id, started_at DESC, session_id);
CREATE INDEX ledger_sessions_started ON ledger_sessions (started_at DESC, session_id);
-- Sessions that count for less than nothing: an adjustment took time
-- away and a later assessment accepted less than was there then.
CREATE INDEX ledger_sessions_below_zero ON ledger_sessions (session_id)
    WHERE accepted_hns + adjusted_hns < 0;

-- The ledger itself. One row per change: an assessment whose result
-- differs from the one before it, a manual adjustment, a deletion. Rows
-- are never changed or removed (the trigger below refuses), so the
-- history of what was accepted, when and under which rules stays.
-- Numbers only: no application names, titles or other recorded content.
--
-- `id` and `created_at` are assigned by the trigger below, in commit
-- order: a reader that has seen every entry up to an id, or up to a
-- time that has passed, never finds an earlier one appear afterwards.
CREATE SEQUENCE ledger_entries_id_seq;
CREATE TABLE ledger_entries (
    id                 BIGINT PRIMARY KEY,
    session_id         UUID NOT NULL,
    device_id          UUID NOT NULL,
    seq                INTEGER NOT NULL,
    created_at         TIMESTAMPTZ NOT NULL,
    kind               TEXT NOT NULL CHECK (kind IN ('assessment', 'adjustment', 'deletion')),
    rule_version       INTEGER NOT NULL,
    rule_key           TEXT NOT NULL,
    -- The change this entry makes.
    accepted_delta_hns BIGINT NOT NULL,
    rejected_delta     JSONB NOT NULL DEFAULT '{}'::jsonb,
    -- Where the session stands after it.
    accepted_hns       BIGINT NOT NULL,
    rejected           JSONB NOT NULL DEFAULT '{}'::jsonb,
    adjusted_hns       BIGINT NOT NULL,
    assessed_through   INTEGER NOT NULL,
    -- Adjustments and deletions: who and why.
    actor              TEXT,
    reason             TEXT,
    detail             JSONB NOT NULL DEFAULT '{}'::jsonb,
    -- Adjustments: the caller's key. The same key for the same session
    -- is the same adjustment, however often it is sent.
    idempotency_key    TEXT,
    UNIQUE (session_id, seq)
);

CREATE INDEX ledger_entries_created ON ledger_entries (created_at, id);
CREATE INDEX ledger_entries_device ON ledger_entries (device_id, id);
CREATE UNIQUE INDEX ledger_entries_idempotency ON ledger_entries (session_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL;

-- Entries get their id and time here, whatever the insert says, under
-- a lock that is held until the inserting transaction commits. Appends
-- are therefore one at a time, and both values grow in commit order.
-- (The lock key is "SEGCAPLE". Each statement of the function reads
-- afresh under READ COMMITTED, which is what every writer uses, so the
-- newest entry it sees is the one committed just before.)
CREATE FUNCTION ledger_entries_in_commit_order() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_advisory_xact_lock(6000280432725216325);
    NEW.id := nextval('ledger_entries_id_seq');
    NEW.created_at := GREATEST(
        clock_timestamp(),
        COALESCE((SELECT created_at FROM ledger_entries ORDER BY id DESC LIMIT 1),
                 '-infinity'::timestamptz) + interval '1 microsecond');
    RETURN NEW;
END
$$;

CREATE TRIGGER ledger_entries_commit_order
    BEFORE INSERT ON ledger_entries
    FOR EACH ROW EXECUTE FUNCTION ledger_entries_in_commit_order();

CREATE FUNCTION ledger_entries_append_only() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'ledger_entries is append-only';
END
$$;

CREATE TRIGGER ledger_entries_no_change
    BEFORE UPDATE OR DELETE ON ledger_entries
    FOR EACH ROW EXECUTE FUNCTION ledger_entries_append_only();

CREATE TRIGGER ledger_entries_no_truncate
    BEFORE TRUNCATE ON ledger_entries
    FOR EACH STATEMENT EXECUTE FUNCTION ledger_entries_append_only();

-- Sessions waiting to be assessed. `seq` counts the marks: a worker
-- removes the row only if nothing marked the session again while it
-- worked. `lease_until` keeps two workers off one session; a worker that
-- dies leaves a lease that runs out.
CREATE TABLE ledger_dirty (
    session_id  UUID PRIMARY KEY,
    seq         BIGINT NOT NULL DEFAULT 1,
    not_before  TIMESTAMPTZ NOT NULL DEFAULT now(),
    lease_until TIMESTAMPTZ,
    lease_token UUID
);

CREATE INDEX ledger_dirty_due ON ledger_dirty (not_before);

-- A session is assessed again whenever its final prefix grows or its
-- state changes, whichever code path did it.
CREATE FUNCTION ledger_mark_dirty() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO ledger_dirty (session_id) VALUES (NEW.id)
    ON CONFLICT (session_id) DO UPDATE SET seq = ledger_dirty.seq + 1;
    RETURN NULL;
END
$$;

CREATE TRIGGER sessions_ledger_dirty_update
    AFTER UPDATE OF final_through, state ON sessions
    FOR EACH ROW
    WHEN (OLD.final_through IS DISTINCT FROM NEW.final_through
          OR OLD.state IS DISTINCT FROM NEW.state)
    EXECUTE FUNCTION ledger_mark_dirty();

-- Sessions that exist already, and every session again after a change
-- of rules, are queued by the ledger worker a few hundred at a time:
-- it walks the sessions by id and keeps its place here. Nothing is
-- queued by this migration, so it holds no lock on `sessions` beyond
-- the moment it takes to add the trigger.
CREATE TABLE ledger_catchup (
    only_row   BOOLEAN PRIMARY KEY DEFAULT true CHECK (only_row),
    -- The rules the walk is for. Other rules: the walk starts over.
    rule_key   TEXT NOT NULL DEFAULT '',
    -- Sessions up to this id were looked at. NULL: none yet.
    cursor     UUID,
    done       BOOLEAN NOT NULL DEFAULT false,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
INSERT INTO ledger_catchup DEFAULT VALUES;
