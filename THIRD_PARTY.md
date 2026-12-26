# Third-Party Components

Roodle Core LMS is licensed under MIT (`LICENSE`). The Rust workspace uses
third-party crates that remain under their own licenses.

## Direct dependencies

The table lists direct dependencies used by the workspace. Versions are pinned
in `Cargo.lock`; always check `Cargo.lock` for the exact resolved versions.

| Crate | License |
|---|---|
| `ammonia` | MIT OR Apache-2.0 |
| `anyhow` | MIT OR Apache-2.0 |
| `argon2` | MIT OR Apache-2.0 |
| `askama` | MIT OR Apache-2.0 |
| `axum` | MIT |
| `axum-extra` | MIT |
| `bcrypt` | MIT |
| `chrono` | MIT OR Apache-2.0 |
| `csv` | Unlicense OR MIT |
| `dotenvy` | MIT |
| `form_urlencoded` | MIT OR Apache-2.0 |
| `futures-util` | MIT OR Apache-2.0 |
| `hex` | MIT OR Apache-2.0 |
| `hmac` | MIT OR Apache-2.0 |
| `jsonwebtoken` | MIT |
| `mime_guess` | MIT |
| `pwhash` | MIT |
| `rand` | MIT OR Apache-2.0 |
| `reqwest` | MIT OR Apache-2.0 |
| `rust_decimal` | MIT |
| `serde` | MIT OR Apache-2.0 |
| `serde_json` | MIT OR Apache-2.0 |
| `sha2` | MIT OR Apache-2.0 |
| `sqlx` | MIT OR Apache-2.0 |
| `thiserror` | MIT OR Apache-2.0 |
| `time` | MIT OR Apache-2.0 |
| `tokio` | MIT |
| `tokio-util` | MIT |
| `tower` | MIT |
| `tower-http` | MIT |
| `tracing` | MIT |
| `tracing-subscriber` | MIT |
| `utoipa` | MIT OR Apache-2.0 |
| `uuid` | Apache-2.0 OR MIT |
| `zip` | MIT |

Transitive dependencies may include weak-copyleft components such as
`cssparser` and `dtoa-short` (MPL-2.0). Keep their notices when redistributing
binary artifacts.

## License checks

Run license checks before publishing a release:

```bash
cargo deny check licenses
cargo metadata --format-version 1 > /dev/null
```

If you add a dependency, update this file and confirm that its license is
compatible with MIT distribution.
