-- A completed deletion stays as it was (migration 0010): its count of
-- final assessments that gave up (migration 0013) joins the columns
-- that cannot change once it is completed. The function is otherwise
-- the one of migration 0010.
CREATE OR REPLACE FUNCTION deletions_change_forwards_only() RETURNS trigger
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
        IF (NEW.state, NEW.removed, NEW.rows_deleted_at, NEW.completed_at, NEW.attempts,
            NEW.assessment_give_ups)
           IS DISTINCT FROM
           (OLD.state, OLD.removed, OLD.rows_deleted_at, OLD.completed_at, OLD.attempts,
            OLD.assessment_give_ups)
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
