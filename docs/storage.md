# Storage: what is kept, what is removed, what it costs

The server stores recordings in one S3-compatible bucket (Cloudflare R2 in
the reference deployment) and everything else in Postgres. This page says
what is in the bucket, when each object stops being needed, what the
storage job does about it, which settings control it, and how to estimate
the bill.

Source: `server/src/storage.rs` (keys), `server/src/lifecycle.rs` (the
job), `server/src/usage.rs` (accounting),
`server/migrations/0003_storage.sql` (tables and the accounting trigger),
`server/tests/storage.rs` (the tests named below).

## What is stored

In the bucket, two key spaces and nothing else:

| Key | Written by | Holds |
|---|---|---|
| `uploads/{session}/seg_{index:06}.mp4` | the recorder, through presigned `UploadPart` URLs (multipart) | a segment file as uploaded. Never served. |
| `uploads/{session}/seg_{index:06}.events.jsonl` | the recorder, through a presigned `PutObject` URL | the segment's events file as uploaded. Never served. |
| `verified/{session}/{tag}/seg_{index:06}.mp4` | the verifier (`CopyObject`) | the copy that was checked and is served. |
| `verified/{session}/{tag}/seg_{index:06}.events.jsonl` | the verifier | the events copy that was checked and is served. |

`{session}` is the session id (lowercase UUID), `{index}` the segment
index, and `{tag}` the first 8 bytes of SHA-256 of the multipart upload
id, in hex: every upload attempt of a segment gets copies of its own.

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
job's own tables (`storage_runs`, `storage_audit`).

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

1. **Multipart uploads in progress** under `uploads/`.
2. **Objects under `uploads/`**.
3. **Objects under `verified/`**, and verified segments whose object is
   not there.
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
| `orphan_copy` | an object under `verified/` whose session or segment row does not exist | the object is older than the orphan age |
| `superseded_copy` | a verified copy of an upload the segment no longer holds | the object is older than the orphan age |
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
- `enforce`: the job removes what the table above says.
- `off`: the job does not run. Nothing is listed, so the bucket figures
  in the accounting stay at their last value.

Start with `dry-run`, read `GET /v1/storage` or the
`segcap_storage_reclaimable_*` metrics after the first run, look at a
page of `GET /v1/storage/audit`, then switch to `enforce`. What `enforce`
removes in a run is exactly what a dry run with the same settings
announces (`a_dry_run_deletes_nothing_and_says_what_it_would_delete`).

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
  job locks the session row and the segment row (the lock order of every
  other writer), reads the object's current modification time, and
  decides again with the same rules. Upload start, the verifier's
  verdict and retention take the same locks, so the row cannot change
  between that decision and the delete
  (`a_segment_that_changes_before_the_delete_keeps_its_files`).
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
- **One run at a time.** A run holds a Postgres advisory lock on a
  connection of its own for its whole duration; a second instance that
  tries gets `Busy` and does nothing. If the process dies, Postgres
  releases the lock with the connection. The newest `storage_runs` row
  is read under that lock, so of two instances that find the job due in
  the same second exactly one runs, and neither runs again within the
  interval
  (`two_instances_never_run_at_once_and_never_twice_per_interval`).
  Even without the lock two runs could only repeat each other's work:
  every delete is guarded as above and deleting twice changes nothing.
- **Held locks are bounded.** A guarded delete holds its row locks for
  one `HeadObject` and one `DeleteObject`, at most 20 seconds; past that
  the run ends with an error and a later run starts over.

### Audit trail

`storage_audit` gets a row before each delete or abort: action
(`delete`, `abort`, `missing`), reason, key, upload id, bytes, session,
index, device, run, and whether it was a dry run. `completed_at` is set
when storage confirmed the call. A row that is not a dry run and has no
`completed_at` is a removal that failed (its `detail` holds the error);
a later run tries again and writes a new row. For a retention expiry the
audit row is written in the same transaction that marks the segment.
Rows carry no foreign keys, so the trail outlives the sessions and
devices it is about. Read it with `GET /v1/storage/audit`.

`storage_runs` has one row per run with its mode, times, error and
counters (`RunStats`).

## Retention

By default there is none: verified data is kept forever, in every mode
(`without_a_retention_window_nothing_verified_is_ever_deleted`).

| Variable | Effect |
|---|---|
| `SEGCAP_RETENTION_VIDEO_DAYS` | verified segment files are deleted this many days after verification |
| `SEGCAP_RETENTION_EVENTS_DAYS` | verified events files are deleted this many days after verification |

The two are independent: events files are small, and a common choice is
to keep them much longer than video, or forever. Both take effect only
with `SEGCAP_STORAGE_JOB=enforce`; in `dry-run` the job reports what the
windows would expire.

A file is expired when all of this holds, checked again on the locked
row at the moment of expiry:

- the segment is `verified` and the file is not expired yet;
- the verdict is older than the window;
- the segment is inside the session's processed watermark
  (`index < final_through`). A verified segment behind a hole has not
  been offered to a consumer of the watermark feed yet, and is kept
  until the hole closes
  (`retention_expires_old_verified_segments_inside_the_watermark_only`).

Expiry marks the row (`video_expired_at` or `events_expired_at`), writes
the audit row, commits, and then deletes the object. If that delete
fails, the object is garbage of an expired row and the next run's object
pass removes it
(`an_expired_object_whose_delete_failed_is_removed_by_a_later_run`).

What an expired segment looks like afterwards:

- Its row stays `verified` (final states never change), so the watermark
  and the playlist are what they were. Segment rows report
  `video_expired_at` and `events_expired_at`.
- `GET .../segments/{index}/media` answers `410 gone` once the video is
  expired; `GET .../segments/{index}/events` does once the events file
  is. A player that reaches an expired part of a playlist gets `410` for
  that segment.
- The session's stored bytes go down by the file's size.

The window counts from **verification**. The server has no notion of a
dataset export (`segcap-sim export` works on a recorder's local data
directory), so "N days after export" cannot be enforced here. If a
downstream consumer copies data out of the bucket, set the window longer
than that consumer's worst lag; the watermark condition above only
guarantees the data was offered, not that it was taken.

Retention is destructive and the recorder is no backup: recorders prune
their local files once the server vouches for a segment. Before
enabling it, run in `dry-run` with the windows set and read what would
go.

## Settings

| Variable | Default | |
|---|---|---|
| `SEGCAP_STORAGE_JOB` | `dry-run` | `off`, `dry-run` or `enforce` |
| `SEGCAP_STORAGE_JOB_INTERVAL_SECS` | 3600 | a run starts at most this often, across all instances (60 or more) |
| `SEGCAP_STORAGE_ORPHAN_MIN_AGE_SECS` | 86400 | the orphan age: garbage younger than this is left alone. At least 3600 and at least `SEGCAP_PRESIGN_SECS` |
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
  job's settings (`job`) and its last finished run with its counters
  (`last_run`).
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
| `segcap_storage_removed_objects_total{reason}`, `segcap_storage_removed_bytes_total{reason}` | removed by this process since it started |
| `segcap_storage_job_runs_total{result}` | runs in this process, `ok` or `error` |

Cardinality is fixed: `kind`, `class`, `mode`, `result` and `reason` are
closed sets, and `device_id` takes at most 11 values at a time however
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
   report them as `missing`.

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
  here. Run `dry-run` first.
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
- **Retention counts from verification, not from export**, and does not
  know whether a consumer has copied the data (see "Retention").
- **Expired segments stay in the playlist.** The playlist is append-only
  and never rewritten; the media route answers `410` for them.
- **Stale `recording` sessions are not closed**, and nothing here
  deletes a session, a device or their rows. Retention removes objects,
  not rows: segment rows, client events, `storage_runs` and
  `storage_audit` grow without bound. Deleting a session row by hand
  (rows cascade) turns its objects into orphans, which the job removes.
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
