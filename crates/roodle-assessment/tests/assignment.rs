// Wrapper de cargo chay test `tests/assignment.rs` (deliverable o goc repo)
// trong crate `roodle-assessment`:
//   ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//     ./scripts/cargo.sh test -p roodle-assessment --test assignment \
//     -- --nocapture --test-threads=1
include!("../../../tests/assignment.rs");
