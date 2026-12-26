# Roodle Core LMS

Roodle Core LMS is an MIT-licensed learning management system core written in
Rust. It provides a clean `roodle_*` PostgreSQL schema, domain services, a REST
API under `/api/v1`, an Askama server-rendered reference UI, a background
worker, and English/Vietnamese internationalization with English as the default.

The repository contains only the core LMS workspace: 21 Rust crates,
`migrations_core/`, deployment helpers, and documentation. It does not include
Moodle-derived schema, GPL H5P/CKEditor assets, or optional add-on crates.

> **Scope note:** this repository is the **core only**. It does **not** include
> the production UI or any extended/additional features built on top of the
> core (those live outside this repository and are not part of the MIT-licensed
> core codebase). The Askama templates under `crates/roodle-views-*` and the
> route crates are minimal server-rendered reference views for development and
> API verification, not the product UI.

## Live UI demo

A UI demo running on top of the core is available at:
<https://roodleaicore.chuyendoiso145.com/>

The demo showcases the UI and added features layered over Roodle Core LMS. It
is provided for demonstration only and is not part of the core source code in
this repository.

## Features

- **Identity and access**: organizations, users, roles, capabilities, cohorts,
  sessions, API tokens, password hashing, CSRF protection, and organization
  isolation.
- **Teaching and learning**: categories, courses, sections, enrollment state
  machine, content pages/files/URLs/folders/books, assignments, submissions,
  rubrics, gradebook, attendance, quizzes, attempts, and question banks.
- **Engagement and reporting**: notifications, calendar events, audit logging,
  readiness checks, and metrics.
- **Administration**: a compact REST and SSR surface for organizations, users,
  roles, courses, and settings.
- **Background processing**: job queue with `FOR UPDATE SKIP LOCKED` claiming,
  lease heartbeat, retries, dead-letter handling, outbox events, and signed
  webhook delivery.
- **Storage**: local filesystem blob storage plus an optional S3-compatible
  adapter.
- **API description**: OpenAPI 3.1 document at `/api/v1/openapi.json`.
- **Internationalization**: English default and Vietnamese second language,
  cookie/query language selection, locale key parity, and a hardcoded-string
  scanner.

## Technology

| Component | Choice |
|---|---|
| Language | Rust 1.93.1 |
| HTTP | Axum 0.8, Tower HTTP |
| Database | PostgreSQL 18, SQLx 0.8 |
| Templates | Askama 0.14 |
| API docs | Utoipa / OpenAPI 3.1 |
| Deployment | Docker Compose, systemd-compatible binaries |

## Quick start with Docker Compose

Requirements: Docker with Compose v2, `openssl`, and `curl`.

```bash
./scripts/quickstart.sh init-env   # creates .env with generated secrets (mode 600)
./scripts/quickstart.sh up         # builds images, starts PostgreSQL, app, worker
./scripts/quickstart.sh seed       # seeds demo org, roles, users, and DEMO101
./scripts/quickstart.sh smoke      # checks healthz, readyz, OpenAPI, and login page
```

Open `http://localhost:8080/login`. For the seeded demo accounts, use username
`admin`, `teacher1`, or `student1` with the matching `SEED_ADMIN_PASSWORD`,
`SEED_TEACHER_PASSWORD`, or `SEED_STUDENT_PASSWORD` value in `.env`. Values are
never printed by the script.

Stop the stack:

```bash
./scripts/quickstart.sh down       # stop containers, keep the database volume
./scripts/quickstart.sh reset      # stop containers and delete the volume
```

The Compose stack runs PostgreSQL in a private container, applies migrations on
first start, exposes the app on `ROODLE_CORE_HTTP_PORT` (default `8080`), and
runs the worker on the same image.

## Build from source

```bash
cargo build --release --bin roodle-core-server --bin roodle-worker
```

Set the required environment variables and start the server:

```bash
export DATABASE_URL='postgresql://roodle:YOUR_PASSWORD@localhost:5432/roodle_core'
export JWT_SECRET="$(openssl rand -hex 32)"
export BIND_ADDR='0.0.0.0:8080'
export AUTO_MIGRATE=1

target/release/roodle-core-server --migrate-only
target/release/roodle-core-server --seed-demo   # optional demo data
target/release/roodle-core-server
```

Run the worker in another process:

```bash
DATABASE_URL="$DATABASE_URL" target/release/roodle-worker
```

See [docs/configuration.md](docs/configuration.md) for all environment
variables and CLI flags.

## Workspace layout

| Layer | Crates |
|---|---|
| Kernel | `roodle-core` |
| Domain | `roodle-identity`, `roodle-course`, `roodle-content`, `roodle-assessment`, `roodle-engagement`, `roodle-reporting` |
| Infrastructure | `roodle-db`, `roodle-storage`, `roodle-storage-s3`, `roodle-jobs`, `roodle-worker` |
| HTTP routes | `roodle-route-identity`, `roodle-route-course`, `roodle-route-assessment`, `roodle-route-engagement`, `roodle-route-admin-min`, `roodle-core-server` |
| Views | `roodle-views-course`, `roodle-views-assessment`, `roodle-views-engagement` |

`crates/roodle-core-server` is the composition root for HTTP. Domain services
own business rules and transactions; route crates map HTTP requests to
services; views crates render view-models without database access.

See [docs/architecture.md](docs/architecture.md) and
[docs/adr/0001-core-layers.md](docs/adr/0001-core-layers.md).

## API overview

- `POST /api/v1/auth/login`, `POST /api/v1/auth/logout`
- Organizations, users, roles, cohorts, API tokens: `/api/v1/orgs`,
  `/api/v1/users`, `/api/v1/roles`, `/api/v1/cohorts`
- Categories, courses, sections, enrollment: `/api/v1/categories`,
  `/api/v1/courses`, `/api/v1/courses/{course_id}/sections`,
  `/api/v1/courses/{course_id}/enrollments`
- Assessment endpoints for assignments, submissions, rubrics, gradebook,
  attendance, quizzes, and question banks; course content has a reference SSR
  UI under `/course/{id}/content/...`
- Engagement and reporting: `/api/v1/notifications`, `/api/v1/calendar`,
  `/api/v1/audit-logs`
- Minimal admin routes under `/api/v1/admin/*`
- OpenAPI description: `GET /api/v1/openapi.json` (append `?lang=vi` for
  Vietnamese descriptions)

Errors use `application/problem+json`. Authentication uses a session cookie
with CSRF protection for browser mutations, or a Bearer API token for API
clients. See [docs/api.md](docs/api.md).

## Internationalization

English is the default language (`Lang::En`); Vietnamese is the second language
(`Lang::Vi`). Locale keys live in:

- `crates/roodle-core/locales/core_en.json`
- `crates/roodle-core/locales/core_vi.json`

Select a language with `?lang=vi` (or `?lang=en`) or the `roodle_lang` cookie.
Missing Vietnamese keys fall back to English and then to the key itself.
User-facing messages must not be hardcoded. Check the workspace with:

```bash
python3 scripts/i18n_core_scan.py keys
python3 scripts/i18n_core_scan.py scan --check
```

See [docs/i18n.md](docs/i18n.md).

## Database

`migrations_core/` contains 12 additive migrations that create 54 business
tables using the `roodle_` prefix. Migrations are embedded by `roodle-db` and
applied with `roodle-core-server --migrate-only` or `AUTO_MIGRATE=1`.

- Never edit a released migration; add a new numbered file instead.
- Integration tests skip automatically when `ROODLE_DB_TEST_URL` is unset.
- Database tests require a database whose name contains `test`.

See [docs/13-core-schema.md](docs/13-core-schema.md),
[docs/14-db-constraints.md](docs/14-db-constraints.md), and
[docs/14-sqlx-migrations.md](docs/14-sqlx-migrations.md).

## Testing

```bash
cargo check --workspace --all-targets
cargo test --workspace
```

For database-backed integration tests:

```bash
export ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql'
cargo test --workspace -- --test-threads=1
```

## Documentation

| Document | Contents |
|---|---|
| [docs/architecture.md](docs/architecture.md) | Crate layers, boundaries, and extension model |
| [docs/configuration.md](docs/configuration.md) | Environment variables and CLI flags |
| [docs/api.md](docs/api.md) | HTTP API conventions and route groups |
| [docs/i18n.md](docs/i18n.md) | Locale files, language resolution, scanner |
| [docs/13-core-schema.md](docs/13-core-schema.md) | Core table overview |
| [docs/14-db-constraints.md](docs/14-db-constraints.md) | Constraints and index conventions |
| [docs/14-sqlx-migrations.md](docs/14-sqlx-migrations.md) | Migration runner and workflow |
| [docs/19-admin-scope.md](docs/19-admin-scope.md) | Minimal admin surface |
| [docs/21-security-audit.md](docs/21-security-audit.md) | Security controls |
| [docs/openapi.json](docs/openapi.json) | Generated OpenAPI 3.1 description (English) |
| [SECURITY.md](SECURITY.md) | Vulnerability reporting and security policy |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Development and contribution workflow |
| [CHANGELOG.md](CHANGELOG.md) | Release history |

## License

MIT. See [LICENSE](LICENSE), [NOTICE](NOTICE), and
[THIRD_PARTY.md](THIRD_PARTY.md).
