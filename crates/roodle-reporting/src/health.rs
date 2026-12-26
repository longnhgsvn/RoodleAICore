//! Health/readiness cho DB và worker (P5, order 47).
//!
//! - `/healthz` (liveness): không chạm DB, luôn 200 nếu tiến trình còn sống.
//! - `/readyz` (readiness): gọi [`check_readiness`] — DB phải trả `select 1`,
//!   worker phải có heartbeat `roodle_worker_heartbeat.heartbeat_at` trong
//!   vòng `ttl_seconds` (mặc định 60s, env `ROODLE_WORKER_HEARTBEAT_TTL_SECONDS`).
//! - Lỗi chi tiết được che secret/PII bằng `roodle_core::redact_text`, không
//!   trả chuỗi kết nối hay thông tin nội bộ nhạy cảm ra ngoài.

use std::time::{Duration, Instant};

use roodle_core::i18n::{tr, tr_fmt, Lang};
use roodle_core::redact_text;
use serde::Serialize;
use sqlx::{PgPool, Row};

/// TTL heartbeat worker mặc định (giây).
pub const DEFAULT_WORKER_HEARTBEAT_TTL_SECONDS: i64 = 60;
/// Timeout mỗi lần kiểm tra thành phần (mili giây).
pub const CHECK_TIMEOUT_MS: u64 = 2000;

/// Kết quả kiểm tra DB.
#[derive(Debug, Clone, Serialize)]
pub struct DatabaseHealth {
    pub ok: bool,
    pub latency_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Kết quả kiểm tra worker.
#[derive(Debug, Clone, Serialize)]
pub struct WorkerHealth {
    pub ok: bool,
    pub active_workers: i64,
    pub ttl_seconds: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_heartbeat_age_seconds: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Báo cáo readiness tổng hợp trả cho `/readyz`.
#[derive(Debug, Clone, Serialize)]
pub struct Readiness {
    pub ready: bool,
    pub database: DatabaseHealth,
    pub worker: WorkerHealth,
}

/// Kiểm tra DB bằng `select 1` có timeout. Không bao giờ panic.
pub async fn check_database(pool: &PgPool) -> DatabaseHealth {
    let started = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_millis(CHECK_TIMEOUT_MS),
        sqlx::query_scalar::<_, i32>("select 1").fetch_one(pool),
    )
    .await;
    let latency_ms = round_ms(started.elapsed());
    match result {
        Ok(Ok(_)) => DatabaseHealth {
            ok: true,
            latency_ms,
            detail: None,
        },
        Ok(Err(error)) => DatabaseHealth {
            ok: false,
            latency_ms,
            detail: Some(redact_text(&error.to_string())),
        },
        Err(_) => DatabaseHealth {
            ok: false,
            latency_ms,
            detail: Some(tr(Lang::En, "reporting.database_check_timeout").to_string()),
        },
    }
}

/// Kiểm tra worker còn sống dựa trên `roodle_worker_heartbeat`.
///
/// `ok = true` khi có ít nhất một worker có `heartbeat_at >= now() - ttl`.
pub async fn check_worker(pool: &PgPool, ttl_seconds: i64) -> WorkerHealth {
    let ttl_seconds = ttl_seconds.max(1);
    let result = tokio::time::timeout(
        Duration::from_millis(CHECK_TIMEOUT_MS),
        sqlx::query(
            "select \
                 count(*) filter (where heartbeat_at >= now() - make_interval(secs => $1))::bigint \
                     as active_workers, \
                 max(extract(epoch from (now() - heartbeat_at)))::double precision \
                     as max_age_seconds \
             from roodle_worker_heartbeat",
        )
        .bind(ttl_seconds as f64)
        .fetch_one(pool),
    )
    .await;

    match result {
        Ok(Ok(row)) => {
            let active_workers: i64 = row.try_get("active_workers").unwrap_or(0);
            let max_age = row
                .try_get::<Option<f64>, _>("max_age_seconds")
                .ok()
                .flatten()
                .map(|age| age.max(0.0).ceil() as i64);
            WorkerHealth {
                ok: active_workers > 0,
                active_workers,
                ttl_seconds,
                last_heartbeat_age_seconds: max_age,
                detail: if active_workers > 0 {
                    None
                } else {
                    Some(tr_fmt(
                        Lang::En,
                        "reporting.no_worker_heartbeat_within_the_last_ttl_seconds_s",
                        &[("ttl_seconds", (ttl_seconds).to_string())],
                    ))
                },
            }
        }
        Ok(Err(error)) => WorkerHealth {
            ok: false,
            active_workers: 0,
            ttl_seconds,
            last_heartbeat_age_seconds: None,
            detail: Some(redact_text(&error.to_string())),
        },
        Err(_) => WorkerHealth {
            ok: false,
            active_workers: 0,
            ttl_seconds,
            last_heartbeat_age_seconds: None,
            detail: Some(tr(Lang::En, "reporting.worker_heartbeat_check_timeout").to_string()),
        },
    }
}

/// Kiểm tra readiness tổng hợp: ready khi cả DB và worker đều sống.
pub async fn check_readiness(pool: &PgPool, ttl_seconds: i64) -> Readiness {
    let database = check_database(pool).await;
    let worker = check_worker(pool, ttl_seconds).await;
    Readiness {
        ready: database.ok && worker.ok,
        database,
        worker,
    }
}

fn round_ms(duration: Duration) -> f64 {
    (duration.as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounds_latency_to_microsecond() {
        let value = round_ms(Duration::from_micros(1234));
        assert!((value - 1.234).abs() < 1e-9);
    }
}
