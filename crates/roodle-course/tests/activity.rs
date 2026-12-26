// Wrapper de cargo chay test `tests/activity.rs` (deliverable o goc repo)
// trong crate `roodle-course`:
//   ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//     ./scripts/cargo.sh test -p roodle-course --test activity \
//     -- --nocapture --test-threads=1
include!("../../../tests/activity.rs");
