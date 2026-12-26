// Wrapper để cargo chạy test `tests/admin_min.rs` (deliverable ở gốc repo)
// trong crate `roodle-route-admin-min`:
//   ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//     ./scripts/cargo.sh test -p roodle-route-admin-min --test admin_min \
//     -- --nocapture --test-threads=1
include!("../../../tests/admin_min.rs");
