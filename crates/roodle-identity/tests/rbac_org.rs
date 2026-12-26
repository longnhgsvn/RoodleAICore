// Wrapper de cargo chay test `tests/rbac_org.rs` (deliverable o goc repo)
// trong crate `roodle-identity`:
//   ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//     ./scripts/cargo.sh test -p roodle-identity --test rbac_org -- --nocapture --test-threads=1
include!("../../../tests/rbac_org.rs");
