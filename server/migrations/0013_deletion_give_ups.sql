-- How often in a row the final assessment of the session a deletion is
-- at gave up waiting (a lock wait or statement timeout, a cancelled
-- statement, no connection free). Each time the step is tried again;
-- past a limit the session is deleted without it, and its deletion
-- entry says `failed` (see "Deletion" in docs/storage.md). Back to 0
-- once a session's rows are removed.
ALTER TABLE deletions
    ADD COLUMN assessment_give_ups INTEGER NOT NULL DEFAULT 0;
