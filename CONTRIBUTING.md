# Contributing to Roodle Core LMS

Thanks for your interest in improving Roodle Core LMS.

## Development setup

Requirements:

- Rust 1.93.1 (see `rust-toolchain.toml`)
- PostgreSQL 16 or newer for integration tests
- Docker and Docker Compose are optional for the quickstart stack

Build and run checks:

```bash
cargo check --workspace --all-targets
cargo test --workspace
```

Unit tests run without a database. Database integration tests read
`ROODLE_DB_TEST_URL`; when it is unset they print `SKIP` and return. Use a
dedicated test database whose name contains `test`, for example:

```bash
export ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql'
cargo test --workspace -- --test-threads=1
```

## Code guidelines

- Keep HTTP handlers thin: put business rules and transactions in the domain
  service layer.
- Route crates must not contain SQL; call services and map DTOs.
- Views crates must not access the database; render view-models prepared by
  the route layer.
- Return `application/problem+json` for API errors and avoid panicking on
  user-controlled input.
- Migrations in `migrations_core/` are additive. Never edit a released
  migration; add a new numbered file and test it on a fresh database.
- User-facing messages must use i18n keys in `crates/roodle-core/locales/`
  (`core_en.json` is the default, `core_vi.json` is the second language).
  Run `python3 scripts/i18n_core_scan.py scan --check` and
  `python3 scripts/i18n_core_scan.py keys` before submitting UI/API text changes.
- Never commit `.env` files, credentials, tokens, private keys, logs, database
  dumps, or local storage data.

## Pull requests

1. Keep changes focused and include tests for behavior changes.
2. Update documentation when configuration, API, or schema changes.
3. Confirm `cargo fmt --check` and `cargo clippy --workspace --all-targets`
   pass on your change.
4. Describe the motivation, the change, and the verification commands you ran.

## License of contributions

By contributing, you agree that your contributions to the project code and
documentation are licensed under the MIT License in `LICENSE`. Do not add
GPL/AGPL code or assets to this repository.
