// Wrapper de cargo chay test `tests/assessment_api_views.rs` (deliverable o
// goc repo) trong crate `roodle-route-assessment`:
//   ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//     ./scripts/cargo.sh test -p roodle-route-assessment --test assessment_api_views \
//     -- --nocapture --test-threads=1
include!("../../../tests/assessment_api_views.rs");
