//! Enum trạng thái nghiệp vụ dùng chung.
//!
//! Quy tắc (PHAN-TICH mục 12.3): trạng thái là enum Rust, DB lưu `TEXT` có
//! `CHECK`, JSON dùng `snake_case`. Không dùng chuỗi magic rải rác. Parse/
//! serialize ở đây là ổn định lâu dài vì nằm trong hợp đồng DB/API.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::DomainError;

macro_rules! define_status {
    (
        $(#[$doc:meta])*
        $name:ident {
            $(
                $(#[$variant_doc:meta])*
                $variant:ident => $code:literal
            ),+ $(,)?
        }
    ) => {
        $(#[$doc])*
        #[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        #[non_exhaustive]
        pub enum $name {
            $(
                $(#[$variant_doc])*
                $variant,
            )+
        }

        impl $name {
            /// Mã `snake_case` ổn định trong DB/JSON.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(
                        Self::$variant => $code,
                    )+
                }
            }

            /// Tất cả trạng thái hợp lệ.
            pub const ALL: &'static [Self] = &[
                $(Self::$variant,)+
            ];

            /// Parse mã trạng thái; giá trị lạ là `DomainError::InvalidValue`.
            pub fn parse(value: &str) -> Result<Self, DomainError> {
                match value.trim() {
                    $(
                        $code => Ok(Self::$variant),
                    )+
                    other => Err(DomainError::invalid_value(stringify!($name), other)),
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = DomainError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::parse(value)
            }
        }
    };
}

define_status!(
    /// Trạng thái khóa học (`roodle_course.status`).
    CourseStatus {
        /// Nháp, chưa hiển thị cho học viên.
        Draft => "draft",
        /// Đã xuất bản.
        Published => "published",
        /// Lưu trữ, chỉ đọc.
        Archived => "archived",
    }
);

define_status!(
    /// Trạng thái ghi danh (`roodle_enrollment.status`).
    EnrollmentStatus {
        /// Chờ duyệt/chờ thanh toán.
        Pending => "pending",
        /// Đang học.
        Active => "active",
        /// Tạm dừng.
        Suspended => "suspended",
        /// Đã hoàn thành.
        Completed => "completed",
        /// Đã rút khỏi khóa học (người học/quản trị chủ động rút).
        Withdrawn => "withdrawn",
        /// Cancelled (retained for compatibility with imported data).
        Cancelled => "cancelled",
    }
);

define_status!(
    /// Trạng thái hoạt động trong khóa học (`roodle_activity.status`).
    ActivityStatus {
        /// Nháp.
        Draft => "draft",
        /// Đang mở.
        Published => "published",
        /// Ẩn khỏi học viên nhưng giữ dữ liệu.
        Hidden => "hidden",
        /// Lưu trữ.
        Archived => "archived",
    }
);

define_status!(
    /// Trạng thái bài nộp (`roodle_submission.status`).
    SubmissionStatus {
        /// Học viên đang soạn.
        Draft => "draft",
        /// Đã nộp, chờ chấm.
        Submitted => "submitted",
        /// Đã chấm điểm.
        Graded => "graded",
        /// Trả lại cho học viên sửa.
        Returned => "returned",
    }
);

define_status!(
    /// Trạng thái lượt làm bài kiểm tra (`roodle_quiz_attempt.status`).
    AttemptStatus {
        /// Đang làm.
        InProgress => "in_progress",
        /// Đã nộp.
        Submitted => "submitted",
        /// Đã chấm.
        Graded => "graded",
        /// Bỏ dở/hết hạn.
        Abandoned => "abandoned",
    }
);

impl EnrollmentStatus {
    /// Đã kết thúc (không còn chuyển sang trạng thái khác).
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Withdrawn | Self::Cancelled)
    }
}

impl AttemptStatus {
    /// Lượt làm đã kết thúc.
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Submitted | Self::Graded | Self::Abandoned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn course_status_parse_serialize_round_trip() {
        for status in CourseStatus::ALL {
            let code = status.as_str();
            assert_eq!(CourseStatus::parse(code).unwrap(), *status);
            assert_eq!(code.parse::<CourseStatus>().unwrap(), *status);
            let json = serde_json::to_string(status).unwrap();
            assert_eq!(json, format!("\"{code}\""));
            let back: CourseStatus = serde_json::from_str(&json).unwrap();
            assert_eq!(back, *status);
        }
        assert_eq!(
            CourseStatus::parse("nope"),
            Err(DomainError::invalid_value("CourseStatus", "nope"))
        );
        assert!(serde_json::from_str::<CourseStatus>("\"nope\"").is_err());
    }

    #[test]
    fn all_status_enums_round_trip() {
        for status in EnrollmentStatus::ALL {
            assert_eq!(EnrollmentStatus::parse(status.as_str()).unwrap(), *status);
            let json = serde_json::to_string(status).unwrap();
            assert_eq!(
                serde_json::from_str::<EnrollmentStatus>(&json).unwrap(),
                *status
            );
        }
        for status in ActivityStatus::ALL {
            assert_eq!(ActivityStatus::parse(status.as_str()).unwrap(), *status);
        }
        for status in SubmissionStatus::ALL {
            assert_eq!(SubmissionStatus::parse(status.as_str()).unwrap(), *status);
        }
        for status in AttemptStatus::ALL {
            assert_eq!(AttemptStatus::parse(status.as_str()).unwrap(), *status);
        }
    }

    #[test]
    fn status_codes_are_stable_strings() {
        assert_eq!(CourseStatus::Published.as_str(), "published");
        assert_eq!(EnrollmentStatus::Pending.as_str(), "pending");
        assert_eq!(ActivityStatus::Hidden.as_str(), "hidden");
        assert_eq!(SubmissionStatus::Returned.as_str(), "returned");
        assert_eq!(AttemptStatus::InProgress.as_str(), "in_progress");
        assert_eq!(CourseStatus::Draft.to_string(), "draft");
    }

    #[test]
    fn terminal_states() {
        assert!(EnrollmentStatus::Completed.is_terminal());
        assert!(EnrollmentStatus::Withdrawn.is_terminal());
        assert!(EnrollmentStatus::Cancelled.is_terminal());
        assert!(!EnrollmentStatus::Active.is_terminal());
        assert!(AttemptStatus::Graded.is_terminal());
        assert!(!AttemptStatus::InProgress.is_terminal());
    }
}
