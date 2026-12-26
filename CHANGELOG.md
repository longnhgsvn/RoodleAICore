# Changelog

All notable changes to Roodle Core LMS are documented here.

## 1.0.0

### Added

- Clean `roodle_*` PostgreSQL schema with 12 additive migrations and 54 core
  tables.
- Rust workspace with 21 crates: kernel, domain services, storage, jobs, worker,
  route handlers, views, and the HTTP server binary.
- REST API under `/api/v1` covering identity and RBAC, organizations, cohorts,
  categories, courses, sections, enrollment, content, assignments, rubrics,
  gradebook, attendance, quizzes and question banks, notifications, calendar,
  audit logs, and minimal administration.
- Askama server-rendered reference UI at `/login`, `/courses`,
  `/course/{id}`, `/notifications`, `/calendar`, and `/manage/*`.
- OpenAPI description served at `/api/v1/openapi.json`, with English default
  and Vietnamese translations selectable with `?lang=vi`.
- Internationalization layer with English as the default language and
  Vietnamese as the second language, locale key parity checks, and a scanner
  that rejects hardcoded Vietnamese string literals in core source.
- Background worker with job claiming, lease heartbeat, retry/backoff,
  dead-letter handling, outbox events, and signed webhook delivery.
- Operational endpoints `/healthz`, `/readyz`, and `/metrics`; local and S3
  blob storage adapters; backup/restore support in the storage layer.
- Docker Compose quickstart for PostgreSQL, the HTTP server, and the worker,
  plus a demo data seeder (`--seed-demo`).
- English documentation, MIT license, third-party notices, and security policy.
