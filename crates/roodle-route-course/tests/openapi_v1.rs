// Wrapper de cargo chay test `tests/openapi_v1.rs` (deliverable o goc repo)
// trong crate `roodle-route-course`:
//   ./scripts/cargo.sh test -p roodle-route-course --test openapi_v1 \
//     -- --nocapture --test-threads=1
include!("../../../tests/openapi_v1.rs");
