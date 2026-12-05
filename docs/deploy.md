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
3. Add a lifecycle rule: **abort incomplete multipart uploads after 7 days**
   (R2 dashboard: bucket, Settings, Object lifecycle rules, "Abort
   incomplete multipart uploads"). Clients that crash or give up leave
   partial uploads behind; this rule reclaims them. The server notices an
   aborted upload when a client resumes and starts a new one, so the rule
   is safe at any age longer than a client's realistic offline period.
   On AWS S3 the equivalent is a lifecycle rule with
   `AbortIncompleteMultipartUpload { DaysAfterInitiation: 7 }`.
4. CORS: not needed. The recorder is a native client, and the dashboard
   plays video through presigned GET URLs with a `<video>`/hls.js player.
   If you host the dashboard on a different origin and hls.js fetches
   segments with XHR, add a rule allowing `GET` and `HEAD` from that
   origin with the `Range` header. Presigned `PUT` from browsers is never
   used, so do not allow it.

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
SIGTERM or Ctrl-C: it stops accepting connections, finishes in-flight
requests, and lets each verification worker finish its current job. A job
interrupted by a hard kill is picked up again after its 15-minute lease.

## 5. Scaling and operations

- **Instances**: run as many as you like behind a load balancer. The job
  queue uses `FOR UPDATE SKIP LOCKED`, so verification work is shared
  without double processing. `SEGCAP_VERIFY_WORKERS` sets workers per
  instance (default 2); each streams one segment at a time through a temp
  file, so give the container disk space for a few segments.
- **Rate limiting**: `POST /v1/devices` is limited per client IP in memory
  (burst of 10, then one per 6 s). Behind a proxy every client shares the
  proxy's address, which turns this into a global limit; that is
  acceptable for enrollment, which is rare.
- **TLS**: terminate at your platform's load balancer or a reverse proxy.
  Set `SEGCAP_PUBLIC_URL` to the external URL.
- **Presigned URL lifetime**: `SEGCAP_PRESIGN_SECS` (default 900). Clients
  request fresh URLs when resuming, and players reload the playlist.
- **Dead jobs**: jobs that exhausted their attempts keep `dead_at` and
  `last_error` in the `jobs` table for inspection; their segment is marked
  `failed`, which makes the client re-upload it.
