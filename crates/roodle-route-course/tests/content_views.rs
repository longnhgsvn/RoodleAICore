// Wrapper de cargo chay test `tests/content_views.rs` (deliverable o goc repo)
// trong crate `roodle-route-course`:
//   ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//     ./scripts/cargo.sh test -p roodle-route-course --test content_views \
//     -- --nocapture --test-threads=1
include!("../../../tests/content_views.rs");
