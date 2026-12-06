-- Remote configuration and the kill switch. See
-- `server/src/remote_config.rs` and `docs/api.md`.
--
-- Two small tables; nothing existing is touched.

-- One document for all devices (scope `default`, no device id) and at
-- most one per device (scope = the device id as text). A row is never
-- deleted: clearing a scope stores an empty document, so `version`
-- only ever grows.
CREATE TABLE remote_config (
    scope      TEXT PRIMARY KEY,
    -- NULL for the default scope. No foreign key: a document may be
    -- written for a device before it enrolls, and the audit trail
    -- outlives devices.
    device_id  UUID UNIQUE,
    version    BIGINT NOT NULL CHECK (version >= 1),
    -- `ConfigDoc`: every field optional, absent means inherited.
    config     JSONB NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK ((scope = 'default') = (device_id IS NULL)),
    CHECK (device_id IS NULL OR scope = device_id::TEXT)
);

-- One row per change, never updated or deleted by the server.
CREATE TABLE remote_config_audit (
    id         BIGSERIAL PRIMARY KEY,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    scope      TEXT NOT NULL,
    device_id  UUID,
    -- The version this change produced.
    version    BIGINT NOT NULL,
    -- set, or clear (an empty document: everything inherited again).
    action     TEXT NOT NULL CHECK (action IN ('set', 'clear')),
    -- Who made the change, as declared by the caller, and why.
    actor      TEXT NOT NULL,
    reason     TEXT NOT NULL,
    -- The document before (NULL for the first one) and after.
    before     JSONB,
    after      JSONB NOT NULL
);

CREATE INDEX remote_config_audit_scope ON remote_config_audit (scope, id);

-- The trail is append-only for everyone, not only for the server.
CREATE FUNCTION remote_config_audit_append_only() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'remote_config_audit is append-only';
END
$$;

CREATE TRIGGER remote_config_audit_no_change
    BEFORE UPDATE OR DELETE ON remote_config_audit
    FOR EACH ROW EXECUTE FUNCTION remote_config_audit_append_only();

CREATE TRIGGER remote_config_audit_no_truncate
    BEFORE TRUNCATE ON remote_config_audit
    FOR EACH STATEMENT EXECUTE FUNCTION remote_config_audit_append_only();
