# syntax=docker/dockerfile:1

FROM rust:1.93.1-bookworm AS builder

WORKDIR /src

COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates ./crates
COPY migrations_core ./migrations_core

RUN cargo build --locked --release --bin roodle-core-server --bin roodle-worker

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libssl3 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --home-dir /app --shell /usr/sbin/nologin roodle

WORKDIR /app

COPY --from=builder /src/target/release/roodle-core-server /app/roodle-core-server
COPY --from=builder /src/target/release/roodle-worker /app/roodle-worker
RUN chmod 755 /app/roodle-core-server /app/roodle-worker

USER roodle

ENV BIND_ADDR=0.0.0.0:8080 \
    COOKIE_SECURE=0 \
    AUTO_MIGRATE=1 \
    RUST_LOG=roodle_core_server=info,sqlx=warn

EXPOSE 8080

HEALTHCHECK --interval=10s --timeout=5s --start-period=20s --retries=12 \
    CMD ["/app/roodle-core-server", "--healthcheck"]

ENTRYPOINT ["/app/roodle-core-server"]
