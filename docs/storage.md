# Storage: what is kept, what is removed, what it costs

The server stores recordings in one S3-compatible bucket (Cloudflare R2 in
the reference deployment) and everything else in Postgres. This page says
what is in the bucket, when each object stops being needed, what the
storage job does about it, which settings control it, and how to estimate
the bill.

Source: `server/src/storage.rs` (keys), `server/src/lifecycle.rs` (the
job), `server/src/usage.rs` (accounting),
`server/migrations/0003_storage.sql` to `0006` (tables, the accounting
trigger, the retention indexes), `server/tests/storage.rs` (the tests
named below).

## What is stored

In the bucket, two key spaces and one marker object:

| Key | Written by | Holds |
|---|---|---|
| `uploads/{session}/seg_{index:06}.mp4` | the recorder, through presigned `UploadPart` URLs (multipart) | a segment file as uploaded. Never served. |
| `uploads/{session}/seg_{index:06}.events.jsonl` | the recorder, through a presigned `PutObject` URL | the segment's events file as uploaded. Never served. |
| `verified/{session}/{tag}/seg_{index:06}.mp4` | the verifier (`CopyObject`) | the copy that was checked and is served. |
| `verified/{session}/{tag}/seg_{index:06}.events.jsonl` | the verifier | the events copy that was checked and is served. |

`{session}` is the session id (lowercase UUID), `{index}` the segment
index, and `{tag}` the first 8 bytes of SHA-256 of the multipart upload
id, in hex: every upload attempt of a segment gets copies of its own.

`segcap-deployment.json`, at the root, is written by the storage job.
It names the database the bucket belongs to (see "One bucket, one
database"). It is about 80 bytes. Do not delete it.

Besides objects, the bucket can hold **multipart uploads in progress**:
parts of a segment file whose upload was started and neither completed
nor aborted. They are not objects, do not show in an object listing, and
are billed like stored bytes.

Nothing derived is stored. HLS playlists are rendered from segment rows
on every request, the fragment index of each segment is a column in
Postgres, and there are no thumbnails or transcodes. `derived_bytes` in
the accounting below is therefore always 0.

In Postgres: devices, sessions, segment rows (state, sizes, hashes,
fragment index), client events, the verification queue, and the storage
job's own tables (`storage_runs`, `storage_audit`,
`storage_deployment`).

## Lifecycle of a segment's objects

| Segment state | In `uploads/` | In `verified/` |
|---|---|---|
| `pending` (upload started) | the events file once the recorder has put it; a multipart upload in progress for the segment file | nothing |
| `uploaded` (awaiting verification) | both files | this upload's copies, once the verifier has made them |
| `verified` | nothing (the verifier deletes both originals after its verdict) | this upload's copies: the only copy of the data once the recorder prunes its local files |
| `failed` (rejected by verification) | both files, as rejected | nothing (the verifier deletes its copies) |
| `lost` (given up by the recorder) | whatever an earlier attempt left | nothing |

So, in the steady state, a verified segment is stored exactly once. It is
stored twice only between the verifier's copy and its verdict (seconds).

The deletes in that table that the verifier and the upload routes do
themselves are best effort: a storage error is logged and the request or
the job goes on. What they leave behind, and everything that has no row
at all, is what the storage job is for.

### Identical re-uploads

Keys are per session and index, not per content hash, and the server
still stores nothing twice (`an_identical_reupload_stores_nothing_twice`):

- Starting an upload for a segment that is `uploaded` or `verified` with
  the same SHA-256 and size (video and events) answers
  `already_uploaded: true`. No multipart upload is created and no URL is
  handed out.
- Starting again while `pending` with the same video resumes the one
  multipart upload.
- A different file for an index that is `uploaded` or `verified` is
  refused with `409`.
- A new upload after `failed` writes to the same `uploads/` keys, so it
  replaces the rejected bytes. The multipart upload it supersedes is
  aborted, and the copies of superseded uploads are deleted by the
  verifier's sweep and by the storage job.

Deduplicating across sessions would need content-addressed keys. It is
not done: two recordings do not produce the same bytes.

## The storage job

A periodic job in every server process. One run:

0. **The bucket's marker** is compared with the database. If they do
   not agree, the run deletes nothing (see "One bucket, one database").
1. **Objects under `verified/`**, and verified segments whose object is
   not there. This pass comes first because it also decides whether
   deleting objects without rows is plausible at all (see "Recordings
   whose rows are missing").
2. **Multipart uploads in progress** under `uploads/`.
3. **Objects under `uploads/`**.
4. **Retention**, only if a window is configured.

What a run removes, and when:

| Reason (audit and metric label) | What | Removed when |
|---|---|---|
| `unreferenced_multipart` | a multipart upload no segment row refers to (the upload start crashed between storage and the database, or the row moved on) | the upload is older than the orphan age |
| `stale_multipart` | the multipart upload a `pending` segment refers to | the upload **and** the segment's last upload start are both older than the multipart age. The recorder then gets `upload_expired` and starts over. |
| `orphan_upload` | an object under `uploads/` whose session or segment row does not exist | the object is older than the orphan age |
| `verified_original` | an uploaded file of a `verified` segment (the verifier's own delete failed) | the object and the verdict are older than the orphan age, **and** the verified copy is in the bucket with the registered size (or retention expired it) |
| `failed_original` | an uploaded file of a `failed` segment | the object and the verdict are older than the failed grace |
| `lost_original` | an uploaded file of a `lost` segment | the object and the tombstone are older than the orphan age |
| `orphan_copy` | an object under `verified/` whose session or segment row does not exist | the object is older than the **orphan copy age** (30 days by default), and the run did not refuse row-less deletes |
| `superseded_copy` | a verified copy of an upload the segment does not hold | the same |
| `failed_copy` | a verified copy of the upload a `failed` segment holds | the object and the verdict are older than the orphan age |
| `expired_video`, `expired_events` | a verified file past its retention window | see "Retention" |

What a run never removes:

- Anything of a `pending` or `uploaded` segment under `uploads/`, at any
  age. The recorder may still complete the upload, and the verifier has
  not read it yet.
- The verified copies of a segment's current upload while the segment is
  `verified`, `uploaded` or `pending`, at any age, unless retention is
  configured and the segment is past its window.
- Any key that is not exactly one of the four shapes above. A key must
  parse and format back to itself; `uploads/notes.txt`,
  `verified/{session}/seg_000000.mp4` and everything outside the two
  prefixes are never touched (the job does not even list other prefixes).
- Anything at all, from a bucket whose marker does not name this
  database.

It also reports, without changing anything, verified segments whose
object is **missing** from the bucket (`missing_video`,
`missing_events`): someone or something deleted a recording behind the
server's back. Such a segment keeps its row and its state; the media
route will redirect to an object that is not there. There is nothing the
server can do to bring the bytes back, so this is a metric to alert on
(`segcap_storage_missing_objects`).

### Modes

`SEGCAP_STORAGE_JOB`:

- `dry-run` (the default): the job lists and judges everything, deletes
  nothing, aborts nothing, expires nothing, and records what it would
  have done: counters in the run's row and one `storage_audit` row per
  finding with `dry_run = true` (one row per finding however many runs
  find it again).
- `enforce`: the job removes what the table above says, provided the
  bucket is bound to this database. If it is not, the run is a dry run
  and says why (`refusals` in the run's counters, a `refused` audit row,
  `segcap_storage_last_run_refused`).
- `off`: the job does not run. Nothing is listed, so the bucket figures
  in the accounting stay at their last value.

Start with `dry-run`, read `GET /v1/storage` or the
`segcap_storage_reclaimable_*` metrics after the first run, look at a
page of `GET /v1/storage/audit`, then switch to `enforce`. What `enforce`
removes in a run is exactly what a dry run with the same settings
announces (`a_dry_run_deletes_nothing_and_says_what_it_would_delete`).
If the bucket already held objects before the job first enforced, it
has to be bound to the database once; `binding` in the dry run's
counters says so (`marker_absent`). See "One bucket, one database".

### Why a run cannot delete something that is needed

Each property has a test in `server/tests/storage.rs`.

- **Uploads in flight.** Objects of `pending` and `uploaded` segments are
  kept whatever storage says about their age. A multipart upload of a
  `pending` segment is aborted only when the segment's row has not seen
  an upload start for the whole multipart age either, so a recorder that
  resumes (which touches the row) keeps its upload. Aborting never
  changes the row: if a `complete` wins the race in storage the abort
  fails and the upload stands, and if the abort wins, `complete` answers
  `upload_expired` and the recorder starts over, which it does anyway
  when an upload expires
  (`an_upload_in_flight_is_never_deleted_however_old_its_objects_are`,
  `a_failed_segment_being_uploaded_again_keeps_its_files`).
- **Decided twice.** The listing only nominates. Before each delete the
  job locks the session row and then the segment row, reads the
  object's current modification time, and decides again with the same
  rules. It holds both locks until storage has answered. Every
  statement that changes a segment row needs that row's lock: upload
  start and complete take the segment row alone; the verifier's verdict,
  a tombstone and retention take the session row first. So the row
  cannot change between that decision and the delete
  (`a_segment_that_changes_before_the_delete_keeps_its_files`,
  `uploads_verification_and_enforcing_runs_at_once_lose_nothing`).
- **Age thresholds.** Every kind of garbage must be old, by the object's
  modification time and by the row's. A request that has written to
  storage but not yet to the database, or a verifier between its copy
  and its verdict, is seconds old. When the thresholds are read from the
  environment they cannot be set below one hour or below the presigned
  URL lifetime, so no URL that could still write a key is alive when the
  key is judged. An object whose modification time storage does not
  report is never old enough.
- **The last copy.** An uploaded original of a verified segment is
  deleted only after a `HeadObject` shows the verified copy in place
  with the registered size
  (`an_original_is_kept_while_its_verified_copy_is_not_in_the_bucket`).
- **A cap per run.** `SEGCAP_STORAGE_MAX_DELETES_PER_RUN` (default
  10000) bounds deletes, aborts and expiries together. A wrong setting
  cannot empty a bucket in one pass; the run's row says
  `limit_reached` (`a_run_removes_at_most_its_cap`).
- **One run at a time.** A run holds a session-level Postgres advisory
  lock on a connection of its own for its whole duration; a second
  instance that tries gets `Busy` and does nothing. If the process dies,
  Postgres releases the lock with the connection. An instance first
  reads the newest `storage_runs` row through its pool (so an instance
  with nothing to do opens no extra connection), and reads it again
  under the lock, so of two instances that find the job due in the same
  second exactly one runs, and neither runs again within the interval
  (`two_instances_never_run_at_once_and_never_twice_per_interval`).
  Even without the lock two runs could only repeat each other's work:
  every delete is guarded as above and deleting twice changes nothing.
  The lock needs a **direct connection or a pooler in session mode**
  (see "Limitations").
- **Held locks are bounded.** A guarded delete holds its row locks for
  at most three storage calls: a `HeadObject` of the object, for an
  uploaded original a second `HeadObject` of its verified copy, and the
  `DeleteObject` (a guarded abort: one abort). At most 20 seconds; past that
  the run ends with an error, the locks are released, and a later run
  starts over. A `DeleteObject` that was already on its way when the
  time ran out can still take effect afterwards. It is the delete that
  the locked recheck confirmed, of garbage past its age threshold, so
  it removes nothing that a request could have made needed in the
  meantime; its audit row stays without `completed_at`.

  Holding the locks across storage calls is deliberate. The recheck
  and the delete are one decision only if nothing can change the rows
  or write the key in between; released before the storage call, a
  request could make the object needed again (an upload completing, a
  verifier copying) and the delete would remove it anyway. What waits
  is narrow: only requests that write this one session's row or this
  segment's row (an upload completing for that session, its heartbeat,
  a state change, its verification), for those few storage calls,
  typically milliseconds and never more than the 20 s above. Requests
  for every other session go on, and the
  objects concerned are past their age thresholds, so the sessions
  that own them are seldom still recording. A storage outage long
  enough to reach the bound stalls that session's uploads no more than
  it already does, since those uploads go to the same storage.
- **One connection while a row is locked.** While a guarded delete
  holds row locks it uses one connection of the pool (its transaction).
  Its audit rows go through the job's own lock connection, so a run
  never holds a session row while it waits for a second pool connection
  that requests blocked on that row may be holding
  (`a_guarded_delete_needs_one_pool_connection_not_two`).
- **Shutdown.** A run checks for a shutdown before every object and
  stops there, recording what it did
  (`a_shutdown_stops_the_run_before_the_next_object`). The server waits
  5 seconds for that and then cancels the run where it stands: the
  transaction rolls back, the job lock goes with its connection
  (`a_server_does_not_wait_long_for_a_run_that_is_stuck`).

### One bucket, one database

Everything above trusts the rows. If the rows are not the ones this
bucket's objects belong to, every recording looks like garbage: two
deployments pointed at one bucket, a `DATABASE_URL` that names the
wrong database, a database restored from a backup. So the job deletes
only from a bucket it knows to be its own.

The migration gives each database a random **deployment id**
(`storage_deployment.deployment_id`, shown as `deployment_id` in
`GET /v1/storage`) and a counter of the enforcing runs it has admitted
(`enforce_seq`). The bucket carries both in `segcap-deployment.json`.
Each run, in either mode, reads the marker and reports what it found as
`binding` in its counters:

| `binding` | Found | An `enforce` run then |
|---|---|---|
| `bound` | the marker names this database, and its count is not ahead of the database's | counts itself in the database, rewrites the marker with the new count, and enforces |
| `unmarked_empty` | no marker, and no object under `uploads/` or `verified/` | writes the marker and enforces: a new deployment binds itself on its first enforcing run |
| `marker_absent` | no marker, but objects | **refuses** |
| `marker_mismatch` | the marker names another database | **refuses** |
| `database_rewound` | the marker has counted more enforcing runs than this database: the database was restored from a backup older than the bucket's state | **refuses** |
| `marker_unreadable` | the marker could not be read, parsed or written | **refuses** |
| `adopt_mismatch` | `SEGCAP_STORAGE_ADOPT_BUCKET` names another database's id, or a marker state the bucket's marker is not in | **refuses** |

A run that refuses is a dry run in every respect: nothing is deleted,
aborted or expired, retention included. It writes one `storage_audit`
row with action `refused` and the cause as reason, logs an error, and
sets `segcap_storage_last_run_refused{cause="..."}` to 1. Alert on that
metric. (`a_bucket_with_objects_and_no_marker_is_never_deleted_from`,
`a_bucket_marked_by_another_database_is_never_deleted_from`,
`a_database_restored_from_an_older_backup_deletes_nothing`,
`an_empty_bucket_is_bound_by_the_first_enforcing_run`.)

**Binding a bucket that already holds objects** (an existing deployment
upgrading to this version, or a marker someone deleted): check that
`DATABASE_URL` is the database this bucket's recordings are registered
in, read `deployment_id` from `GET /v1/storage` and the marker state
from `last_run.stats.marker` (the refused run also writes it into its
`refused` audit row and its log line), set
`SEGCAP_STORAGE_ADOPT_BUCKET=<deployment id>/<marker state>` on one
instance, and let one enforcing run pass (`binding` becomes `bound`).
Then remove the setting.

The marker state is one of `none` (the bucket has no marker),
`unreadable` (it has one that does not parse) or
`<deployment id>:<enforce_seq>` (the marker of another database, or of
this one from before a restore). For a bucket never bound the value is
`<deployment id>/none`. A value without the second half is refused when
the server starts.

The adoption works once. The run binds the bucket only if the marker is
in the named state at that moment, and the marker it writes is never in
that state again: it names this database, with a count above both the
database's and the replaced marker's. A setting left in place therefore
adopts nothing later. While it is set and the bucket is bound, every
run (in either mode) logs a warning, sets `adopt_setting_stale` in its
counters and `segcap_storage_adopt_setting_stale` to 1; alert on that
metric and remove the setting. If the bucket stops being bound while
the old setting is still there (the database was restored again), the
run refuses with `adopt_mismatch`: the setting names a state that is
gone, and somebody has to look again. "No marker" is the one state a
bucket can be in twice (a marker that is deleted reads as `none`
again), so the database also remembers that it has adopted an unmarked
bucket (`storage_deployment.unmarked_adopted_at`) and a setting that
ends in `/none` adopts nothing after that: the run refuses with
`adopt_mismatch`. If a second unmarked bucket really has to be adopted
by the same database, an operator sets that column to `NULL` by hand
first
(`an_adoption_of_an_unmarked_bucket_is_not_repeated_when_the_marker_is_deleted`,
`an_adoption_setting_left_in_place_adopts_only_once`,
`an_unreadable_marker_is_replaced_only_when_the_setting_says_so`,
`a_dry_run_reports_a_leftover_adoption_setting_too`).

What the marker does not catch: a database restored from a backup taken
after the bucket's last enforcing run (the counts agree), and rows
deleted by hand. For those there are the two guards of the next
section.

### Recordings whose rows are missing

An object under `verified/` that no row explains (`orphan_copy`: no
session or segment row; `superseded_copy`: the row holds another
upload) is one of two things. Usually it is a leftover: a verifier died
between its copy and its verdict, or an upload failed verification and
was sent again. Or it is a recording whose row is gone, and then
deleting it deletes the only copy. The listing cannot tell them apart,
so both of these apply:

- **A long age.** Such objects are deleted only when older than
  `SEGCAP_STORAGE_ORPHAN_COPY_MIN_AGE_SECS`, 30 days by default, where
  other orphans wait one day. That is the time there is to notice
  (`row_less_verified_objects_wait_much_longer_than_other_orphans`).
- **A circuit breaker.** Leftovers are few. When a run has listed all
  of `verified/` and finds more unexplained objects than
  `SEGCAP_STORAGE_MAX_ORPHAN_COPIES` (default 100), or more than
  `SEGCAP_STORAGE_MAX_ORPHAN_COPY_PERCENT` of the objects under
  `verified/` (default 10; this rule ignores the first 10 objects, so
  that one stray in a bucket of five is not a share), it deletes **no**
  object without a row in that run, under `verified/` or `uploads/`,
  young or old. Objects whose removal a row vouches for (originals of
  verified segments, files of failed and lost segments, retention) are
  still removed. The run records `orphan_share` in `refusals`, the
  withheld objects in `refused`, a `refused` audit row with the counts,
  and the metrics `segcap_storage_last_run_refused{cause="orphan_share"}`,
  `segcap_storage_unexplained_copies` and
  `segcap_storage_refused_objects`
  (`too_many_row_less_verified_objects_and_none_of_them_is_deleted`,
  `a_few_row_less_verified_objects_are_ordinary_garbage`).

The breaker judges objects. It does not gate multipart uploads in
progress: an upload under `uploads/` that no row refers to
(`unreferenced_multipart`) is aborted once it is older than the orphan
age whether the breaker is open or not, and so is the stale upload of a
`pending` segment. An upload in progress is not a recording yet (its
parts are not an object, and nothing was ever served or verified from
it), so a missing row costs at most a re-upload from a recorder that
still has the file.

The breaker stays open, run after run, until the objects are explained
or an operator who has checked that they really are garbage raises the
two limits for a while. `GET /v1/storage/audit` shows the refusal;
`last_run.stats.young` and `refused` show how many objects and bytes
are concerned.

### After a database restore

Restoring the database to an earlier point makes every recording
verified since then an object without a row, and every re-upload since
then a "superseded" copy. Nothing in the bucket was lost by the restore,
but the job, left alone, would eventually treat those objects as
garbage. What happens, and what to do:

1. If an enforcing run happened between the backup and the restore, the
   job refuses to enforce (`database_rewound`). If none did, it keeps
   running; the 30 days and the breaker are what protect the objects.
   Either way, set `SEGCAP_STORAGE_JOB=dry-run` before starting the
   restored server, so that nothing depends on which case it is.
2. Look at a dry run: `last_run.stats.unexplained_copies` is the number
   of objects under `verified/` that the restored rows do not explain,
   and `GET /v1/storage/audit` lists those old enough to be deleted.
3. Decide what the unexplained objects are worth. Segments that
   recorders had already pruned exist only in the bucket. A recorder
   that still holds a segment may or may not send it again, depending
   on what its own upload state says; the server cannot ask for it. The
   server has no tool that rebuilds rows from objects. If those
   recordings matter, copy the unexplained objects somewhere else
   before the next step, or restore a newer backup.
4. When what is left unexplained is acceptable to lose, bind the bucket
   again with `SEGCAP_STORAGE_ADOPT_BUCKET` as above (the marker state
   to name is the one the refused run reports, for example
   `<deployment id>:<enforce_seq>` after `database_rewound`) and return
   to `enforce`. The unexplained objects are then deleted once they are 30
   days old, if they are few enough for the breaker, or stay until the
   limits are raised.

The same procedure applies after pointing a server at the wrong
database by mistake: the marker refuses (`marker_mismatch`, or
`marker_absent` for a bucket never bound), nothing is deleted, and the
fix is the right `DATABASE_URL`, not an adoption.

### Audit trail

`storage_audit` gets a row before each delete or abort: action
(`delete`, `abort`, `missing`, `refused`), reason, key, upload id,
bytes, session, index, device, run, and whether it was a dry run. `completed_at` is set
when storage confirmed the call. A row that is not a dry run and has no
`completed_at` is a removal that failed (its `detail` holds the error);
a later run tries again and writes a new row. For a retention expiry the
audit row is written in the same transaction that marks the segment.
Rows carry no foreign keys, so the trail outlives the sessions and
devices it is about. Read it with `GET /v1/storage/audit`.

`storage_runs` has one row per run with its mode, times, error and
counters (`RunStats`).

**Growth.** Neither table is pruned. `storage_runs` grows by one row
per run: 8,760 a year at the default hourly interval, a few hundred
bytes each. `storage_audit` grows by one row per object removed, per
upload aborted, per file expired, per missing object (once), per
dry-run finding (once per finding, not per run) and per refusing run.
With retention on, that is two rows per segment over its life (video
and events): the 4K60 device of the cost model below adds about 14,400
rows a day. A row is roughly 300 bytes with its two index entries (an
estimate from the column sizes, not a measurement), so about 4 MB per
device-day of 4K60 recording, 1.6 GB per device-year. Without retention
the table only records garbage and stays small. To prune it, delete
rows older than you need: `DELETE FROM storage_audit WHERE created_at <
now() - interval '1 year'` is safe at any time, the job never reads old
rows except to avoid repeating a dry-run finding or a `missing` report.

## Retention

By default there is none: verified data is kept forever, in every mode
(`without_a_retention_window_nothing_verified_is_ever_deleted`).

| Variable | Effect |
|---|---|
| `SEGCAP_RETENTION_VIDEO_DAYS` | verified segment files are deleted this many days after the segment was offered (see below) |
| `SEGCAP_RETENTION_EVENTS_DAYS` | the same for verified events files |

The two are independent: events files are small, and a common choice is
to keep them much longer than video, or forever. Both take effect only
with `SEGCAP_STORAGE_JOB=enforce`; in `dry-run` the job reports what the
windows would expire.

A file is expired when all of this holds, checked again on the locked
row at the moment of expiry:

- the segment is `verified` and the file is not expired yet;
- the segment is inside the session's processed watermark
  (`index < final_through`);
- the watermark passed the segment longer ago than the window.

**The window counts from the offer, not from the verdict.** The moment
the processed watermark passes a segment is the moment the watermark
feed first offers it to consumers, and the moment from which the
recorder may prune its local copy. The server records it per segment
(`segments.offered_at`, set in the transaction that moves the
watermark). A segment can be verified long before that: it waits behind
any earlier segment that is not final yet. Such a segment gets the
whole window from the day the hole closes, however old its verdict is
(`retention_expires_old_verified_segments_inside_the_watermark_only`).
Segments that were inside a watermark before the server recorded offer
times count from the moment the migration ran, and a segment a process
of the previous version offered later (no offer time on record either)
from the moment its session's watermark last moved: the later of the
two, in the scan and again on the locked row
(`a_segment_offered_before_the_offer_time_was_recorded_counts_from_the_migration`,
`a_segment_without_an_offer_time_never_counts_from_before_its_sessions_watermark`).

Expiry marks the row (`video_expired_at` or `events_expired_at`), writes
the audit row, commits, and then deletes the object. If that delete
fails, the object is garbage of an expired row and the next run's object
pass removes it
(`an_expired_object_whose_delete_failed_is_removed_by_a_later_run`).

What an expired segment looks like afterwards:

- Its row stays `verified` (final states never change), so the
  watermark is what it was. Segment rows report `video_expired_at` and
  `events_expired_at`.
- In the playlist, the file's fragments become `#EXT-X-GAP` entries
  with the durations they had, and its `#EXT-X-MAP` goes. The number of
  media segments, their durations and the number of discontinuities are
  unchanged, so every other segment keeps its sequence number and its
  place on the timeline; a player skips the gap instead of requesting a
  file that is gone. This is the one case in which lines of a playlist
  that were already published change (`server/src/playlist.rs`).
- `GET .../segments/{index}/media` answers `410 gone` once the video is
  expired; `GET .../segments/{index}/events` does once the events file
  is. The dashboard shows such a segment as expired and does not
  request it.
- The session's stored bytes go down by the file's size.

**Retention deletes the last copy, by design.** A recorder prunes its
local files of a segment once the processed watermark has passed it;
after that the bucket holds the only copy. When the window has passed
since that same moment, the server deletes that copy too, and the
recording no longer exists anywhere unless a consumer fetched it in
between. That is what a retention window means here; the window is the
time consumers have. Set it longer than the worst lag of the slowest
consumer of the watermark feed, with margin for that consumer being
down. The offer only guarantees the data could be taken, not that it
was. The server has no notion of a dataset export (`segcap-sim export`
works on a recorder's local data directory), so "N days after export"
cannot be enforced here.

Before enabling retention, run in `dry-run` with the windows set and
read what would go.

## Deletion

Retention removes files by age. Deletion removes a whole session, or
everything of a device, because someone asked for it: a person
withdrawing their recordings, a device that should never have been
enrolled. It is an administrator's action, it cannot be undone, and it
leaves a record that cannot be removed.

`POST /v1/admin/deletions` (admin token; shapes in `docs/api.md`) takes
a scope (`session` or `device`), the id, a name, a reason and
`dry_run`, which has no default: every request says whether it means
it.

- **Dry run.** Counts what the deletion would cover (sessions,
  segments, stored bytes by the rows, uploads in progress, what the
  ledger holds, and `not_final_seconds`: time uploaded that is not
  final and will therefore never be assessed) and records the request
  as a `preview`. Nothing else
  happens. The count is from the database; objects are not listed for
  it.
- **Deletion.** Recorded as `pending` and answered with `202`. A worker
  (in every instance unless `SEGCAP_DELETION_WORKER=off`) does the
  rest.

### What happens, in order

1. **Rows.** Per session, first a **final assessment**: whatever of
   the session is final is read and assessed now, so time that was
   verified but not yet on the ledger is not lost with the recording.
   Then, in one transaction under the session lock: a check that
   nothing more became final since (if it did, the assessment runs
   again, up to three times; after that, or if the assessment fails,
   the deletion goes ahead and the `deletion` entry says so in
   `detail.final_assessment`), a tombstone in `deleted_sessions`, a
   `deletion` entry in the ledger, then the session row and with it its
   segments, client events and ledger facts. From that commit on the
   session takes nothing. Time that was uploaded but not final (not
   verified yet, or behind a gap) is never assessed; the dry run and
   the entry both say how much that was (`not_final_seconds`).
2. **First sweep**, at once: every object under the session's two key
   prefixes (`uploads/<session>/`, `verified/<session>/`) is deleted and
   its multipart uploads are aborted.
3. **Last sweep**, after the request timeout
   (`SEGCAP_REQUEST_TIMEOUT_SECS`) plus the presigned URL lifetime
   (`SEGCAP_PRESIGN_SECS`) plus one minute: the same again. A request
   that was let in just before step 1 can still hand out a URL until
   its own deadline, that URL can write to the bucket until it expires,
   and a verifier that was copying at that moment can leave a copy. The
   last sweep takes both. Then the tombstones are marked swept and the
   deletion is `completed`, with what was removed (`removed`).

For a device, first the device's token is made unusable (its requests
get `401` from then on), then its sessions go one by one as above, then
the device row. Its remote configuration document is cleared the way
an administrator would clear it: the row stays, empty and one version
on, and the audit trail gains a row with the deletion's actor and
number. Other devices are not touched.

### What stays

- The row in `deletions`: who asked, when, why, what was found and what
  was removed. Dry runs too.
- The tombstones (`deleted_sessions`, `deleted_devices`): ids and
  times, nothing of the recording.
- The session's ledger numbers and entries, marked deleted (see
  `docs/ledger.md`, "Deleted sessions"). Signals, with their spans and
  application names, go.
- `storage_audit` rows about the session's objects from earlier runs of
  the storage job, and the audit trail of the device's remote
  configuration.

The database refuses to delete or truncate `deletions` and the two
tombstone tables, and it refuses to rewrite them. Of a deletion, the
request (who, what, why, when, what was found, dry run or not) cannot
be changed at all; its state only moves forwards (`pending`,
`sweeping`, `completed`); a dry run and a completed deletion take no
change to what they record. A session's tombstone can be marked swept
once and is otherwise fixed; a device's tombstone takes no change. The
audit trail of remote configuration changes is append-only in the same
way. A superuser can drop the triggers; nothing short of that removes
or alters the record
(`the_record_of_a_deletion_and_its_tombstones_cannot_be_rewritten`).

### Why a deleted session cannot come back

- **Registering the id again is refused in the database.** A trigger on
  `sessions` refuses a row whose id has a tombstone, whatever inserts
  it. The trigger and the deletion take the same advisory lock per
  session id, so a registration racing the deletion either commits
  first (and is deleted with the rest) or sees the tombstone. The
  recorder gets `403 session_deleted` and stops for that session.
- **Uploads, completions, events and state changes** for the session
  get `403 session_deleted` when the caller is the device that owned
  it, and the same `404` as for any unknown session otherwise, so no
  other device learns that the id existed.
- **A verification in flight** drops its verdict when the session is
  gone. A copy it made a moment before is removed by the last sweep.
- **A presigned URL issued earlier** works at the store until it
  expires. What it writes is removed by the last sweep.

### If a worker dies

Every step can be repeated. A deletion is held under a lease (ten
minutes) that the worker renews on a timer, every third of the lease,
for as long as a step runs, and once more before each session and
before each batch of objects. A step that takes longer than the lease
(the final assessment of a long recording, a slow listing) and a
deletion of any size therefore stay with the worker that is doing them
(`a_step_that_takes_longer_than_the_lease_keeps_its_deletion`). The
renewals run beside the step, not in its place: a renewal that waits
for the deletion's row while the step's own transaction holds it does
not keep the step from finishing that transaction
(`a_renewal_waiting_for_the_step_does_not_hold_the_step_up`). They end
with the step however it ends, also when it panics or the worker
running it is dropped: the lease then runs out and another worker takes
the deletion (`a_step_dropped_midway_stops_renewing_its_lease`).

A step runs on connections of its own (at most four), on which Postgres
ends a statement that waits longer than a minute for a lock or runs
longer than ten minutes, lock waits included. A lock that is never let
go (a forgotten session idle in a transaction that holds the session's
row) therefore fails the step: the deletion is let go with the reason
in `last_error`, the connection is free again, and the step is tried
again after 30 seconds, from where it got to. However often that
repeats, at most one connection waits for the lock at a time
(`a_step_held_up_by_a_lock_gives_up_and_leaves_nothing_waiting`). The
ten minutes also cap a single legitimate statement: a step whose
statement needs longer fails and is tried again in the same way. When
the final assessment before a deletion gives up waiting, runs out of
time, is cancelled (an operator's `pg_cancel_backend` looks the same)
or finds no connection free, that is not recorded as a `failed`
assessment: the step fails, and the assessment runs again with it
(`a_final_assessment_that_gives_up_waiting_is_tried_again_not_recorded_as_failed`).
A step stopped at its one-hour limit while it was in the final
assessment counts the same way. A requested deletion still completes:
after 120 such tries in a row (one to three hours while a lock is held;
up to five days if every try runs into the step limit), the session is
deleted without the assessment and its deletion entry records
`failed`, because no assessment before the deletion finished
(`incomplete` is for one that finished but could not catch up). The
count is kept in `deletions.assessment_give_ups`. "In a row" means
with no final assessment finishing in between: the count starts again
at 0 when one finishes, even if the step then fails for another reason
(`an_assessment_that_finishes_starts_the_give_ups_again`), and when a
session is removed
(`a_final_assessment_that_keeps_giving_up_lets_the_deletion_go_ahead`).
Once the deletion is completed the count no longer changes, like the
rest of its record (migration 0014). A lock that the row deletion
itself needs still holds the deletion up until it is let go. When the
120 are all steps stopped at the limit, the step after them does not
start the assessment again
(`assessments_stopped_at_the_step_limit_as_often_as_allowed_let_the_deletion_go_ahead`).
A step's connections show in `pg_stat_activity` as `segcap deletion
step <token>`, or as the `application_name` of `DATABASE_URL` followed
by `deletion step <token>` when it sets one; the token is new for each
step.
One
step runs for at most an hour: a step that does not end for any other
reason (a storage call that never answers) is stopped there and tried
again in the same way
(`a_step_that_hangs_is_stopped_at_the_step_limit_and_tried_again`).
A step that is stopped (at its limit, because its lease was lost, or
dropped) has its connections ended (`pg_terminate_backend`): a
statement it was waiting on and a transaction it had open end with it
and let go of their locks, so stopped steps do not pile up connections
(`steps_stopped_at_their_limit_do_not_pile_up_connections`). They are
found by the step's own `application_name`, never by process id: a
backend that once served the step may by then serve someone else (a
pooler in session mode hands server connections on), and no backend
with another name is ended
(`ending_a_steps_connections_ends_no_other_backend`). The step's pool
keeps its connections for as long as the step runs. Should
that fail, the step's own timeouts end them: a waiting statement at
the statement timeout, a transaction left idle at the same ten minutes
(`idle_in_transaction_session_timeout`). When a
worker dies, its lease runs
out and another worker starts where the row says the first one was:
sessions whose rows are gone are skipped, sweeps list and delete what
is there. A worker that comes back after its lease was taken over
finds out at its next renewal and stops before it deletes anything
more.

`removed` is exact whoever did the work. Before an object is deleted
it is written down for the deletion (key and last-modified time, or
upload id) in the same transaction that adds it to the counts, and an
object already written down is not counted again. Two workers at the
same objects, or a step that is repeated, count each object and each
byte once. The list is a work table, emptied when the deletion
completes
(`a_lease_is_renewed_a_lost_one_stops_the_worker_and_counts_stay_exact`).
A failed step is tried again after 30
seconds and its error is kept in `last_error`. A completed deletion is
never taken up again.

### The storage job and deletion

Between step 1 and the last sweep the session's objects have no rows.
The storage job would see them as unexplained copies, and enough of
them trip its circuit breaker. It therefore leaves the keys of a
session whose tombstone is not swept to the deletion: not judged, not
counted as unexplained, reported as `being_deleted` in the run's
stats. After the last sweep anything that still turns up under those
prefixes is ordinary garbage and the job's age rules apply.

### Limits

- **Backups are not reached.** A database backup taken before the
  deletion still has the rows, and bucket versioning or a provider's
  own soft delete still has the objects until they expire there. After
  restoring an old backup, the tombstones made since are missing too:
  repeat the deletions from your own records, since the storage job
  will treat the rows as live.
- **Recorders keep their own files.** Deletion removes what the server
  holds. A recorder whose session was deleted stops sending for it and
  keeps the local files until its user removes them.
- **Consumers that already fetched a segment** have their copy.
- **Bytes in `found` are what the rows say is stored**; `removed` counts
  what the sweeps actually deleted, including uploads that were never
  verified, so the two differ.
- **One open deletion per target.** A second request for a session or
  device that a deletion is still working on is `409`. Requests for
  the same target are taken one at a time, and the table has a unique
  index over open deletions per session and per device, so two
  requests at the same moment make one deletion
  (`concurrent_requests_for_the_same_deletion_make_one`).
- **Tested against a local S3-compatible store**, like the storage job
  (see "Limitations").

Metrics: `segcap_deletions_open` (asked for and not completed) and
`segcap_deletions_oldest_open_seconds`. A deletion normally completes a
little after the request timeout plus the presigned URL lifetime (about
16 and a half minutes by default). Alert
when the oldest is much older than that.

## Settings

| Variable | Default | |
|---|---|---|
| `SEGCAP_STORAGE_JOB` | `dry-run` | `off`, `dry-run` or `enforce` |
| `SEGCAP_STORAGE_JOB_INTERVAL_SECS` | 3600 | a run starts at most this often, across all instances (60 or more) |
| `SEGCAP_STORAGE_ORPHAN_MIN_AGE_SECS` | 86400 | the orphan age: garbage younger than this is left alone. At least 3600 and at least `SEGCAP_PRESIGN_SECS` |
| `SEGCAP_STORAGE_ORPHAN_COPY_MIN_AGE_SECS` | 2592000 | the orphan copy age: an object under `verified/` that no row explains is left alone until it is this old. At least the orphan age |
| `SEGCAP_STORAGE_MAX_ORPHAN_COPIES` | 100 | circuit breaker: more unexplained objects under `verified/` than this, and the run deletes no object without a row (0 to 100000000) |
| `SEGCAP_STORAGE_MAX_ORPHAN_COPY_PERCENT` | 10 | the same limit as a share of the objects under `verified/` (0 to 100; applies above 10 objects) |
| `SEGCAP_STORAGE_ADOPT_BUCKET` | unset | `<this database's deployment id>/<marker state to replace>`: bind the bucket to this database if its marker is in that state. Works once; remove it afterwards. See "One bucket, one database" |
| `SEGCAP_STORAGE_MULTIPART_MAX_AGE_SECS` | 604800 | the multipart age: an upload of a `pending` segment that nobody continued for this long is aborted. At least the orphan age |
| `SEGCAP_STORAGE_FAILED_GRACE_SECS` | 604800 | how long the uploaded files of a `failed` segment are kept for inspection. At least 3600 and at least `SEGCAP_PRESIGN_SECS` |
| `SEGCAP_STORAGE_MAX_DELETES_PER_RUN` | 10000 | deletes, aborts and expiries per run |
| `SEGCAP_RETENTION_VIDEO_DAYS` | unset | see "Retention" (1 to 36500) |
| `SEGCAP_RETENTION_EVENTS_DAYS` | unset | see "Retention" (1 to 36500) |
| `SEGCAP_STORAGE_PRICE_PER_GB_MONTH` | unset | see "Cost model". Without it no cost is reported |

The multipart age should be longer than the longest time a recorder is
realistically offline in the middle of an upload: an aborted upload costs
that recorder a re-upload of one segment, nothing else.

If `SEGCAP_PRESIGN_SECS` is raised above a default age, that age follows
it; an explicit age below it is refused at startup.

## Accounting

Two sources, kept apart on purpose:

- **From rows** (exact, always current): every session row carries
  `stored_video_bytes`, `stored_events_bytes` and `stored_segments`, the
  registered and verified sizes of its `verified`, unexpired files. A
  trigger on `segments` maintains them in the transaction that changes a
  segment, so they move with the verdict, with a retention expiry and
  with a deleted session. This is what the bucket holds for good.
- **From the listing** (as of the last run of the storage job): bytes
  and objects under `uploads/` and `verified/`, multipart uploads in
  progress, and what is reclaimable by reason. This is where bytes that
  no row accounts for become visible.

The size of the parts of a multipart upload in progress is only read
when the upload is about to be aborted (one `ListParts` call), so
in-progress parts are counted as uploads, not as bytes, until then.

### Routes (viewer token)

- `GET /v1/storage`: totals (`stored`), the cost estimate (`cost`), the
  job's settings (`job`), the database's `deployment_id`, and the last
  finished run with its counters (`last_run`).
- `GET /v1/storage/devices?limit=&after=`: per device, by id: sessions,
  stored segments, video, events and derived bytes, total, estimated
  monthly cost.
- `GET /v1/storage/sessions?device_id=&limit=&after=`: the same per
  session.
- `GET /v1/storage/audit?session_id=&limit=&before=`: the audit trail,
  newest first.

Shapes are in `docs/api.md`.

### Metrics

| Metric | Meaning |
|---|---|
| `segcap_storage_stored_bytes{kind}` | bytes of verified objects from rows; `kind` is `video`, `events` or `derived` |
| `segcap_storage_stored_segments` | verified segments whose segment file is stored |
| `segcap_storage_device_stored_bytes{device_id}` | the same per device, for the 10 devices that store most, and `device_id="other"` for the sum of the rest |
| `segcap_storage_price_per_gb_month`, `segcap_storage_estimated_monthly_cost` | only when a price is configured |
| `segcap_storage_job_mode{mode}` | 1 for the mode this process runs in |
| `segcap_storage_last_run_timestamp_seconds` | when the last run finished (0: never). Alert when it stops moving |
| `segcap_storage_bucket_bytes{class}`, `segcap_storage_bucket_objects{class}` | what the last run listed; `class` is `uploads`, `verified_video`, `verified_events` or `unknown` (keys under the two prefixes that are not the server's) |
| `segcap_storage_multipart_uploads_in_progress` | at the last run |
| `segcap_storage_reclaimable_bytes{reason}`, `segcap_storage_reclaimable_objects{reason}` | what the last run found removable; in `dry-run`, what `enforce` would free |
| `segcap_storage_missing_objects` | objects of verified segments the last run did not find. Should be 0 |
| `segcap_storage_last_run_errors` | deletes and aborts storage refused in the last run |
| `segcap_storage_last_run_refused{cause}` | 1 if the last run declined to delete for this cause: `marker_absent`, `marker_unreadable`, `marker_mismatch`, `database_rewound`, `adopt_mismatch`, `orphan_share`. Alert on any 1 |
| `segcap_storage_adopt_setting_stale` | 1 if the last run found `SEGCAP_STORAGE_ADOPT_BUCKET` set although the bucket is already bound. Alert on 1 and remove the setting |
| `segcap_storage_unexplained_copies` | objects under `verified/` that no row explains, at the last run |
| `segcap_storage_refused_objects` | removable objects the last run withheld because the circuit breaker was open |
| `segcap_storage_removed_objects_total{reason}`, `segcap_storage_removed_bytes_total{reason}` | removed by this process since it started |
| `segcap_storage_job_runs_total{result}` | runs in this process, `ok` or `error` |

Cardinality is fixed: `kind`, `class`, `mode`, `result`, `cause` and
`reason` are closed sets, and `device_id` takes at most 11 values at a time however
many devices there are
(`device_series_in_metrics_are_bounded`). Which ten devices have a
series of their own can change over time; per-device and per-session
figures for everything else are in the routes above, not in metrics.
The row totals in `/metrics` are read at most every 15 seconds.

A useful check: `segcap_storage_bucket_bytes{class="verified_video"}`
should equal `segcap_storage_stored_bytes{kind="video"}` plus
`segcap_storage_reclaimable_bytes` for the copy reasons. A lasting
difference means objects exist that no rule explains (look at
`unknown`) or rows whose objects are gone (look at `missing`).

## Cost model

`monthly_cost(bytes, price) = bytes / 10^9 * price`
(`usage::monthly_cost`). The server reports it as
`cost.estimated_monthly` and `segcap_storage_estimated_monthly_cost`
once `SEGCAP_STORAGE_PRICE_PER_GB_MONTH` is set. There is no built-in
price: prices change and differ by provider, storage class and
contract, so the number is the operator's to enter.

Assumptions, all to be checked against the provider's price list:

- Storage is billed per GB-month in proportion to bytes stored, with
  GB = 10^9 bytes. If the provider bills per GiB (2^30 bytes), enter the
  GiB price divided by 1.0737.
- The estimate is a rate: what a month costs if the stored bytes stay
  what they are now. It is not a forecast of growth.
- Only the row-accounted bytes are priced (verified, unexpired). Uploads
  in flight and garbage awaiting the job are not; see
  `segcap_storage_bucket_bytes{class="uploads"}` and the reclaimable
  metrics for their size.
- Only storage is priced. Request charges, free allowances and minimum
  storage durations of colder storage classes are not.
- No egress. Cloudflare R2 does not charge for egress, so playback and
  consumers reading the bucket add request charges only. On a provider
  that charges egress (AWS S3 does), playback and export traffic is a
  separate and possibly larger line.

### Worked example: 4K60

Stated inputs:

- 3840 x 2160 at 60 fps, H.264, at the recorder's default bitrate for
  that format: 0.07 bits per pixel per frame, 34,836,480 bit/s
  (`default_bitrate` in `crates/segcap-capture/src/geometry.rs`). The
  actual bitrate is a recorder setting; scale everything below with it.
- 4 s segments, 8 hours of recording per device per day, every day.
- Example prices, not quotes: 0.015 per GB-month of storage, 4.50 per
  million write-class requests, 0.36 per million read-class requests.
  Replace them with the provider's current ones.

Bytes:

| | |
|---|---|
| per second | 34,836,480 / 8 = 4,354,560 bytes |
| per 4 s segment | 17,418,240 bytes (17.4 MB) |
| per recorded hour | 15,676,416,000 bytes (15.68 GB) |
| per device per day (8 h) | 125.41 GB, in 7,200 segments |
| per device per 30 days | 3,762 GB, in 216,000 segments |

Events files are not in these figures. They depend on how much input
there is, and are normally a small fraction of a percent of the video.

Storage cost per device:

- **With `SEGCAP_RETENTION_VIDEO_DAYS=30`**: the bucket levels off at
  about 3,762 GB per device. 3,762.34 x 0.015 = **56.44 per month**,
  constant.
- **Without retention**: the bucket grows by 3,762 GB per device every
  30 days, so month n costs about n x 56.44, and a year ends at about
  677 per month per device, still rising.
- **With 7 days**: 877.9 GB, 13.17 per month.

Request cost per device, from what the server and recorder do per
verified segment (at the uploader's default 8 MiB part size a 17.4 MB
segment is 3 parts):

- write class: `CreateMultipartUpload` 1, `UploadPart` 3,
  `CompleteMultipartUpload` 1, `PutObject` (events) 1, `CopyObject` 2:
  8 per segment.
- read class: `HeadObject` 3 and `GetObject` 2 for verification: 5 per
  segment, plus playback.
- deletes are free on R2 and S3.

216,000 segments a month are 1.73 million write-class and 1.08 million
read-class requests: 7.78 + 0.39 = **about 8.2 per month** at the
example prices. At this segment size requests are a noticeable share
next to 56.44 of storage, and they do not shrink with retention. A
part size of 32 MiB makes each segment one part (6 write-class requests
instead of 8); longer segments cut every line of this, at the cost of
latency.

The storage job itself lists the bucket once per run, 1,000 keys per
request. One device with 30 days of 4K60 is 432,000 objects, 432
requests per run; hourly runs are about 311,000 list requests a month
(1.40 at the example price). For large buckets raise
`SEGCAP_STORAGE_JOB_INTERVAL_SECS` to several hours or a day: nothing
the job removes is urgent.

What the job saves is the part of the bill no row explains. One 4K60
recorder that dies in the middle of uploads leaves parts of up to 17.4
MB per segment in progress, and each rejected upload leaves 17.4 MB in
`uploads/`. None of it is visible in an object listing of `verified/`,
and without the job or a bucket rule it is billed forever.

## Bucket lifecycle rules: defence in depth

The job needs a running server and a working database. A bucket rule
needs neither, so configure both. For R2 (dashboard: the bucket,
Settings, Object lifecycle rules), and the same on AWS S3:

1. **Abort incomplete multipart uploads after 7 days**, for the whole
   bucket. This is the rule that matters most: incomplete uploads are
   invisible in listings. R2 has had such a rule on new buckets by
   default; check that yours has it. Keep it at or above
   `SEGCAP_STORAGE_MULTIPART_MAX_AGE_SECS`, so the job, which knows
   which uploads are still wanted, acts first.
2. **Delete objects under the prefix `uploads/` after 30 days**
   (optional). Everything there is either in flight or garbage. Keep the
   age far above the longest time a segment can wait for verification
   during an outage and above the failed grace: the rule knows nothing
   about rows, and an object it expires before verification costs the
   recorder a re-upload. Scope it to `uploads/` exactly.
3. **No expiration rule on `verified/`**, and no bucket-wide one.
   Retention of verified data belongs to the job, which marks rows,
   keeps the audit trail and respects the watermark. A bucket rule there
   deletes recordings behind the server's back; the job would then
   report them as `missing`. A bucket-wide rule would also delete
   `segcap-deployment.json`, after which the job refuses to enforce
   (`marker_absent`) until the bucket is adopted again.

As JSON for `PutBucketLifecycleConfiguration`:

```json
{"Rules": [
  {"ID": "abort-stale-multipart", "Status": "Enabled",
   "Filter": {"Prefix": ""},
   "AbortIncompleteMultipartUpload": {"DaysAfterInitiation": 7}},
  {"ID": "expire-uploads", "Status": "Enabled",
   "Filter": {"Prefix": "uploads/"},
   "Expiration": {"Days": 30}}
]}
```

## Limitations

- **Not tested against R2 itself.** The tests run against Postgres and a
  local S3-compatible store (`s3s-fs`). That store has no
  `ListMultipartUploads`; the test harness adds it by reading the
  store's own files. The calls the job makes (`ListObjectsV2`,
  `ListMultipartUploads`, `ListParts`, `HeadObject`, `DeleteObject`,
  `AbortMultipartUpload`) are standard S3 and documented as supported by
  R2, but pagination of those listings against a real service, and how
  R2 reports `Initiated` and `LastModified`, have not been exercised
  here. Run `dry-run` first. A listing page that says it is truncated
  but carries no continuation token ends the run with an error instead
  of being taken for the end of the listing.
- **`LastModified` of a multipart object.** S3 documents the
  `LastModified` of an object completed from a multipart upload as the
  time the upload was **initiated**, not completed; R2's behaviour has
  not been checked here. A segment file can therefore look older than
  it is, by as long as its upload took (bounded by the multipart age,
  7 days by default). This cannot cause a wrong delete of an upload in
  flight, of a file awaiting verification or of a served copy: those
  are kept on the word of their row, whatever their age, and every age
  rule for a file with a row also requires the row's own time (verdict,
  tombstone) to be old. It does shorten the effective age of an
  `orphan_upload` segment file, whose only clock is the object's.
  Verified copies are written with `CopyObject` and carry the time of
  the copy.
- **The job lock needs a session.** The run lock is a session-level
  advisory lock on one connection. `DATABASE_URL` must be a direct
  connection or a pooler in session mode. Behind a transaction-mode
  pooler (PgBouncer in transaction mode, the pooled endpoint of Neon)
  the lock is taken on whichever server connection ran that statement
  and the unlock may go to another: the lock can stay held and every
  later run then finds the job `Busy`
  (`segcap_storage_last_run_timestamp_seconds` stops moving). The
  opposite can happen as well: two instances whose lock statements land
  on the same server connection both get the lock (a session-level
  advisory lock can be taken again by the session that holds it), and
  two runs go on at once. The per-object guards still hold then (every
  delete is decided again under the row locks), but the "one run at a
  time" rule, the interval and the per-run delete limit do not. If the
  instances serving requests must use a
  transaction-mode pooler, set `SEGCAP_STORAGE_JOB=off` on them and run
  one instance with a direct connection and the job on.
- **After an abort, the local store cannot show the recorder's
  recovery.** On S3 and R2 a `complete` or a resumed start for an
  aborted upload gets `NoSuchUpload`, which the server turns into
  `upload_expired` and a fresh upload. The local store answers
  differently for an aborted upload, so that path is covered by the
  existing upload-expiry handling, not by a test that aborts through
  the job.
- **Clocks.** Ages compare the storage service's timestamps with the
  database's clock. The thresholds are hours and days; a skew of minutes
  does not matter, a skew of hours would.
- **The listing is not a snapshot.** That is why nothing is deleted on
  the listing alone, and why a missing object is confirmed with a
  `HeadObject` and only reported for verdicts older than the orphan age.
- **Retention counts from the offer, not from export**, and does not
  know whether a consumer has copied the data. After the window the
  last copy is gone (see "Retention").
- **A playlist changes when a file expires.** The expired file's
  entries turn into gaps in place. A player that holds an older copy of
  the playlist and requests the file gets `410`.
- **A restore taken after the last enforcing run is not detected** by
  the marker; the orphan copy age and the circuit breaker are the
  protection then (see "After a database restore"). Rows cannot be
  rebuilt from objects.
- **The circuit breaker can hold back real garbage.** A deployment
  that legitimately accumulates more than the limits of unexplained
  copies (many failed uploads that were sent again, within 30 days)
  trips it and has to raise the limits.
- **Rolling upgrade to this version, and rolling back.** A process of
  the previous version that moves a watermark does not record the offer
  time. Such a segment counts as offered at the later of two moments:
  when the storage migration ran, and when its session's watermark last
  moved (`sessions.watermark_at`). The second is never earlier than the
  real offer, because the watermark passed the segment then or before
  and has not moved since; it can be later, when the watermark moved on
  afterwards, which only keeps the data longer
  (`a_segment_without_an_offer_time_never_counts_from_before_its_sessions_watermark`).
  It is still better not to turn on `enforce` with a retention window
  until every instance runs this version.
- **Stale `recording` sessions are not closed**, and nothing here
  deletes a session, a device or their rows. Retention removes objects,
  not rows: segment rows, client events, `storage_runs` and
  `storage_audit` grow without bound. Deleting a session row by hand
  (rows cascade) turns its objects into orphans, which the job removes
  after the orphan copy age if the circuit breaker allows.
- **A missing object is reported, not repaired.**
- **`pending` segments whose recorder never comes back** keep their
  events file under `uploads/` forever as far as the job is concerned
  (their multipart upload is aborted). The optional bucket rule on
  `uploads/` removes it.
- **Parts of uploads in progress are not sized** until they are about to
  be aborted.
- **Cost is storage only**, at a price the operator enters.
- **One listing per run, single threaded.** A very large bucket takes a
  while to walk (1,000 keys per request, one database query per session
  with objects). Runs do not overlap, and a run that is interrupted by a
  shutdown stops at the next page; what it did is in its row.
