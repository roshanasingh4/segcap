-- Fill the per-session stored-byte counters for segments that were
-- verified before the accounting trigger existed (`0003_storage.sql`).
--
-- The counters are set to absolute values, so no segment may change
-- while they are computed: the lock below stops writes to `segments`
-- (upload starts, completes, verdicts, tombstones wait) until this
-- transaction commits. Reads are not blocked: playlists, the dashboard
-- and watermark polls keep working. The cost is one pass over the
-- verified segments and one update per session that has any; session
-- rows that are updated stay locked until the commit, so a heartbeat or
-- state change of such a session waits as well.
LOCK TABLE segments IN SHARE ROW EXCLUSIVE MODE;

UPDATE sessions s
   SET stored_video_bytes  = t.video,
       stored_events_bytes = t.events,
       stored_segments     = t.n
  FROM (SELECT session_id,
               COALESCE(sum(size_bytes), 0)::BIGINT  AS video,
               COALESCE(sum(events_size), 0)::BIGINT AS events,
               count(*)::INTEGER                     AS n
          FROM segments
         WHERE state = 'verified'
         GROUP BY session_id) t
 WHERE s.id = t.session_id;
