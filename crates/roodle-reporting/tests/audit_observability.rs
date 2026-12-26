// Wrapper de cargo chay test `tests/audit_observability.rs` (deliverable o goc
// repo) trong crate `roodle-reporting`:
//   ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//     ./scripts/cargo.sh test -p roodle-reporting --test audit_observability \
//     -- --nocapture --test-threads=1
include!("../../../tests/audit_observability.rs");
