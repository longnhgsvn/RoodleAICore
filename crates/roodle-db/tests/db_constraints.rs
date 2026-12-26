//! Wrapper de cargo chay test `tests/db_constraints.rs` (deliverable o goc repo)
//! trong crate `roodle-db`:
//!   ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//!     ./scripts/cargo.sh test -p roodle-db --test db_constraints -- --nocapture --test-threads=1
include!("../../../tests/db_constraints.rs");
