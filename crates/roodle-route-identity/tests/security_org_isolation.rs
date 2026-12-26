// Wrapper de cargo chay `tests/security/security_org_isolation.rs`:
//   ROODLE_DB_TEST_URL='postgresql:///roodle_test_security?host=/var/run/postgresql' \
//     ./scripts/cargo.sh test -p roodle-route-identity \
//       --test security_org_isolation -- --nocapture --test-threads=1
include!("../../../tests/security/security_org_isolation.rs");
