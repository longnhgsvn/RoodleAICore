//! Registry metrics Prometheus trong bộ nhớ (P5, order 47).
//!
//! Phạm vi cơ bản: counter, gauge, histogram với nhãn; render định dạng text
//! Prometheus 0.0.4. Không kéo dependency mạng/monitoring nào; endpoint
//! `/metrics` ở `roodle-server` đọc registry này.
//!
//! Thiết kế nhẹ: khóa `BTreeMap` dưới `Mutex`, nhãn sắp xếp theo tên để thứ tự
//! render ổn định. Số metric/nhãn nhỏ (method/route/status) nên chi phí khóa
//! không đáng kể; route được rút gọn về mẫu (không dùng path thô có id) để
//! tránh nổ cardinality.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

/// Bucket mặc định cho histogram thời gian HTTP (giây).
pub const DEFAULT_HISTOGRAM_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// Loại metric.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricKind {
    Counter,
    Gauge,
    Histogram,
}

impl MetricKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Counter => "counter",
            Self::Gauge => "gauge",
            Self::Histogram => "histogram",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct MetricKey {
    name: String,
    labels: Vec<(String, String)>,
}

impl MetricKey {
    fn new(name: &str, labels: &[(&str, &str)]) -> Self {
        let mut normalized: Vec<(String, String)> = labels
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        normalized.sort();
        Self {
            name: name.to_string(),
            labels: normalized,
        }
    }
}

#[derive(Debug, Clone)]
struct HistogramData {
    buckets: Vec<u64>,
    sum: f64,
    count: u64,
}

impl HistogramData {
    fn new(bucket_count: usize) -> Self {
        Self {
            buckets: vec![0; bucket_count],
            sum: 0.0,
            count: 0,
        }
    }
}

#[derive(Debug, Default)]
struct Inner {
    kinds: BTreeMap<String, (MetricKind, Option<String>)>,
    counter_values: BTreeMap<MetricKey, f64>,
    gauge_values: BTreeMap<MetricKey, f64>,
    histogram_values: BTreeMap<MetricKey, HistogramData>,
}

/// Registry metrics dùng chung (clone rẻ, an toàn đa luồng).
#[derive(Clone, Default)]
pub struct Metrics {
    inner: Arc<Mutex<Inner>>,
}

/// Bí danh tương thích.
pub type Registry = Metrics;

impl Metrics {
    pub fn new() -> Self {
        Self::default()
    }

    /// Khai báo tên/loại/help cho metric (tùy chọn, gọi một lần lúc khởi động).
    pub fn describe(&self, name: &str, kind: MetricKind, help: impl Into<String>) {
        let mut inner = self.lock();
        inner
            .kinds
            .insert(name.to_string(), (kind, Some(help.into())));
    }

    /// Cộng thêm vào counter (mặc định delta = 1.0).
    pub fn inc_counter(&self, name: &str, labels: &[(&str, &str)], delta: f64) {
        let mut inner = self.lock();
        inner
            .kinds
            .entry(name.to_string())
            .or_insert((MetricKind::Counter, None));
        *inner
            .counter_values
            .entry(MetricKey::new(name, labels))
            .or_insert(0.0) += delta;
    }

    /// Đặt giá trị gauge.
    pub fn set_gauge(&self, name: &str, labels: &[(&str, &str)], value: f64) {
        let mut inner = self.lock();
        inner
            .kinds
            .entry(name.to_string())
            .or_insert((MetricKind::Gauge, None));
        inner
            .gauge_values
            .insert(MetricKey::new(name, labels), value);
    }

    /// Ghi một quan sát histogram theo bucket mặc định.
    pub fn observe_histogram(&self, name: &str, labels: &[(&str, &str)], value: f64) {
        self.observe_histogram_with_buckets(name, labels, value, DEFAULT_HISTOGRAM_BUCKETS);
    }

    /// Ghi một quan sát histogram với bucket tùy chọn.
    pub fn observe_histogram_with_buckets(
        &self,
        name: &str,
        labels: &[(&str, &str)],
        value: f64,
        buckets: &[f64],
    ) {
        let mut inner = self.lock();
        inner
            .kinds
            .entry(name.to_string())
            .or_insert((MetricKind::Histogram, None));
        let key = MetricKey::new(name, labels);
        let data = inner
            .histogram_values
            .entry(key)
            .or_insert_with(|| HistogramData::new(buckets.len()));
        if data.buckets.len() != buckets.len() {
            data.buckets.resize(buckets.len(), 0);
        }
        for (index, bound) in buckets.iter().enumerate() {
            if value <= *bound {
                data.buckets[index] += 1;
            }
        }
        data.sum += value;
        data.count += 1;
    }

    /// Giá trị counter hiện tại (dùng cho test/kiểm tra nhanh).
    pub fn counter_value(&self, name: &str, labels: &[(&str, &str)]) -> Option<f64> {
        self.lock()
            .counter_values
            .get(&MetricKey::new(name, labels))
            .copied()
    }

    /// Render toàn bộ registry theo định dạng text Prometheus 0.0.4.
    pub fn render(&self) -> String {
        let inner = self.lock();
        let mut out = String::new();

        // Tên metric theo thứ tự: mọi tên đã xuất hiện ở bất kỳ loại nào.
        let mut names: Vec<String> = inner
            .kinds
            .keys()
            .chain(inner.counter_values.keys().map(|k| &k.name))
            .chain(inner.gauge_values.keys().map(|k| &k.name))
            .chain(inner.histogram_values.keys().map(|k| &k.name))
            .cloned()
            .collect();
        names.sort();
        names.dedup();

        for name in names {
            let kind = inner
                .kinds
                .get(&name)
                .map(|(kind, _)| *kind)
                .unwrap_or(MetricKind::Gauge);
            if let Some((_, Some(help))) = inner.kinds.get(&name) {
                let _ = writeln!(out, "# HELP {name} {}", escape_help(help));
            }
            let _ = writeln!(out, "# TYPE {name} {}", kind.as_str());
            write_metric(&mut out, &inner, &name, kind);
        }
        out
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

fn write_metric(out: &mut String, inner: &Inner, name: &str, kind: MetricKind) {
    match kind {
        MetricKind::Counter => {
            for (key, value) in &inner.counter_values {
                if key.name == name {
                    let _ = writeln!(
                        out,
                        "{name}{} {}",
                        format_labels(&key.labels, None),
                        format_value(*value)
                    );
                }
            }
        }
        MetricKind::Gauge => {
            for (key, value) in &inner.gauge_values {
                if key.name == name {
                    let _ = writeln!(
                        out,
                        "{name}{} {}",
                        format_labels(&key.labels, None),
                        format_value(*value)
                    );
                }
            }
        }
        MetricKind::Histogram => {
            for (key, data) in &inner.histogram_values {
                if key.name != name {
                    continue;
                }
                let bounds = DEFAULT_HISTOGRAM_BUCKETS;
                for (index, bound) in bounds.iter().enumerate() {
                    let count = data.buckets.get(index).copied().unwrap_or(0);
                    let _ = writeln!(
                        out,
                        "{name}_bucket{} {}",
                        format_labels(&key.labels, Some(&format_bound(*bound))),
                        count
                    );
                }
                let _ = writeln!(
                    out,
                    "{name}_bucket{} {}",
                    format_labels(&key.labels, Some("+Inf")),
                    data.count
                );
                let _ = writeln!(
                    out,
                    "{name}_sum{} {}",
                    format_labels(&key.labels, None),
                    format_value(data.sum)
                );
                let _ = writeln!(
                    out,
                    "{name}_count{} {}",
                    format_labels(&key.labels, None),
                    data.count
                );
            }
        }
    }
}

fn format_value(value: f64) -> String {
    if value.is_finite() {
        if value.fract() == 0.0 {
            format!("{value:.0}")
        } else {
            format!("{value}")
        }
    } else if value.is_nan() {
        "NaN".to_string()
    } else if value.is_sign_positive() {
        "+Inf".to_string()
    } else {
        "-Inf".to_string()
    }
}

fn format_bound(bound: f64) -> String {
    if bound.fract() == 0.0 {
        format!("{bound:.1}")
    } else {
        format!("{bound}")
    }
}

fn format_labels(labels: &[(String, String)], le: Option<&str>) -> String {
    if labels.is_empty() && le.is_none() {
        return String::new();
    }
    let mut parts: Vec<String> = labels
        .iter()
        .map(|(key, value)| format!("{key}=\"{}\"", escape_label(value)))
        .collect();
    if let Some(le) = le {
        parts.push(format!("le=\"{le}\""));
    }
    format!("{{{}}}", parts.join(","))
}

fn escape_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('"', "\\\"")
}

fn escape_help(value: &str) -> String {
    value.replace('\\', "\\\\").replace('\n', "\\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_counter_gauge_histogram_in_prometheus_format() {
        let metrics = Metrics::new();
        metrics.describe(
            "roodle_http_requests_total",
            MetricKind::Counter,
            "Total HTTP requests",
        );
        metrics.inc_counter(
            "roodle_http_requests_total",
            &[("method", "GET"), ("route", "/healthz"), ("status", "200")],
            1.0,
        );
        metrics.inc_counter(
            "roodle_http_requests_total",
            &[("method", "GET"), ("route", "/healthz"), ("status", "200")],
            2.0,
        );
        metrics.set_gauge("roodle_worker_up", &[], 1.0);
        metrics.observe_histogram(
            "roodle_http_request_duration_seconds",
            &[("route", "/healthz")],
            0.02,
        );
        metrics.observe_histogram(
            "roodle_http_request_duration_seconds",
            &[("route", "/healthz")],
            2.0,
        );

        let text = metrics.render();
        assert!(text.contains("# HELP roodle_http_requests_total Total HTTP requests"));
        assert!(text.contains("# TYPE roodle_http_requests_total counter"));
        assert!(text.contains(
            "roodle_http_requests_total{method=\"GET\",route=\"/healthz\",status=\"200\"} 3"
        ));
        assert!(text.contains("# TYPE roodle_worker_up gauge"));
        assert!(text.contains("roodle_worker_up 1"));
        assert!(text.contains("# TYPE roodle_http_request_duration_seconds histogram"));
        assert!(text.contains(
            "roodle_http_request_duration_seconds_bucket{route=\"/healthz\",le=\"0.005\"} 0"
        ));
        // 0.02 <= 0.025, 2.0 <= 2.5 -> bucket 0.025 có 1; bucket +Inf có 2.
        assert!(text.contains(
            "roodle_http_request_duration_seconds_bucket{route=\"/healthz\",le=\"0.025\"} 1"
        ));
        assert!(text.contains(
            "roodle_http_request_duration_seconds_bucket{route=\"/healthz\",le=\"+Inf\"} 2"
        ));
        assert!(text.contains("roodle_http_request_duration_seconds_count{route=\"/healthz\"} 2"));
        assert_eq!(
            metrics.counter_value(
                "roodle_http_requests_total",
                &[("method", "GET"), ("route", "/healthz"), ("status", "200")]
            ),
            Some(3.0)
        );
    }

    #[test]
    fn labels_are_escaped_and_sorted() {
        let metrics = Metrics::new();
        metrics.inc_counter("demo_total", &[("z", "a\"b\\c"), ("a", "1")], 1.0);
        let text = metrics.render();
        assert!(
            text.contains("demo_total{a=\"1\",z=\"a\\\"b\\\\c\"} 1"),
            "{text}"
        );
    }
}
