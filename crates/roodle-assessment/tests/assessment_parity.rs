// Wrapper de cargo chay test `tests/assessment_parity.rs` (deliverable o goc repo)
// trong crate `roodle-assessment`:
//   ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//     ./scripts/cargo.sh test -p roodle-assessment --test assessment_parity \
//     -- --nocapture --test-threads=1
include!("../../../tests/assessment_parity.rs");
