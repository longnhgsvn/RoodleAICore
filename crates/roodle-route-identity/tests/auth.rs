// Wrapper de cargo chay test `tests/auth.rs` (deliverable o goc repo) trong
// crate `roodle-route-identity`:
//   ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//     ./scripts/cargo.sh test -p roodle-route-identity --test auth -- --nocapture --test-threads=1
include!("../../../tests/auth.rs");
