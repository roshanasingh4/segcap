# Deploying segcap-server

The server is one stateless container. State lives in Postgres (metadata and
the verification job queue) and in an S3-compatible bucket (segments). Any
platform that runs a container and gives it environment variables works:
a VM with Docker, Kubernetes, Cloud Run, Fly, Render, Railway, ECS.

The reference setup below uses Cloudflare R2 and Neon because both have free
tiers and no egress fees, but nothing in the code is specific to them.

## 1. Object storage (Cloudflare R2)

1. Create a bucket, e.g. `segcap`.
2. Create an R2 API token with **Object Read & Write** on that bucket only.
   Note the access key id, secret, and the S3 endpoint
   `https://<account-id>.r2.cloudflarestorage.com`.
3. Lifecycle rules. The bucket has two prefixes:
   - `uploads/{session}/...`: where recorders write through presigned URLs.
     Nothing here is ever served. The verifier deletes these objects after
     copying them, so anything left is a partial, abandoned, or rejected
     upload.
   - `verified/{session}/{upload tag}/...`: copies the verifier made and
     checked, one set per upload attempt. Only these are served (playlist
     media and input events). The copies of a rejected upload are deleted
     by the verifier.

   Add:
   - **Abort incomplete multipart uploads after 7 days** (R2 dashboard:
     bucket, Settings, Object lifecycle rules). Recorders that crash or go
     offline leave partial uploads behind. The server notices an aborted
     upload when a recorder resumes and starts a new one, so any age longer
     than a recorder's realistic offline period is safe.
   - **Delete objects under `uploads/` after 30 days** (optional, as a
     second line behind the server's storage job; see `docs/storage.md`).
     The job removes originals of rejected, lost and verified segments
     and objects without a row once it runs with
     `SEGCAP_STORAGE_JOB=enforce`; it keeps the events file of an upload
     that was never completed, which this rule removes. Keep the age well
     above the longest
     time a segment can wait in the verification queue during an outage:
     an object expired before it is verified fails with `size_mismatch`
     and the recorder has to upload it again. Scope the rule to the
     `uploads/` prefix exactly; a bucket-wide expiration would delete
     recordings.
   - Never expire `verified/` automatically unless you mean to delete
     recordings.

   On AWS S3 the equivalents are `AbortIncompleteMultipartUpload
   { DaysAfterInitiation: 7 }` and an `Expiration { Days: 30 }` rule with
   prefix `uploads/`:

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
4. CORS. The recorder is a native client and needs none. A browser player
   (hls.js in the dashboard) follows each playlist entry's redirect to the
   storage host and fetches byte ranges from it, so the bucket needs a rule
   for the dashboard's origin:

   ```json
   [{
     "AllowedOrigins": ["https://dashboard.example.com"],
     "AllowedMethods": ["GET", "HEAD"],
     "AllowedHeaders": ["Range"],
     "ExposeHeaders": ["Content-Range", "Content-Length", "ETag"],
     "MaxAgeSeconds": 3600
   }]
   ```

   Presigned `PUT` from browsers is never used, so do not allow it.

Settings:

```
S3_ENDPOINT=https://<account-id>.r2.cloudflarestorage.com
S3_REGION=auto
S3_BUCKET=segcap
S3_ACCESS_KEY_ID=...
S3_SECRET_ACCESS_KEY=...
```

For MinIO or other services without virtual-hosted buckets, also set
`S3_FORCE_PATH_STYLE=true`. For AWS S3, omit `S3_ENDPOINT` and set
`S3_REGION` to the bucket's region.

## 2. Postgres (Neon)

Create a project and database, and use its connection string with
`sslmode=require`:

```
DATABASE_URL=postgres://user:password@ep-xxx.region.aws.neon.tech/segcap?sslmode=require
```

Migrations (`server/migrations/`) are embedded in the binary and run at
startup, so there is no separate migration step. Any Postgres 13+ works.
The server keeps at most 16 connections per process, plus one more while
a run of the storage job is in progress and up to four more while a
deletion step runs (`docs/storage.md`, "Deletion"). A step that is
stopped has its connections ended at once (`pg_terminate_backend` on
the backends that carry the step's own `application_name`, which the
server's role may do); should that fail, Postgres ends them within ten
minutes.

Use a **direct connection, or a pooler in session mode**. The server
relies on connection state: the storage job's run lock is a
session-level advisory lock (and the watermark listener uses `LISTEN`).
Behind a transaction-mode pooler (PgBouncer in transaction mode, Neon's
pooled endpoint) the job lock can be left held on a server connection
the process no longer talks to, and from then on no run starts; or two
instances can both be given the lock and run at once. If the
instances that serve requests have to go through such a pooler, set
`SEGCAP_STORAGE_JOB=off` on them and run one instance with a direct
connection and the job enabled (`docs/storage.md`, "Limitations").

**Upgrading to the watermark migration (`0002_watermark`).** Stop every
server process of the previous version before the first process of the new
version starts; do not roll this one out instance by instance. The
migration computes each session's processed watermark from its segment
rows and from then on every change to a segment advances it in the same
transaction. A process of the previous version that is still running
changes segment rows without advancing the watermark, and the stored
watermark of the sessions it touches then stays behind until another
segment of that session changes. The migration also replaces the index
the verification queue is claimed through, which an old process would
miss. Start the new version only once the old processes have exited; it
runs the migration at startup, and further instances can be added as
usual afterwards. While it runs, recorders keep their segments and upload
when the server is back.

**Upgrading to the storage migrations (`0003_storage` to
`0006_storage_events_retention_index`).** No downtime is needed, but
know what each does on a database that already holds many segments:

| Migration | What it does | Locks | Cost |
|---|---|---|---|
| `0003_storage` | adds nullable columns to `segments` and columns with constant defaults to `sessions`, creates the accounting trigger, three small tables and a partial index on `sessions` | `ACCESS EXCLUSIVE` on `segments` and on `sessions`, for catalog changes only: no table is rewritten. The index on `sessions` is built under a lock that blocks writes to `sessions` | milliseconds for the columns and the trigger; the index is one pass over `sessions` (it is empty at that point: all counters are 0). The migration waits for transactions that hold the tables, and requests queue behind it while it waits, so run it when no long transaction is open |
| `0004_storage_backfill` | fills the per-session counters from the verified segments | `SHARE ROW EXCLUSIVE` on `segments` for the whole migration: writes to `segments` wait (upload start, complete, verdicts, tombstones), reads do not (playlists, dashboard, watermark polls). Session rows it updates stay locked until it commits, so heartbeats of those sessions wait too | one pass over the verified segments plus one update per session that has any. Roughly a second per million segment rows on ordinary hardware; this is an estimate, not a measurement. Recorders retry what waited or timed out |
| `0005_storage_video_retention_index`, `0006_storage_events_retention_index` | build the two indexes the retention scan walks | `CREATE INDEX CONCURRENTLY`: writes are not blocked. Each runs outside a transaction | two passes over `segments` each. If one is interrupted (the process is killed during the build) it leaves an invalid index behind, and the next start fails with "relation already exists" instead of quietly keeping an index that cannot be used: run `DROP INDEX CONCURRENTLY segments_video_retention` (or `segments_events_retention`, whichever the error names) and start again |

Until `0005` and `0006` are done the server is not serving: migrations
run before it listens. On a very large `segments` table, expect the
first start of this version to take as long as those two index builds.

Old and new processes can run side by side during the rollout, with two
things to know. A process of the previous version does not record when
a watermark passes a segment; retention then counts such a segment from
the moment `0003` ran, which is a little early. And nothing binds the
bucket yet. So: roll out every instance first, with
`SEGCAP_STORAGE_JOB` unset (`dry-run`), then follow "Turning the storage
job on" below.

**Turning the storage job on for an existing deployment.** The job
deletes only from a bucket that carries this database's marker
(`docs/storage.md`, "One bucket, one database"). A new deployment binds
its empty bucket by itself. A bucket that already holds recordings has
to be adopted once:

1. Run in `dry-run` (the default) and read `GET /v1/storage`:
   `deployment_id`, and in `last_run.stats` what a run would remove and
   `binding` (`marker_absent` for a bucket never bound).
2. Set `SEGCAP_STORAGE_ADOPT_BUCKET=<deployment_id>/none` (the second
   half is `last_run.stats.marker`: what the adoption replaces) and
   `SEGCAP_STORAGE_JOB=enforce` on one instance. Its next run writes
   `segcap-deployment.json` to the bucket and enforces.
3. Remove `SEGCAP_STORAGE_ADOPT_BUCKET` again. Left in place it adopts
   nothing further, and every run warns and sets
   `segcap_storage_adopt_setting_stale` to 1 until it is removed.

**After restoring the database from a backup**, set
`SEGCAP_STORAGE_JOB=dry-run` before starting the server and follow
"After a database restore" in `docs/storage.md`. To a restored database,
recordings made since the backup look like objects nobody needs. The
job refuses to enforce when it can tell (the bucket's marker has seen
enforcing runs the database has not), keeps such objects for 30 days,
and refuses to delete them when there are many; none of that replaces
looking before enforcing again.

**Upgrading to ledger rules version 2 and facts version 2.** This
version changes what ends a lock, a pause or a blind stretch that is
never closed (only input without the `injected` flag does, see
`docs/ledger.md`). Know two things before rolling it out:

- Every stored events file is read once more. Facts of version 1 are
  computed again from their events file wherever it is still stored,
  `FACTS_VERSION` being bumped, and every session is assessed again
  under the new rule key. The catch-up walk queues 500 sessions a
  minute and pauses while 2000 wait, so this spreads over hours on a
  large deployment, with storage reads to match.
- Old sessions may gain entries that take time away. A session whose
  injected input used to end such a stretch now keeps the stretch open,
  and where its events files expired, facts of version 1 that hold any
  injected event no longer end a stretch at all. Either way the new
  assessment can accept less, and its entry has a negative
  `accepted_delta_seconds`, dated at the time of the reassessment. The
  totals of the period in which the upgrade runs show it.

Migration `0012_device_installation` adds two nullable columns and a
partial unique index on `devices` (empty at that point): milliseconds.
Migration `0013_deletion_give_ups` adds a column with a constant
default to `deletions`: no rewrite, milliseconds.
Migration `0014_deletion_give_ups_frozen` replaces the trigger
function that keeps a completed deletion unchanged, so that it covers
that column too: milliseconds.

## 3. Secrets

```
SEGCAP_ENROLL_KEY=$(openssl rand -base64 32)
SEGCAP_VIEWER_TOKEN=$(openssl rand -base64 32)
```

The enrollment key is typed into each recorder once to obtain its own device
token; rotate it at will (existing devices keep working). The viewer token is
what the dashboard uses. Store both in your platform's secret store, never in
the image or the repository. See `.env.example` for every variable.

## 4. Build and run

```
docker build -f server/Dockerfile -t segcap-server .
docker run --rm -p 8080:8080 --env-file .env segcap-server
curl http://localhost:8080/healthz   # -> ok
```

Without Docker: `cargo run --release -p segcap-server` with the same
environment variables.

Health check: `GET /healthz` (no auth). The process shuts down gracefully on
SIGTERM or Ctrl-C: it stops accepting connections, answers waiting
watermark long polls with what they have, finishes in-flight requests
(for at most 20 seconds, then drops what is left), hands each
verification worker's current job back to the queue, and closes its
database connections. Give the container a stop timeout of 30 seconds
or more. A job interrupted by a hard kill is picked up again when its
5-minute lease runs out (workers renew it every minute while they run).

## 5. Limits

Every cap is an environment variable; the defaults suit a small fleet.
See the "Limits" table in `docs/api.md` for the responses.

| Variable | Default | |
|---|---|---|
| `SEGCAP_MAX_SEGMENT_BYTES` | 2147483648 (2 GiB) | at most 5 GiB, the single-copy limit |
| `SEGCAP_MAX_EVENTS_BYTES` | 67108864 (64 MiB) | |
| `SEGCAP_MAX_SESSIONS_PER_DAY` | 500 | new sessions per device per 24 h |
| `SEGCAP_MAX_SEGMENTS_PER_SESSION` | 100000 | |
| `SEGCAP_MAX_EVENTS_PER_SESSION` | 100000 | |
| `SEGCAP_MAX_CONCURRENT_REQUESTS` | 512 | per process; more get `503` at once. A watermark long poll does not count while it waits |
| `SEGCAP_MAX_LONG_POLLS` | 4096 | watermark long polls waiting at once, per process |
| `SEGCAP_MAX_LONG_POLLS_PER_DEVICE` | 8 | of those, per device token |
| `SEGCAP_MAX_LONG_POLLS_PER_VIEWER` | 256 | of those, for the viewer token |
| `SEGCAP_REQUEST_TIMEOUT_SECS` | 30 | per request; `503` when exceeded |
| `SEGCAP_STALE_AFTER_SECS` | 600 | a `recording` session with no heartbeat and no change for this long is flagged `stale` (10 to 31536000); nothing is closed automatically |
| `SEGCAP_METRICS_TOKEN` | unset | a second bearer token accepted by `/metrics` only, so the scraper does not hold the viewer token |
| `SEGCAP_ADMIN_TOKEN` | unset | bearer token for the routes under `/v1/admin` (remote configuration and the kill switch, ledger adjustments, deletion). At least 16 characters, different from the other three. Unset: those routes answer `403`. It does not open the read routes |

The storage job (stale multipart uploads, orphaned objects, retention)
and the cost estimate have their own settings, all optional:
`SEGCAP_STORAGE_JOB` (`dry-run` by default: it reports and deletes
nothing), `SEGCAP_STORAGE_JOB_INTERVAL_SECS`,
`SEGCAP_STORAGE_ORPHAN_MIN_AGE_SECS`,
`SEGCAP_STORAGE_ORPHAN_COPY_MIN_AGE_SECS`,
`SEGCAP_STORAGE_MAX_ORPHAN_COPIES`,
`SEGCAP_STORAGE_MAX_ORPHAN_COPY_PERCENT`, `SEGCAP_STORAGE_ADOPT_BUCKET`,
`SEGCAP_STORAGE_MULTIPART_MAX_AGE_SECS`,
`SEGCAP_STORAGE_FAILED_GRACE_SECS`, `SEGCAP_STORAGE_MAX_DELETES_PER_RUN`,
`SEGCAP_RETENTION_VIDEO_DAYS`, `SEGCAP_RETENTION_EVENTS_DAYS` and
`SEGCAP_STORAGE_PRICE_PER_GB_MONTH`. They are explained in
[`docs/storage.md`](storage.md).

The ledger of accepted time runs in every instance by default. Its
worker and thresholds are `SEGCAP_LEDGER_WORKER`,
`SEGCAP_LEDGER_ASSESS_INTERVAL_SECS`, `SEGCAP_LEDGER_IDLE_SECS`,
`SEGCAP_LEDGER_WINDOW_SECS`, `SEGCAP_LEDGER_INJECTED_MIN_EVENTS`,
`SEGCAP_LEDGER_INJECTED_SHARE`, `SEGCAP_LEDGER_SCRIPTED_MIN_GAPS`,
`SEGCAP_LEDGER_SCRIPTED_VARIATION`, `SEGCAP_LEDGER_POINTER_ONLY_SECS`,
`SEGCAP_LEDGER_WALL_CLOCK_SLACK_SECS`,
`SEGCAP_LEDGER_OVERLAP_SLACK_SECS` and
`SEGCAP_LEDGER_ACCEPT_WITHOUT_INPUT`, all optional and explained in
[`docs/ledger.md`](ledger.md). Give every instance the same threshold
values: a change of threshold makes the ledger assess every session
again and record the differences, which is what you want when you
change a rule and not what you want from two instances that disagree.

Deletion on request (`docs/storage.md`, "Deletion") needs
`SEGCAP_ADMIN_TOKEN` to be asked for and a deletion worker to be
carried out. The worker runs in every instance unless
`SEGCAP_DELETION_WORKER=off`; at least one instance must run it.

Upgrading an existing deployment: migrations 0007 to 0011 add the
remote configuration, ledger and deletion tables and one column. What
each costs on a database that already holds many sessions:

| Migration | What it does | Locks | Cost |
|---|---|---|---|
| `0007_remote_config` | new tables and triggers on them | none on existing tables | milliseconds |
| `0008_ledger` | new tables, and one trigger on `sessions` that queues a session for assessment when its watermark or state changes | `SHARE ROW EXCLUSIVE` on `sessions` for the moment the trigger is created: writes to `sessions` (registration, state changes, heartbeats that name a session, watermark advances) wait for it, reads do not. It waits in turn for transactions that are writing to `sessions`, and holds up later writers while it waits | milliseconds once it has the lock. It reads and writes no existing row: existing sessions are **not** queued by the migration |
| `0009_ledger_sha256_index` | the index the replayed-content rule looks up | `CREATE INDEX CONCURRENTLY`, outside a transaction: writes are not blocked | two passes over `segments`. If the build is interrupted it leaves an invalid index: drop `segments_sha256` by hand and start again |
| `0010_deletion` | new tables, and one trigger on `sessions` that refuses a row for a deleted id | `SHARE ROW EXCLUSIVE` on `sessions`, as for `0008` | milliseconds |
| `0011_storage_adoption` | one nullable column on the one-row table `storage_deployment` | `ACCESS EXCLUSIVE` on that table | milliseconds |

After the upgrade every existing session is assessed once. The
migration does not do that; a catch-up walk in the ledger worker does,
500 sessions a minute by primary key, and it queues nothing while 2000
sessions are already waiting (`docs/ledger.md`, "Rule versions and
threshold changes"). `segcap_ledger_queue_sessions` shows the queue,
not the whole backlog: on a large database the first pass takes
`sessions / 500` minutes at least, and longer if assessment is the
slower side. Sessions that are still recording do not wait for the
walk; their own changes queue them.

Entries are appended to the ledger one at a time across the deployment
(`docs/ledger.md`, "Totals over a period"); with several instances
assessing, that lock is where they queue.

What `enforce` can delete under `verified/`, where the recordings are:

- With a retention window: the files of verified segments, once the
  window has passed since the segment was offered to consumers. After
  that the recording exists nowhere (recorders prune their copies of
  offered segments).
- With or without a retention window: objects that no row of this
  database explains, once they are 30 days old
  (`SEGCAP_STORAGE_ORPHAN_COPY_MIN_AGE_SECS`). Normally those are
  leftovers. If rows are missing (a restored database, a wrong
  `DATABASE_URL`, a second deployment on the same bucket, rows deleted
  by hand) they are recordings. The marker in the bucket and the limits
  on how many such objects a run will delete are the guards against
  that; they are described in `docs/storage.md` and they are not a
  substitute for backups of the database.

In `dry-run` and `off` nothing is deleted.

A long poll over one of its caps is answered at once with the current
state instead of waiting; it is never an error. Each waiting long poll
holds a connection and a little memory but no database connection, so the
caps bound memory, not database load. `/readyz` probes the database and
the bucket at most once a second however often it is called.

The verifier streams each segment to a temp file while hashing it, so each
worker needs disk space for one segment of the maximum size. Set
`SEGCAP_TMP_DIR` to put those files on a volume other than the system temp
directory.

## 6. Verification semantics

- `failed` is definite: the verifier read the stored bytes and they do not
  match what the recorder declared, or they are not a valid segment, or
  they exceed a content limit. The segment carries an `error_code`
  (`size_mismatch`, `checksum_mismatch`, `malformed`, `limit_exceeded`)
  and the recorder uploads it again.
- Transient trouble (storage or Postgres unavailable, a timeout, a worker
  restart) never fails a segment. The job is retried with exponential
  backoff capped at 10 minutes, indefinitely; the segment stays `uploaded`
  and recorders keep waiting. A storage outage therefore delays
  verification but loses nothing.
- A job that kills its worker (out of memory, a crash) or runs into the
  one hour job timeout five times in a row is buried: its segment is
  marked `failed` with `malformed` in the same transaction, and the job
  keeps `dead_at` and `last_error` in the `jobs` table for inspection.

## 7. Scaling and operations

- **Instances**: run as many as you like behind a load balancer. The job
  queue uses `FOR UPDATE SKIP LOCKED` with leases, so verification work is
  shared without double processing. `SEGCAP_VERIFY_WORKERS` sets workers
  per instance (default 2).
- **Storage job**: every instance runs it; a Postgres advisory lock lets
  one run at a time and the last run's row keeps the interval across
  instances. Watch `segcap_storage_last_run_timestamp_seconds`,
  `segcap_storage_missing_objects`, `segcap_storage_last_run_refused`
  (any series at 1: the job declined to delete and needs a look) and the
  `segcap_storage_reclaimable_*` gauges (`docs/storage.md`). The run
  lock needs a direct or session-mode database connection (section 2).
- **Rate limiting**: `POST /v1/devices` is limited per client address in
  memory (burst of 10, then one per 6 s; IPv6 grouped by /64). Behind a
  reverse proxy or load balancer, set `SEGCAP_TRUSTED_PROXY=true` so the
  address is taken from the last `X-Forwarded-For` entry (the one your
  proxy appended). Do not set it when clients can reach the server
  directly: they could then choose their own address.
- **TLS**: terminate at your platform's load balancer or a reverse proxy.
  Set `SEGCAP_PUBLIC_URL` to the external URL.
- **Presigned URL lifetime**: `SEGCAP_PRESIGN_SECS` (default 900). Clients
  request fresh URLs when resuming. The playlist lists stable
  `segments/{index}/media` paths that redirect to a fresh presigned URL on
  every request, so it never goes stale.

## 8. Running the tests

The server and uploader integration tests need a Postgres they can create
databases in (each test gets its own). Without `TEST_DATABASE_URL` they are
skipped, except when `CI` is set, where a missing database fails the run.

```
docker run -d --name segcap-pg -p 5432:5432 \
  -e POSTGRES_USER=segcap -e POSTGRES_PASSWORD=segcap -e POSTGRES_DB=segcap \
  postgres:16
TEST_DATABASE_URL=postgres://segcap:segcap@localhost:5432/segcap cargo test --workspace
```

In GitHub Actions, the same as a service container:

```yaml
services:
  postgres:
    image: postgres:16
    env:
      POSTGRES_USER: segcap
      POSTGRES_PASSWORD: segcap
      POSTGRES_DB: segcap
    ports: ["5432:5432"]
    options: >-
      --health-cmd "pg_isready -U segcap" --health-interval 5s
      --health-timeout 5s --health-retries 10
env:
  CI: "true"
  TEST_DATABASE_URL: postgres://segcap:segcap@localhost:5432/segcap
```

The role needs `CREATEDB` (the image's `POSTGRES_USER` is a superuser).
Storage is an in-process S3 server, so no bucket is needed. The end to end
playlist test decodes the result with `ffmpeg` when it is installed.

Every other test layer (the end-to-end and chaos scenarios with the real
binaries, schema upgrades, accessibility, supply chain, soak, coverage)
and how to run each one: [testing.md](testing.md).
