# SQLx Migrations

## Files

| File | Purpose |
|---|---|
| `0001_init.sql` | Initial identity, course, content, assessment, and system tables |
| `0002_constraints_and_indexes.sql` | Additional query indexes and FK support |
| `0003_cohort.sql` | Cohorts and cohort members |
| `0004_enrollment_withdrawn_sync.sql` | Extended enrollment status/source values |
| `0005_activity_content.sql` | Page, URL, folder, book, and chapter tables |
| `0006_file_course.sql` | Course association for files |
| `0007_rubric_grading.sql` | Rubrics, criteria, levels, grades, and feedback |
| `0008_question_version_history.sql` | Question version snapshots |
| `0009_outbox_webhook.sql` | Outbox version and webhook endpoint/delivery |
| `0010_job_worker.sql` | Worker job scheduling fields |
| `0011_mail_queue.sql` | Mail queue and mail log |
| `0012_audit_observability.sql` | Append-only audit log and worker heartbeat |

## Runner

The `roodle-db` crate embeds `migrations_core/` with `sqlx::migrate!` and
exposes `roodle_db::migrations::run(&pool)`. The server applies migrations when
`AUTO_MIGRATE=1` (default) or with `--migrate-only`; the worker can also apply
them when its `AUTO_MIGRATE` is enabled.

## Rules

1. Never edit a released migration. SQLx stores a checksum for each applied file
   in `_sqlx_migrations`; editing it causes a version mismatch on existing
   databases.
2. Schema changes must be additive: add a new `000N_<description>.sql` file.
3. Do not write `BEGIN` or `COMMIT` inside migration files; the runner wraps
   each migration in a transaction.
4. Keep migrations deterministic and compatible with a fresh PostgreSQL
   database and an already-migrated database.
5. Use the `roodle_` table prefix and composite tenant foreign keys.

## Testing migrations

Unit tests verify that the embedded migration set matches the files on disk and
that table counts and checksums are consistent. Database tests run only when
`ROODLE_DB_TEST_URL` is set to a database whose name contains `test`:

```bash
export ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql'
cargo test -p roodle-db --test migrations -- --nocapture --test-threads=1
```

The test resets the public schema of that test database before running the
migrator, so never point it at a shared or production database.
