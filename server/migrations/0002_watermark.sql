-- Processed watermark, verify queue priority, events integrity and
-- bookkeeping for stale verified copies.

-- Per-session processed watermark. `final_through` is the number of
-- leading segment indexes that are all final (`verified` or `lost`), the
-- same prefix the playlist lists from. It only ever grows: final states
-- never change. It is advanced in the transaction that makes a segment
-- final (see `server/src/watermark.rs`).
ALTER TABLE sessions
    ADD COLUMN final_through     INTEGER NOT NULL DEFAULT 0 CHECK (final_through >= 0),
    -- End time (session clock, HNS) of the last verified segment in the prefix.
    ADD COLUMN watermark_hns     BIGINT NOT NULL DEFAULT 0,
    -- `lost` segments among the first `final_through`.
    ADD COLUMN lost_in_prefix    INTEGER NOT NULL DEFAULT 0 CHECK (lost_in_prefix >= 0),
    -- When the watermark last advanced. Strictly increasing across the
    -- whole table in commit order, so it is a gapless feed cursor.
    ADD COLUMN watermark_at      TIMESTAMPTZ,
    -- When the owning device last sent a heartbeat naming this session.
    ADD COLUMN last_heartbeat_at TIMESTAMPTZ;

-- Sessions that existed before this migration.
WITH pre AS (
    SELECT s.id,
           COALESCE(
               (SELECT min(c.rn)
                  FROM (SELECT g.idx, g.state,
                               row_number() OVER (ORDER BY g.idx) - 1 AS rn
                          FROM segments g WHERE g.session_id = s.id) c
                 WHERE c.idx <> c.rn OR c.state NOT IN ('verified', 'lost')),
               (SELECT count(*) FROM segments g WHERE g.session_id = s.id)
           )::INTEGER AS ft
      FROM sessions s
)
UPDATE sessions s
   SET final_through = pre.ft,
       lost_in_prefix = (SELECT count(*) FROM segments g
                          WHERE g.session_id = s.id AND g.idx < pre.ft AND g.state = 'lost'),
       -- As `advance()` computes it: the largest end time among the
       -- verified segments of the prefix (not that of the last one).
       watermark_hns = COALESCE(
           (SELECT max(g.start_hns + g.duration_hns) FROM segments g
             WHERE g.session_id = s.id AND g.idx < pre.ft AND g.state = 'verified'
               AND g.start_hns IS NOT NULL AND g.duration_hns IS NOT NULL), 0),
       -- Distinct, increasing values in id order, all of them in the
       -- past however many sessions there are: the last session gets
       -- one microsecond before the start of this transaction and each
       -- one before it a microsecond less.
       watermark_at = now() - ((row_number_by_id.total - row_number_by_id.n + 1)
                               * interval '1 microsecond')
  FROM pre
  JOIN (SELECT id, row_number() OVER (ORDER BY id) AS n, count(*) OVER () AS total
          FROM sessions) row_number_by_id
    ON row_number_by_id.id = pre.id
 WHERE s.id = pre.id AND pre.ft > 0;

-- The "latest processed batch" feed: keyset on (watermark_at, id).
CREATE INDEX sessions_watermark_feed ON sessions (watermark_at, id)
    WHERE watermark_at IS NOT NULL;

ALTER TABLE devices
    -- When a verify job of this device was last claimed: round-robin
    -- between devices within one priority class.
    ADD COLUMN verify_claimed_at TIMESTAMPTZ;

ALTER TABLE jobs
    -- 0: segments of a session that was recording when they were uploaded
    -- (the live lane). 1: backfill. Lower is claimed first.
    ADD COLUMN priority  SMALLINT NOT NULL DEFAULT 1,
    ADD COLUMN device_id UUID;

-- Claiming probes this index per priority class and device, in `run_at`
-- order (see `CLAIM_SQL` in `server/src/jobs.rs`): no claim reads or sorts
-- the whole queue.
DROP INDEX jobs_runnable;
CREATE INDEX jobs_claim ON jobs (priority, device_id, run_at, id) WHERE dead_at IS NULL;

-- The device list is paged on this key, which never changes for a device.
CREATE INDEX devices_created ON devices (created_at DESC, id DESC);

ALTER TABLE segments
    -- JSON Lines count the client declared for the events file, replaced by
    -- the verifier's own count once it has read the whole file.
    ADD COLUMN events_count  BIGINT CHECK (events_count >= 0),
    -- ok, missing, paused, dropped:<n> (client), or invalid:<n> and
    -- count_mismatch (verifier).
    ADD COLUMN events_status TEXT,
    -- Upload ids this row held before its current one. Their verified
    -- copies, if any were made, are deleted by the verifier or the sweep.
    ADD COLUMN stale_uploads TEXT[] NOT NULL DEFAULT '{}';

CREATE INDEX segments_stale_uploads ON segments (session_id, idx)
    WHERE stale_uploads <> '{}';
