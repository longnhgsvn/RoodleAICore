# Configuration

## Server environment

`roodle-core-server` reads configuration from environment variables or an env
file passed with `--env-file <path>`.

| Variable | Required | Default | Description |
|---|---|---|---|
| `DATABASE_URL` | Yes | - | PostgreSQL connection string for the core database |
| `JWT_SECRET` | Yes | - | Session/CSRF signing secret, at least 16 characters |
| `BIND_ADDR` | No | `0.0.0.0:8080` | Listen address and port |
| `COOKIE_SECURE` | No | `0` | Set `1` behind HTTPS to mark cookies Secure and add HSTS |
| `AUTO_MIGRATE` | No | `1` | Apply `migrations_core/` on startup |
| `DATABASE_MAX_CONNECTIONS` | No | `20` | SQLx connection pool size |
| `ROODLE_WORKER_HEARTBEAT_TTL_SECONDS` | No | `60` | Readiness heartbeat TTL for the worker |
| `SEED_ADMIN_PASSWORD` | No | - | Password for demo `admin` user with `--seed-demo` |
| `SEED_TEACHER_PASSWORD` | No | - | Password for demo `teacher1` user |
| `SEED_STUDENT_PASSWORD` | No | - | Password for demo `student1` user |

Generate secrets with `openssl rand -hex 32`. Never commit real environment
values.

### Server CLI

```text
roodle-core-server [--env-file <path>] [--migrate-only] [--seed-demo]
                   [--healthcheck] [--help]
```

- `--migrate-only`: apply migrations and exit.
- `--seed-demo`: create demo organization, roles, accounts, category, and course.
- `--healthcheck`: call local `/healthz`; exits 0 on HTTP 200.

## Worker environment

| Variable | Default | Description |
|---|---|---|
| `DATABASE_URL` | required | Same core database |
| `AUTO_MIGRATE` | `0` | Apply migrations at worker start |
| `DATABASE_MAX_CONNECTIONS` | `5` | Worker pool size |
| `ROODLE_WORKER_ID` | hostname-based | Worker identity for leases |
| `ROODLE_WORKER_CONCURRENCY` | `4` | Parallel job slots |
| `ROODLE_WORKER_LEASE_SECONDS` | `60` | Job lease duration |
| `ROODLE_WORKER_POLL_MS` | `500` | Idle poll interval |
| `ROODLE_WORKER_RETRY_BACKOFF_SECONDS` | `30` | Retry delay base |
| `ROODLE_WORKER_HEARTBEAT_SECONDS` | `15` | Heartbeat interval |
| `ROODLE_OUTBOX_DISPATCH` | `1` | Set `0` to disable webhook dispatch |
| `ROODLE_OUTBOX_BATCH_SIZE` | `20` | Outbox rows per batch |
| `ROODLE_OUTBOX_MAX_ATTEMPTS` | `8` | Maximum delivery attempts |
| `ROODLE_OUTBOX_BACKOFF_SECONDS` | `30` | Delivery retry base |
| `ROODLE_OUTBOX_POLL_MS` | `1000` | Outbox poll interval |

Worker flags include `--migrate-only`, `--once`, `--worker-id`,
`--concurrency`, `--lease-seconds`, `--poll-ms`, and the outbox option flags.
See `crates/roodle-worker/src/main.rs --help` for the complete list.

## S3-compatible storage

`roodle-storage-s3` reads:

- `ROODLE_STORAGE_S3_ENDPOINT` (required)
- `ROODLE_STORAGE_S3_BUCKET` (required)
- `ROODLE_STORAGE_S3_REGION` (default `us-east-1`)
- `ROODLE_STORAGE_S3_ACCESS_KEY` (required)
- `ROODLE_STORAGE_S3_SECRET_KEY` (required)
- `ROODLE_STORAGE_S3_SESSION_TOKEN` (optional)
- `ROODLE_STORAGE_S3_PREFIX` (optional)
- `ROODLE_STORAGE_S3_PATH_STYLE` (default `true`)
- `ROODLE_STORAGE_S3_STAGE_DIR` (optional temporary upload directory)

## Docker Compose variables

The Compose quickstart uses `.env` with:

- `ROODLE_CORE_DB_PASSWORD`
- `ROODLE_CORE_JWT_SECRET`
- `ROODLE_CORE_BIND_IP` (default `0.0.0.0`)
- `ROODLE_CORE_HTTP_PORT` (default `8080`)
- `ROODLE_CORE_COOKIE_SECURE` (default `0`)
- `SEED_ADMIN_PASSWORD`, `SEED_TEACHER_PASSWORD`, `SEED_STUDENT_PASSWORD`

`./scripts/quickstart.sh init-env` generates random values for all of them and
writes `.env` with mode 600.
