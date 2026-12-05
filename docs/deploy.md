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
Use the pooled endpoint if you run many instances; the server keeps at most
16 connections per process.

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

The storage job (stale multipart uploads, orphaned objects, retention)
and the cost estimate have their own settings, all optional:
`SEGCAP_STORAGE_JOB` (`dry-run` by default: it reports and deletes
nothing), `SEGCAP_STORAGE_JOB_INTERVAL_SECS`,
`SEGCAP_STORAGE_ORPHAN_MIN_AGE_SECS`,
`SEGCAP_STORAGE_MULTIPART_MAX_AGE_SECS`,
`SEGCAP_STORAGE_FAILED_GRACE_SECS`, `SEGCAP_STORAGE_MAX_DELETES_PER_RUN`,
`SEGCAP_RETENTION_VIDEO_DAYS`, `SEGCAP_RETENTION_EVENTS_DAYS` and
`SEGCAP_STORAGE_PRICE_PER_GB_MONTH`. They are explained in
[`docs/storage.md`](storage.md). No verified recording is deleted unless
a retention window is set and the job runs in `enforce` mode.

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
  `segcap_storage_missing_objects` and the `segcap_storage_reclaimable_*`
  gauges (`docs/storage.md`).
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
