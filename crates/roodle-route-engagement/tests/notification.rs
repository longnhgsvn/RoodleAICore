// Wrapper de cargo chay test `tests/notification.rs` (deliverable o goc repo)
// trong crate `roodle-route-engagement`:
//   ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//     ./scripts/cargo.sh test -p roodle-route-engagement --test notification \
//     -- --nocapture --test-threads=1
include!("../../../tests/notification.rs");
