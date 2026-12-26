# Architecture

Roodle Core LMS is a modular monolith compiled as a Rust workspace. Crates are
split by bounded context and layer, with a single HTTP composition root and a
separate background worker binary.

## Crates

| Layer | Crate | Responsibility |
|---|---|---|
| Kernel | `roodle-core` | Shared IDs, money, errors, request context, capabilities, pagination, status enums, redaction, i18n |
| Domain | `roodle-identity` | Organizations, users, roles, capabilities, cohorts, sessions, authentication |
| Domain | `roodle-course` | Categories, courses, sections, enrollment, activity registry |
| Domain | `roodle-content` | Pages, files, folders, URLs, books |
| Domain | `roodle-assessment` | Assignments, submissions, rubrics, gradebook, attendance, quizzes, question banks |
| Domain | `roodle-engagement` | Notifications, calendar events, mail port |
| Domain | `roodle-reporting` | Audit recording and health/readiness helpers |
| Infrastructure | `roodle-db` | Embedded SQLx migrator for `migrations_core/` |
| Infrastructure | `roodle-storage` | Blob storage port and local filesystem adapter |
| Infrastructure | `roodle-storage-s3` | Optional S3-compatible adapter |
| Infrastructure | `roodle-jobs` | Job queue, outbox dispatcher, webhook delivery |
| Infrastructure | `roodle-worker` | Worker runtime binary (`roodle-worker`) |
| HTTP | `roodle-route-identity` | Identity REST API and SSR pages |
| HTTP | `roodle-route-course` | Category, course, section, enrollment API and course UI |
| HTTP | `roodle-route-assessment` | Assessment API and pages |
| HTTP | `roodle-route-engagement` | Notification and calendar API/pages |
| HTTP | `roodle-route-admin-min` | Minimal admin REST API and `/manage/*` UI |
| HTTP | `roodle-core-server` | HTTP composition root binary (`roodle-core-server`), OpenAPI, health, seed |
| Views | `roodle-views-course` | Askama view-models and templates for courses/content |
| Views | `roodle-views-assessment` | Askama view-models and templates for assessment |
| Views | `roodle-views-engagement` | Askama view-models and templates for engagement |

## Dependency rules

1. `roodle-core` depends on no other workspace crate and has no web, database,
   or template dependencies.
2. Domain crates depend on `roodle-core`; domain rules are independent of Axum,
   Askama, and HTTP types.
3. Service code owns transactions and business rules. Route crates do not run
   SQL directly.
4. Views crates have no database or route dependencies; they render view-models
   prepared by route handlers.
5. Only `roodle-core-server` merges HTTP routers and exposes the web surface.
   `roodle-worker` runs background work without opening an HTTP port.
6. The workspace does not use dynamic `.so` plugins. Extensions compile as Rust
   crates against public core types, or integrate over REST `/api/v1`, outbox
   events, and webhooks.

## Request flow

```text
HTTP request
  -> roodle-core-server (middleware: security headers, language, errors)
  -> route crate (extractor, auth/CSRF, DTO mapping)
  -> domain service (authorization, transaction, audit/outbox)
  -> repository / SQLx (PostgreSQL, roodle_* schema)
  -> route response (JSON problem+json or Askama HTML)
```

## Background flow

The worker claims rows from `roodle_job` using `FOR UPDATE SKIP LOCKED`, renews
leases through a heartbeat, retries with backoff, and records dead-letter jobs.
The same process can dispatch outbox events to registered webhook endpoints and
sign payloads with HMAC.

See [ADR 0001](adr/0001-core-layers.md) for the dependency decisions.
