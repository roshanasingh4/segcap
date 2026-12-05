-- segcap server schema, v1.
--
-- Secrets are never stored: device tokens are kept as SHA-256 hashes.
-- Session-clock times are BIGINT HNS (100 ns units), wall-clock times are
-- TIMESTAMPTZ.

CREATE TABLE devices (
    id             UUID PRIMARY KEY,
    name           TEXT NOT NULL,
    os_version     TEXT NOT NULL,
    token_hash     BYTEA NOT NULL UNIQUE,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_seen_at   TIMESTAMPTZ,
    last_heartbeat JSONB
);

CREATE TABLE sessions (
    id                 UUID PRIMARY KEY,
    device_id          UUID NOT NULL REFERENCES devices (id) ON DELETE CASCADE,
    meta               JSONB NOT NULL,
    state              TEXT NOT NULL DEFAULT 'recording'
                       CHECK (state IN ('recording', 'stopped', 'interrupted')),
    -- Extracted from meta for listing and filtering.
    started_at         TIMESTAMPTZ NOT NULL,
    width              INTEGER NOT NULL,
    height             INTEGER NOT NULL,
    fps                INTEGER NOT NULL,
    video_codec        TEXT NOT NULL,
    encoder_name       TEXT NOT NULL,
    hardware_encoder   BOOLEAN NOT NULL,
    segment_target_hns BIGINT NOT NULL,
    last_heartbeat     JSONB,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at         TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX sessions_device_started ON sessions (device_id, started_at DESC);
CREATE INDEX sessions_started ON sessions (started_at DESC);

CREATE TABLE segments (
    session_id    UUID NOT NULL REFERENCES sessions (id) ON DELETE CASCADE,
    idx           INTEGER NOT NULL CHECK (idx >= 0),
    state         TEXT NOT NULL
                  CHECK (state IN ('pending', 'uploaded', 'verified', 'failed', 'lost')),
    -- SegmentInfo as sent by the client. NULL only for `lost` tombstones the
    -- client reported without ever sealing the segment.
    info          JSONB,
    sha256        TEXT,
    size_bytes    BIGINT,
    start_hns     BIGINT,
    duration_hns  BIGINT,
    recovered     BOOLEAN NOT NULL DEFAULT false,
    upload_id     TEXT,
    part_size     BIGINT,
    events_size   BIGINT,
    events_sha256 TEXT,
    -- Filled by verification.
    init_len      BIGINT,
    -- [{"offset": u64, "length": u64, "duration_hns": i64}, ...]
    fragments     JSONB,
    -- Probe facts: width, height, has_audio, sample counts.
    probe         JSONB,
    error         TEXT,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    uploaded_at   TIMESTAMPTZ,
    verified_at   TIMESTAMPTZ,
    PRIMARY KEY (session_id, idx)
);

CREATE TABLE session_events (
    id              BIGSERIAL PRIMARY KEY,
    session_id      UUID NOT NULL REFERENCES sessions (id) ON DELETE CASCADE,
    client_event_id BIGINT NOT NULL,
    kind            TEXT NOT NULL,
    detail          JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (session_id, client_event_id)
);

-- Background work, claimed with FOR UPDATE SKIP LOCKED so any number of
-- workers (in any number of server processes) can share the queue.
CREATE TABLE jobs (
    id          BIGSERIAL PRIMARY KEY,
    kind        TEXT NOT NULL,
    payload     JSONB NOT NULL,
    run_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    attempts    INTEGER NOT NULL DEFAULT 0,
    max_attempts INTEGER NOT NULL DEFAULT 8,
    locked_at   TIMESTAMPTZ,
    last_error  TEXT,
    -- Set when the job gave up after max_attempts; kept for inspection.
    dead_at     TIMESTAMPTZ,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX jobs_runnable ON jobs (run_at) WHERE dead_at IS NULL;
