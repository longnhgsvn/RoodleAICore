//! Validate thuần cho org/user/role/cohort.
//!
//! Không dùng DB/web: mọi quy tắc phản chiếu CHECK trong
//! `migrations_core/0001_init.sql` và `0003_cohort.sql` để lỗi trả về trước
//! khi chạm transaction.

use roodle_core::i18n::{tr, tr_fmt, Lang};
use roodle_core::DomainError;

/// Độ dài mật khẩu tối thiểu khi tạo/đổi mật khẩu qua service.
pub const MIN_PASSWORD_LEN: usize = 8;
/// Độ dài mật khẩu tối đa (chặn payload lạ, Argon2 vẫn xử lý được).
pub const MAX_PASSWORD_LEN: usize = 1024;

/// Kiểm username khớp CHECK `^[A-Za-z0-9][A-Za-z0-9._-]{0,99}$`.
pub fn validate_username(raw: &str) -> Result<String, DomainError> {
    let value = raw.trim();
    let mut chars = value.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return Err(DomainError::invalid_value("username", raw)),
    }
    if value.len() > 100
        || !chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    {
        return Err(DomainError::invalid_value("username", raw));
    }
    Ok(value.to_owned())
}

/// Kiểm email và chuẩn hóa chữ thường (unique index dùng `lower(email)`).
///
/// Quy tắc: không rỗng, <= 254 ký tự, đúng một `@`, local không rỗng và chỉ
/// gồm ký tự an toàn, domain có ít nhất một dấu `.` và không rỗng.
pub fn validate_email(raw: &str) -> Result<String, DomainError> {
    let value = raw.trim();
    if value.is_empty() || value.len() > 254 {
        return Err(DomainError::invalid_value("email", raw));
    }
    if value
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control() || ch == ',' || ch == '<' || ch == '>')
    {
        return Err(DomainError::invalid_value("email", raw));
    }
    let mut parts = value.split('@');
    let local = parts.next().unwrap_or("");
    let domain = parts.next().unwrap_or("");
    if local.is_empty() || domain.is_empty() || parts.next().is_some() {
        return Err(DomainError::invalid_value("email", raw));
    }
    if local.len() > 64
        || !local
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '%' | '+' | '-'))
    {
        return Err(DomainError::invalid_value("email", raw));
    }
    if domain.starts_with('.')
        || domain.ends_with('.')
        || domain.contains("..")
        || !domain.contains('.')
        || !domain
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-'))
    {
        return Err(DomainError::invalid_value("email", raw));
    }
    Ok(value.to_ascii_lowercase())
}

/// Kiểm tên hiển thị (trim, không rỗng, <= 200 ký tự).
pub fn validate_display_name(raw: &str) -> Result<String, DomainError> {
    let value = raw.trim();
    if value.is_empty() || value.chars().count() > 200 {
        return Err(DomainError::invalid_value("display_name", raw));
    }
    Ok(value.to_owned())
}

/// Kiểm mật khẩu thô (độ dài và không toàn khoảng trắng).
pub fn validate_password(raw: &str) -> Result<&str, DomainError> {
    if raw.len() < MIN_PASSWORD_LEN || raw.len() > MAX_PASSWORD_LEN || raw.trim().is_empty() {
        return Err(DomainError::rule_violation(
            "password",
            tr_fmt(
                Lang::En,
                "identity.password_must_be_min_password_len_to_max_password_len_characters",
                &[
                    ("MIN_PASSWORD_LEN", (MIN_PASSWORD_LEN).to_string()),
                    ("MAX_PASSWORD_LEN", (MAX_PASSWORD_LEN).to_string()),
                ],
            ),
        ));
    }
    Ok(raw)
}

/// Kiểm slug tổ chức khớp CHECK `^[a-z0-9][a-z0-9_-]{0,63}$`.
pub fn validate_org_slug(raw: &str) -> Result<String, DomainError> {
    let value = raw.trim();
    let mut chars = value.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit() => {}
        _ => return Err(DomainError::invalid_value("slug", raw)),
    }
    if value.len() > 64
        || !chars
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '_' | '-'))
    {
        return Err(DomainError::invalid_value("slug", raw));
    }
    Ok(value.to_owned())
}

/// Kiểm tên tổ chức (trim, không rỗng, <= 200 ký tự).
pub fn validate_org_name(raw: &str) -> Result<String, DomainError> {
    let value = raw.trim();
    if value.is_empty() || value.chars().count() > 200 {
        return Err(DomainError::invalid_value("name", raw));
    }
    Ok(value.to_owned())
}

/// Kiểm settings tổ chức là JSON object (khớp CHECK `jsonb_typeof(settings) = 'object'`).
pub fn validate_org_settings(
    settings: &serde_json::Value,
) -> Result<serde_json::Value, DomainError> {
    if settings.is_object() {
        Ok(settings.clone())
    } else {
        Err(DomainError::invalid_value(
            "settings",
            tr(Lang::En, "common.must_be_a_json_object"),
        ))
    }
}

/// Kiểm shortname role khớp CHECK `^[a-z][a-z0-9_]{0,63}$`.
pub fn validate_role_shortname(raw: &str) -> Result<String, DomainError> {
    let value = raw.trim();
    let mut chars = value.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() => {}
        _ => return Err(DomainError::invalid_value("shortname", raw)),
    }
    if value.len() > 64
        || !chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_')
    {
        return Err(DomainError::invalid_value("shortname", raw));
    }
    Ok(value.to_owned())
}

/// Kiểm tên role (trim, không rỗng, <= 200 ký tự).
pub fn validate_role_name(raw: &str) -> Result<String, DomainError> {
    let value = raw.trim();
    if value.is_empty() || value.chars().count() > 200 {
        return Err(DomainError::invalid_value("name", raw));
    }
    Ok(value.to_owned())
}

/// Kiểm mã capability khớp CHECK `^[a-z][a-z0-9_]*\.[a-z][a-z0-9_]*$`.
///
/// Cho phép cả mã addon (không thuộc enum `Capability` core) vì DB cố ý không
/// CHECK danh sách cứng để addon mở rộng được.
pub fn validate_capability_code(raw: &str) -> Result<String, DomainError> {
    let value = raw.trim();
    let Some((resource, action)) = value.split_once('.') else {
        return Err(DomainError::invalid_value("capability", raw));
    };
    let valid_part = |part: &str| {
        let mut chars = part.chars();
        matches!(chars.next(), Some(first) if first.is_ascii_lowercase())
            && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_')
    };
    if value.len() > 128 || !valid_part(resource) || !valid_part(action) {
        return Err(DomainError::invalid_value("capability", raw));
    }
    Ok(value.to_owned())
}

/// Kiểm `scope` của `roodle_setting`, khớp CHECK
/// `^[a-z][a-z0-9_.-]{0,63}$`.
pub fn validate_setting_scope(raw: &str) -> Result<String, DomainError> {
    let value = raw.trim();
    let mut chars = value.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() => {}
        _ => return Err(DomainError::invalid_value("scope", raw)),
    }
    if value.len() > 64
        || !chars.all(|ch| {
            ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-')
        })
    {
        return Err(DomainError::invalid_value("scope", raw));
    }
    Ok(value.to_owned())
}

/// Kiểm `key` của `roodle_setting`, khớp CHECK
/// `^[a-z0-9][a-z0-9_.-]{0,127}$`.
pub fn validate_setting_key(raw: &str) -> Result<String, DomainError> {
    let value = raw.trim();
    let mut chars = value.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit() => {}
        _ => return Err(DomainError::invalid_value("key", raw)),
    }
    if value.len() > 128
        || !chars.all(|ch| {
            ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-')
        })
    {
        return Err(DomainError::invalid_value("key", raw));
    }
    Ok(value.to_owned())
}

/// Kiểm tên cohort (trim, không rỗng, <= 200 ký tự).
pub fn validate_cohort_name(raw: &str) -> Result<String, DomainError> {
    let value = raw.trim();
    if value.is_empty() || value.chars().count() > 200 {
        return Err(DomainError::invalid_value("name", raw));
    }
    Ok(value.to_owned())
}

/// Kiểm mã cohort tùy chọn: rỗng thành `None`, còn lại khớp
/// `^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`.
pub fn validate_cohort_code(raw: Option<&str>) -> Result<Option<String>, DomainError> {
    let Some(value) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let mut chars = value.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return Err(DomainError::invalid_value("code", value)),
    }
    if value.len() > 64
        || !chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    {
        return Err(DomainError::invalid_value("code", value));
    }
    Ok(Some(value.to_owned()))
}

/// Kiểm mô tả cohort tùy chọn (rỗng thành `None`, tối đa 2000 ký tự).
pub fn validate_cohort_description(raw: Option<&str>) -> Result<Option<String>, DomainError> {
    let Some(value) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    if value.chars().count() > 2000 {
        return Err(DomainError::invalid_value(
            "description",
            tr(Lang::En, "identity.more_than_2000_characters"),
        ));
    }
    Ok(Some(value.to_owned()))
}

/// Kiểm locale khớp CHECK `^[a-z]{2,3}(-[A-Za-z0-9]{2,8})?$`.
pub fn validate_locale(raw: &str) -> Result<String, DomainError> {
    let value = raw.trim();
    let (lang, region) = match value.split_once('-') {
        Some((lang, region)) => (lang, Some(region)),
        None => (value, None),
    };
    let ok_lang = (2..=3).contains(&lang.len()) && lang.chars().all(|c| c.is_ascii_lowercase());
    let ok_region = match region {
        None => true,
        Some(region) => {
            (2..=8).contains(&region.len()) && region.chars().all(|c| c.is_ascii_alphanumeric())
        }
    };
    if !ok_lang || !ok_region {
        return Err(DomainError::invalid_value("locale", raw));
    }
    Ok(value.to_owned())
}

/// Kiểm timezone (trim, 1..=64 ký tự).
pub fn validate_timezone(raw: &str) -> Result<String, DomainError> {
    let value = raw.trim();
    if value.is_empty() || value.len() > 64 {
        return Err(DomainError::invalid_value("timezone", raw));
    }
    Ok(value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn username_rules() {
        assert_eq!(validate_username("  alice.01 ").unwrap(), "alice.01");
        for bad in ["", "-alice", ".alice", "al ice", "alice!", &"a".repeat(101)] {
            assert!(validate_username(bad).is_err(), "must reject {bad:?}");
        }
    }

    #[test]
    fn email_rules_and_lowercase() {
        assert_eq!(
            validate_email(" Alice.Nguyen+1@Example.EDU.VN ").unwrap(),
            "alice.nguyen+1@example.edu.vn"
        );
        for bad in [
            "",
            "alice",
            "@example.com",
            "alice@",
            "a@b@c.com",
            "alice@localhost",
            "alice@example..com",
            "alice @example.com",
            "alice@example.com>",
        ] {
            assert!(validate_email(bad).is_err(), "must reject {bad:?}");
        }
    }

    #[test]
    fn password_length_rules() {
        assert!(validate_password("12345678").is_ok());
        assert!(validate_password("short").is_err());
        assert!(validate_password("        ").is_err());
        assert!(validate_password(&"x".repeat(MAX_PASSWORD_LEN + 1)).is_err());
    }

    #[test]
    fn org_slug_and_settings_rules() {
        assert_eq!(validate_org_slug("lab-01").unwrap(), "lab-01");
        for bad in ["", "Lab", "-lab", "lab 01", "lab.01", &"a".repeat(65)] {
            assert!(validate_org_slug(bad).is_err(), "must reject {bad:?}");
        }
        assert!(validate_org_settings(&serde_json::json!({"a": 1})).is_ok());
        assert!(validate_org_settings(&serde_json::json!([1, 2])).is_err());
        assert!(validate_org_settings(&serde_json::json!("x")).is_err());
    }

    #[test]
    fn role_shortname_and_capability_rules() {
        assert_eq!(validate_role_shortname("ta_01").unwrap(), "ta_01");
        for bad in ["", "Teacher", "1role", "role-x", &"a".repeat(65)] {
            assert!(validate_role_shortname(bad).is_err(), "must reject {bad:?}");
        }
        assert_eq!(
            validate_capability_code("course.read").unwrap(),
            "course.read"
        );
        assert_eq!(
            validate_capability_code("finance.invoice_manage").unwrap(),
            "finance.invoice_manage"
        );
        for bad in [
            "",
            "course",
            "Course.read",
            "course.",
            ".read",
            "course-read",
        ] {
            assert!(
                validate_capability_code(bad).is_err(),
                "must reject {bad:?}"
            );
        }
    }

    #[test]
    fn setting_scope_and_key_rules() {
        assert_eq!(validate_setting_scope("site").unwrap(), "site");
        assert_eq!(
            validate_setting_scope("admin.general").unwrap(),
            "admin.general"
        );
        for bad in ["", "Site", "1site", "site key", "site/x", &"a".repeat(65)] {
            assert!(validate_setting_scope(bad).is_err(), "must reject {bad:?}");
        }
        assert_eq!(validate_setting_key("site_name").unwrap(), "site_name");
        assert_eq!(validate_setting_key("feature.x-1").unwrap(), "feature.x-1");
        for bad in ["", "Site", "_key", "key name", "key/x", &"a".repeat(129)] {
            assert!(validate_setting_key(bad).is_err(), "must reject {bad:?}");
        }
    }

    #[test]
    fn cohort_locale_timezone_rules() {
        assert_eq!(validate_cohort_name(" K2026 ").unwrap(), "K2026");
        assert!(validate_cohort_name("  ").is_err());
        assert_eq!(
            validate_cohort_code(Some(" K2026.a ")).unwrap().as_deref(),
            Some("K2026.a")
        );
        assert_eq!(validate_cohort_code(Some("   ")).unwrap(), None);
        assert!(validate_cohort_code(Some("bad code")).is_err());
        assert_eq!(validate_cohort_description(Some(" ")).unwrap(), None);
        assert_eq!(validate_locale("vi").unwrap(), "vi");
        assert_eq!(validate_locale("en-US").unwrap(), "en-US");
        assert!(validate_locale("english").is_err());
        assert_eq!(
            validate_timezone(" Asia/Ho_Chi_Minh ").unwrap(),
            "Asia/Ho_Chi_Minh"
        );
        assert!(validate_timezone("").is_err());
    }
}
