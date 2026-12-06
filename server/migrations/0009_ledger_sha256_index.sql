-- no-transaction
-- Finding a verified segment with the same bytes as another one (the
-- ledger's replayed-content rule) by its SHA-256.
--
-- Built CONCURRENTLY, which is why this migration runs outside a
-- transaction and holds one statement. If the build is interrupted
-- Postgres leaves an invalid index behind: drop `segments_sha256` by
-- hand and start the server again.
CREATE INDEX CONCURRENTLY segments_sha256
    ON segments (sha256, uploaded_at, session_id, idx)
    WHERE state = 'verified';
