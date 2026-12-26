# migrations_core

Clean migrations for Roodle Core LMS using the `roodle_*` schema.

## Rules

1. **Never edit a released migration.** SQLx stores a SHA-384 checksum of each
   file in `_sqlx_migrations`; changing an applied file causes
   `MigrateError::VersionMismatch`.
2. Add a new numbered file `000N_<description>.sql` for every schema change.
3. Do not write `BEGIN` or `COMMIT` in migration files; the runner wraps each
   file in a transaction.
4. Use the `roodle_` table prefix and composite tenant foreign keys. Do not add
   `mdl_*` tables or copy Moodle XMLDB definitions.
5. File names must match `<VERSION>_<DESCRIPTION>.sql`; non-matching files such
   as this README are ignored by SQLx.

## Runner

- `crates/roodle-db/src/migrations.rs` embeds this directory at compile time
  with `sqlx::migrate!("../../migrations_core")`.
- API: `roodle_db::migrations::run(&pool).await`.
- Apply migrations with `roodle-core-server --migrate-only`, or automatically
  with `AUTO_MIGRATE=1`.

## Testing

Set `ROODLE_DB_TEST_URL` to a dedicated database whose name contains `test`:

```bash
export ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql'
cargo test -p roodle-db --test migrations -- --nocapture --test-threads=1
```

The test resets the public schema of that database before migrating.

See [docs/13-core-schema.md](../docs/13-core-schema.md) and
[docs/14-sqlx-migrations.md](../docs/14-sqlx-migrations.md).
