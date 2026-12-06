-- Re-enrolment keeps the device id (see "Enrolling again" in
-- docs/api.md).
--
-- An installation that sends a secret of its own when it enrols is
-- found by it when it enrols again: the same device row is given a new
-- token instead of a new row being made. Only the SHA-256 hash of the
-- secret is stored, like the token's. Rows of installations that never
-- sent one keep NULL.
ALTER TABLE devices
    ADD COLUMN installation_hash BYTEA,
    ADD COLUMN reenrolled_at     TIMESTAMPTZ;

CREATE UNIQUE INDEX devices_installation ON devices (installation_hash)
    WHERE installation_hash IS NOT NULL;
