// Wrapper de cargo chay test `tests/identity_api.rs` (deliverable o goc repo)
// trong crate `roodle-route-identity`:
//   ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//     ./scripts/cargo.sh test -p roodle-route-identity --test identity_api \
//     -- --nocapture --test-threads=1
include!("../../../tests/identity_api.rs");
