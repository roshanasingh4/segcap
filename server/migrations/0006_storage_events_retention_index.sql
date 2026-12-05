-- no-transaction
-- Retention scan for events files: verified segments whose events file is
-- still stored, oldest verdict first. A segment leaves the index when the
-- file is expired, so a scan never walks over what it already handled.
--
-- Built CONCURRENTLY, which is why this migration runs outside a
-- transaction and holds one statement: writes to `segments` go on while
-- the index is built (two passes over the table). If the build is
-- interrupted Postgres leaves an invalid index behind: drop
-- `segments_events_retention` by hand and start the server again.
CREATE INDEX CONCURRENTLY IF NOT EXISTS segments_events_retention
    ON segments (verified_at, session_id, idx)
    WHERE state = 'verified' AND events_expired_at IS NULL;
