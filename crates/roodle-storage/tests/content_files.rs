// Wrapper de cargo chay test `tests/content_files.rs` (deliverable o goc repo)
// trong crate `roodle-storage`:
//   ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//     ./scripts/cargo.sh test -p roodle-storage --test content_files \
//     -- --nocapture --test-threads=1
include!("../../../tests/content_files.rs");
