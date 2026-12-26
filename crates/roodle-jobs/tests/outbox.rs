// Wrapper de cargo chay test `tests/outbox.rs` (deliverable o goc repo)
// trong crate `roodle-jobs`:
//   ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//     ./scripts/cargo.sh test -p roodle-jobs --test outbox \
//     -- --nocapture --test-threads=1
include!("../../../tests/outbox.rs");
