// Wrapper de cargo chay test `tests/job_worker.rs` (deliverable o goc repo)
// trong crate `roodle-worker`:
//   ROODLE_DB_TEST_URL='postgresql:///roodle_test?host=/var/run/postgresql' \
//     ./scripts/cargo.sh test -p roodle-worker --test job_worker \
//     -- --nocapture --test-threads=1
include!("../../../tests/job_worker.rs");
