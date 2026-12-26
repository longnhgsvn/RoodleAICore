// Wrapper de cargo chay test `tests/enrollment_api.rs` (o goc repo)
// trong crate `roodle-route-course`:
//   ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//     ./scripts/cargo.sh test -p roodle-route-course --test enrollment_api \
//     -- --nocapture --test-threads=1
include!("../../../tests/enrollment_api.rs");
