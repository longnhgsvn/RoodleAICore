//! Port đồng hồ thuần để service test được mà không phụ thuộc thời gian thật.

use chrono::{DateTime, Utc};

/// Port lấy thời điểm hiện tại. Domain/app nhận `Clock` thay vì gọi `Utc::now()`
/// trực tiếp để test tất định.
pub trait Clock: Send + Sync {
    /// Thời điểm hiện tại theo UTC.
    fn now(&self) -> DateTime<Utc>;
}

/// Đồng hồ hệ thống.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// Đồng hồ cố định dùng trong test.
#[derive(Debug, Clone, Copy)]
pub struct FixedClock {
    at: DateTime<Utc>,
}

impl FixedClock {
    /// Tạo đồng hồ đứng yên tại thời điểm `at`.
    pub const fn new(at: DateTime<Utc>) -> Self {
        Self { at }
    }
}

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.at
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn fixed_clock_returns_same_instant() {
        let at = Utc.with_ymd_and_hms(2026, 12, 25, 23, 0, 0).unwrap();
        let clock = FixedClock::new(at);
        assert_eq!(clock.now(), at);
        assert_eq!(clock.now(), at);
    }

    #[test]
    fn system_clock_is_utc_now() {
        let before = Utc::now();
        let now = SystemClock.now();
        let after = Utc::now();
        assert!(before <= now && now <= after);
    }
}
