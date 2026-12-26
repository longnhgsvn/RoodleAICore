//! Newtype ID cho các thực thể nghiệp vụ.
//!
//! Quy tắc (PHAN-TICH mục 12.3): không truyền `i64` trần qua domain/app. Ở
//! biên HTTP/SQL mới đổi sang `i64`. Serde và `Display` dùng dạng số nguyên
//! trong suốt để tương thích JSON/route path hiện có.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::DomainError;

macro_rules! define_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        ///
        /// Giá trị hợp lệ là số nguyên dương; `FromStr`/`try_new` từ chối giá
        /// trị `<= 0`. `new`/`From<i64>` không kiểm tra để tiện cho dữ liệu đã
        /// được xác thực ở biên.
        #[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        #[repr(transparent)]
        pub struct $name(i64);

        impl $name {
            /// Tạo ID không kiểm tra giá trị (dùng cho dữ liệu nội bộ đã hợp lệ).
            #[inline]
            pub const fn new(raw: i64) -> Self {
                Self(raw)
            }

            /// Tạo ID có kiểm tra `raw > 0`.
            pub fn try_new(raw: i64) -> Result<Self, DomainError> {
                if raw > 0 {
                    Ok(Self(raw))
                } else {
                    Err(DomainError::invalid_value(stringify!($name), raw.to_string()))
                }
            }

            /// Giá trị số nguyên thô để truyền sang SQL/JSON.
            #[inline]
            pub const fn get(self) -> i64 {
                self.0
            }
        }

        impl From<i64> for $name {
            #[inline]
            fn from(raw: i64) -> Self {
                Self(raw)
            }
        }

        impl From<$name> for i64 {
            #[inline]
            fn from(id: $name) -> i64 {
                id.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }

        impl FromStr for $name {
            type Err = DomainError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                let trimmed = value.trim();
                let raw: i64 = trimmed
                    .parse()
                    .map_err(|_| DomainError::invalid_value(stringify!($name), value))?;
                Self::try_new(raw)
            }
        }
    };
}

define_id!(
    /// Định danh tổ chức/tenant (`roodle_org.id`).
    OrgId
);
define_id!(
    /// Định danh người dùng (`roodle_user.id`).
    UserId
);
define_id!(
    /// Định danh khóa học (`roodle_course.id`).
    CourseId
);
define_id!(
    /// Định danh danh mục khóa học (`roodle_category.id`).
    CategoryId
);
define_id!(
    /// Định danh một hoạt động trong khóa học (`roodle_activity.id`).
    ActivityId
);
define_id!(
    /// Định danh bài nộp (`roodle_submission.id`).
    SubmissionId
);
define_id!(
    /// Định danh câu hỏi trong ngân hàng câu hỏi (`roodle_question.id`).
    QuestionId
);
define_id!(
    /// Định danh lượt làm bài quiz (`roodle_quiz_attempt.id`).
    AttemptId
);
define_id!(
    /// Định danh tệp trong kho (`roodle_file.id`).
    FileId
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn try_new_rejects_non_positive() {
        assert!(OrgId::try_new(1).is_ok());
        assert!(matches!(
            OrgId::try_new(0),
            Err(DomainError::InvalidValue { field: "OrgId", .. })
        ));
        assert!(UserId::try_new(-5).is_err());
    }

    #[test]
    fn round_trip_display_and_parse() {
        let id = CourseId::from(42);
        assert_eq!(id.to_string(), "42");
        assert_eq!("42".parse::<CourseId>().unwrap(), id);
        assert_eq!(" 42 ".parse::<CourseId>().unwrap(), id);
        assert!("abc".parse::<CourseId>().is_err());
        assert!("0".parse::<CourseId>().is_err());
    }

    #[test]
    fn ids_are_distinct_types() {
        let user = UserId::new(7);
        let org = OrgId::new(7);
        assert_eq!(user.get(), org.get());
        assert_eq!(i64::from(user), 7);
    }
}
