//! `roodle-core-server` — HTTP server for Roodle Core LMS.
//!
//! - Clean `roodle_*` schema from `migrations_core/` (12 migrations, 54 tables).
//! - REST `/api/v1` for identity, course, assessment, engagement, and audit,
//!   plus the Askama reference UI (`/courses`, `/course/{id}`, ...), sharing
//!   the same service layer as `roodle-worker`.
//! - CLI flags: `--env-file <path>`, `--migrate-only`, `--seed-demo`,
//!   `--healthcheck`, `--help`.
//! - Environment: `DATABASE_URL` (required), `BIND_ADDR` (default
//!   `0.0.0.0:8080`), `JWT_SECRET` (required), `COOKIE_SECURE` (default 0),
//!   `AUTO_MIGRATE` (default 1), `DATABASE_MAX_CONNECTIONS` (default 20).

use std::net::SocketAddr;

use anyhow::Context;
use roodle_core::i18n::{tr, tr_fmt, Lang};
use sqlx::postgres::PgPoolOptions;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

mod openapi_en;
mod routes;
mod security;
mod seed;

const USAGE: &str = "roodle-core-server [--env-file <path>] [--migrate-only] [--seed-demo] [--healthcheck] [--help]";

/// `--healthcheck`: gọi `GET /healthz` trên 127.0.0.1:<cổng của BIND_ADDR>
/// bằng std TcpStream (không cần curl trong image). Trả 0 nếu HTTP 200.
fn healthcheck() -> i32 {
    use std::io::{Read, Write};
    use std::time::Duration;

    let bind = std::env::var("BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".to_string());
    let port: u16 = bind
        .rsplit(':')
        .next()
        .and_then(|raw| raw.trim().parse().ok())
        .unwrap_or(8080);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(3)) else {
        return 1;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    if stream
        .write_all(b"GET /healthz HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return 1;
    }
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    if response.lines().next().unwrap_or("").contains(" 200 ") {
        0
    } else {
        1
    }
}

struct CoreConfig {
    bind_addr: String,
    jwt_secret: String,
    cookie_secure: bool,
    auto_migrate: bool,
    database_max_connections: u32,
}

impl CoreConfig {
    fn from_env() -> anyhow::Result<Self> {
        let jwt_secret = std::env::var("JWT_SECRET")
            .unwrap_or_default()
            .trim()
            .to_string();
        if jwt_secret.len() < 16 {
            anyhow::bail!(
                "{}",
                tr(
                    Lang::En,
                    "server.missing_jwt_secret_minimum_16_characters_generate_with_openssl_rand_he"
                )
            );
        }
        let cookie_secure = matches!(
            std::env::var("COOKIE_SECURE")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "1" | "true" | "yes" | "on"
        );
        let auto_migrate = std::env::var("AUTO_MIGRATE")
            .map(|value| {
                !matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "no" | "off"
                )
            })
            .unwrap_or(true);
        let database_max_connections = std::env::var("DATABASE_MAX_CONNECTIONS")
            .ok()
            .and_then(|value| value.trim().parse::<u32>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(20);
        Ok(Self {
            bind_addr: std::env::var("BIND_ADDR")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "0.0.0.0:8080".to_string()),
            jwt_secret,
            cookie_secure,
            auto_migrate,
            database_max_connections,
        })
    }
}

fn database_url() -> anyhow::Result<String> {
    let url = std::env::var("DATABASE_URL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .context(tr(
            Lang::En,
            "server.missing_database_url_postgresql_connection_string",
        ))?;
    Ok(url)
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|pos| args.get(pos + 1).cloned())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "roodle_core_server=info,tower_http=warn,sqlx=warn".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{USAGE}");
        return Ok(());
    }
    if args.iter().any(|arg| arg == "--healthcheck") {
        std::process::exit(healthcheck());
    }
    if let Some(path) = arg_value(&args, "--env-file") {
        dotenvy::from_path(&path).with_context(|| {
            tr_fmt(
                Lang::En,
                "common.cannot_load_environment_variables_from_path",
                &[("path", (path).to_string())],
            )
        })?;
    }

    let config = CoreConfig::from_env()?;
    let url = database_url()?;
    let pool = PgPoolOptions::new()
        .max_connections(config.database_max_connections)
        .connect(&url)
        .await
        .context(tr(Lang::En, "server.cannot_connect_using_database_url"))?;

    let migrate_only = args.iter().any(|arg| arg == "--migrate-only");
    if config.auto_migrate || migrate_only {
        tracing::info!(
            "{}",
            tr(
                Lang::En,
                "server.running_core_roodle_migrations_migrations_core"
            )
        );
        roodle_db::migrations::run(&pool)
            .await
            .context(tr(Lang::En, "common.core_migration_failed"))?;
    }
    if migrate_only {
        println!(
            "{}",
            tr(Lang::En, "server.core_migration_complete_migrate_only")
        );
        return Ok(());
    }

    if args.iter().any(|arg| arg == "--seed-demo") {
        seed::seed_demo(&pool)
            .await
            .context(tr(Lang::En, "server.core_demo_seed_failed"))?;
        println!("{}", tr(Lang::En, "server.core_demo_seed_complete"));
        return Ok(());
    }

    let state =
        routes::CoreServerState::new(pool.clone(), &config.jwt_secret, config.cookie_secure);
    let app = routes::router(&state).layer(axum::middleware::from_fn(move |request, next| {
        security::security_headers(request, next, config.cookie_secure)
    }));

    let addr: SocketAddr = config.bind_addr.parse().with_context(|| {
        tr_fmt(
            Lang::En,
            "server.invalid_bind_addr_arg0",
            &[("arg0", (config.bind_addr).to_string())],
        )
    })?;
    tracing::info!(%addr, "{}", tr(Lang::En, "server.roodle_core_server_1_0_is_running"));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
