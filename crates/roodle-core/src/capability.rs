//! Capability (quyền cụ thể) và Scope (phạm vi áp dụng) cho RBAC của core.
//!
//! Mã capability dùng dạng `resource.action` ổn định trong DB
//! (`roodle_role_capability.capability`) và JSON API. Không dùng chuỗi tự do
//! rải rác trong code: mọi nơi nhận `Capability`/`Scope` đã parse.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::DomainError;

/// Quyền cụ thể mà vai trò/API token có thể được cấp.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Capability {
    /// Xem thông tin tổ chức.
    OrgRead,
    /// Sửa cấu hình tổ chức.
    OrgManage,
    /// Xem người dùng.
    UserRead,
    /// Tạo/sửa/khóa người dùng.
    UserManage,
    /// Gán/thu vai trò.
    RoleManage,
    /// Xem khóa học.
    CourseRead,
    /// Tạo khóa học.
    CourseCreate,
    /// Sửa/xuất bản/lưu trữ khóa học.
    CourseUpdate,
    /// Xóa khóa học (thường chỉ ở trạng thái nháp).
    CourseDelete,
    /// Xem đăng ký học.
    EnrollmentRead,
    /// Tạo/hủy đăng ký học.
    EnrollmentManage,
    /// Xem nội dung (page, file, folder, url, book).
    ContentRead,
    /// Tạo/sửa/xóa nội dung.
    ContentManage,
    /// Xem bài tập, bài kiểm tra, ngân hàng câu hỏi.
    AssessmentRead,
    /// Tạo/sửa bài tập, bài kiểm tra, câu hỏi.
    AssessmentManage,
    /// Xem điểm.
    GradeRead,
    /// Nhập/sửa điểm, chấm bài.
    GradeManage,
    /// Xem báo cáo.
    ReportRead,
    /// Xem audit log.
    AuditRead,
    /// Quản lý outbox/webhook/job cấp tổ chức.
    IntegrationManage,
}

impl Capability {
    /// Mã ổn định `resource.action`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OrgRead => "org.read",
            Self::OrgManage => "org.manage",
            Self::UserRead => "user.read",
            Self::UserManage => "user.manage",
            Self::RoleManage => "role.manage",
            Self::CourseRead => "course.read",
            Self::CourseCreate => "course.create",
            Self::CourseUpdate => "course.update",
            Self::CourseDelete => "course.delete",
            Self::EnrollmentRead => "enrollment.read",
            Self::EnrollmentManage => "enrollment.manage",
            Self::ContentRead => "content.read",
            Self::ContentManage => "content.manage",
            Self::AssessmentRead => "assessment.read",
            Self::AssessmentManage => "assessment.manage",
            Self::GradeRead => "grade.read",
            Self::GradeManage => "grade.manage",
            Self::ReportRead => "report.read",
            Self::AuditRead => "audit.read",
            Self::IntegrationManage => "integration.manage",
        }
    }

    /// Parse mã capability; sai mã là `DomainError::InvalidValue`.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        match value.trim() {
            "org.read" => Ok(Self::OrgRead),
            "org.manage" => Ok(Self::OrgManage),
            "user.read" => Ok(Self::UserRead),
            "user.manage" => Ok(Self::UserManage),
            "role.manage" => Ok(Self::RoleManage),
            "course.read" => Ok(Self::CourseRead),
            "course.create" => Ok(Self::CourseCreate),
            "course.update" => Ok(Self::CourseUpdate),
            "course.delete" => Ok(Self::CourseDelete),
            "enrollment.read" => Ok(Self::EnrollmentRead),
            "enrollment.manage" => Ok(Self::EnrollmentManage),
            "content.read" => Ok(Self::ContentRead),
            "content.manage" => Ok(Self::ContentManage),
            "assessment.read" => Ok(Self::AssessmentRead),
            "assessment.manage" => Ok(Self::AssessmentManage),
            "grade.read" => Ok(Self::GradeRead),
            "grade.manage" => Ok(Self::GradeManage),
            "report.read" => Ok(Self::ReportRead),
            "audit.read" => Ok(Self::AuditRead),
            "integration.manage" => Ok(Self::IntegrationManage),
            other => Err(DomainError::invalid_value("capability", other)),
        }
    }

    /// Toàn bộ capability đã biết (dùng seed vai trò, kiểm tra tài liệu, test).
    pub const ALL: &'static [Capability] = &[
        Self::OrgRead,
        Self::OrgManage,
        Self::UserRead,
        Self::UserManage,
        Self::RoleManage,
        Self::CourseRead,
        Self::CourseCreate,
        Self::CourseUpdate,
        Self::CourseDelete,
        Self::EnrollmentRead,
        Self::EnrollmentManage,
        Self::ContentRead,
        Self::ContentManage,
        Self::AssessmentRead,
        Self::AssessmentManage,
        Self::GradeRead,
        Self::GradeManage,
        Self::ReportRead,
        Self::AuditRead,
        Self::IntegrationManage,
    ];
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Capability {
    type Err = DomainError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

/// Phạm vi mà một quyền được áp dụng.
///
/// - `System`: toàn hệ thống (quản trị nền tảng, job hệ thống).
/// - `Org`: cả tổ chức/tenant.
/// - `Course`: một khóa học cụ thể.
/// - `Own`: chỉ dữ liệu của chính người thực hiện.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Scope {
    /// Toàn hệ thống.
    System,
    /// Cấp tổ chức.
    Org,
    /// Cấp khóa học.
    Course,
    /// Chỉ dữ liệu của chính mình.
    Own,
}

impl Scope {
    /// Mã ổn định.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Org => "org",
            Self::Course => "course",
            Self::Own => "own",
        }
    }

    /// Parse mã scope.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        match value.trim() {
            "system" => Ok(Self::System),
            "org" => Ok(Self::Org),
            "course" => Ok(Self::Course),
            "own" => Ok(Self::Own),
            other => Err(DomainError::invalid_value("scope", other)),
        }
    }

    /// Độ rộng của phạm vi: số càng lớn càng rộng.
    pub const fn rank(self) -> u8 {
        match self {
            Self::Own => 0,
            Self::Course => 1,
            Self::Org => 2,
            Self::System => 3,
        }
    }

    /// `self` có bao trùm `other` hay không (ví dụ `Org` bao `Course`).
    pub const fn covers(self, other: Self) -> bool {
        self.rank() >= other.rank()
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Scope {
    type Err = DomainError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

/// Một cặp quyền + phạm vi (dòng cấp quyền trong RBAC hoặc scope của API token).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct Permission {
    /// Quyền được cấp.
    pub capability: Capability,
    /// Phạm vi áp dụng.
    pub scope: Scope,
}

impl Permission {
    /// Tạo cặp quyền/phạm vi.
    pub const fn new(capability: Capability, scope: Scope) -> Self {
        Self { capability, scope }
    }

    /// Quyền `self` có thỏa yêu cầu `needed` hay không (cùng capability và
    /// scope bao trùm scope của yêu cầu).
    pub fn satisfies(self, needed: Self) -> bool {
        self.capability == needed.capability && self.scope.covers(needed.scope)
    }
}

impl fmt::Display for Permission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}", self.capability.as_str(), self.scope.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_round_trip_all() {
        for capability in Capability::ALL {
            let code = capability.as_str();
            assert_eq!(Capability::parse(code).unwrap(), *capability);
            assert_eq!(code.parse::<Capability>().unwrap(), *capability);
            assert_eq!(capability.to_string(), code);
        }
        assert!(Capability::parse("course.destroy").is_err());
        assert!(Capability::parse("").is_err());
    }

    #[test]
    fn capability_serde_stable() {
        let json = serde_json::to_string(&Capability::CourseUpdate).unwrap();
        assert_eq!(json, "\"course_update\"");
        let back: Capability = serde_json::from_str("\"course_update\"").unwrap();
        assert_eq!(back, Capability::CourseUpdate);
    }

    #[test]
    fn scope_parse_and_rank() {
        for (scope, code) in [
            (Scope::System, "system"),
            (Scope::Org, "org"),
            (Scope::Course, "course"),
            (Scope::Own, "own"),
        ] {
            assert_eq!(scope.as_str(), code);
            assert_eq!(Scope::parse(code).unwrap(), scope);
            assert_eq!(
                serde_json::to_string(&scope).unwrap(),
                format!("\"{code}\"")
            );
        }
        assert!(Scope::parse("global").is_err());
        assert!(Scope::System.rank() > Scope::Org.rank());
        assert!(Scope::Own.rank() < Scope::Course.rank());
        assert!(Scope::Org.rank() > Scope::Course.rank());
    }

    #[test]
    fn scope_covers() {
        assert!(Scope::Org.covers(Scope::Course));
        assert!(Scope::Course.covers(Scope::Course));
        assert!(Scope::Course.covers(Scope::Own));
        assert!(!Scope::Course.covers(Scope::Org));
        assert!(!Scope::Own.covers(Scope::Course));
        assert!(Scope::System.covers(Scope::Org));
    }

    #[test]
    fn permission_serde_and_display() {
        let permission = Permission::new(Capability::GradeManage, Scope::Course);
        assert_eq!(permission.to_string(), "grade.manage@course");
        let json = serde_json::to_string(&permission).unwrap();
        assert_eq!(json, r#"{"capability":"grade_manage","scope":"course"}"#);
        let back: Permission = serde_json::from_str(&json).unwrap();
        assert_eq!(back, permission);
    }

    #[test]
    fn permission_satisfies_requires_same_capability_and_covering_scope() {
        let granted = Permission::new(Capability::GradeManage, Scope::Course);
        assert!(granted.satisfies(Permission::new(Capability::GradeManage, Scope::Course)));
        assert!(granted.satisfies(Permission::new(Capability::GradeManage, Scope::Own)));
        assert!(!granted.satisfies(Permission::new(Capability::GradeManage, Scope::Org)));
        assert!(!granted.satisfies(Permission::new(Capability::GradeRead, Scope::Course)));
    }
}
