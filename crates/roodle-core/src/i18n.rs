//! Lớp i18n tối thiểu cho core LMS MIT.
//!
//! - Tiếng Anh là ngôn ngữ mặc định (`Lang::En`).
//! - Tiếng Việt là ngôn ngữ thứ hai (`Lang::Vi`).
//! - Chuỗi thông báo/trạng thái nằm trong `locales/core_en.json` và
//!   `locales/core_vi.json`; mã nguồn dùng khóa (`tr(lang, key)`), không hard-code.
//! - Thiếu khóa ở `vi` sẽ fallback sang `en`, rồi tới chính khóa.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Ngôn ngữ giao diện/thông báo. Mặc định tiếng Anh.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    #[default]
    En,
    Vi,
}

/// Cookie name storing the visitor's language preference.
pub const LANG_COOKIE: &str = "roodle_lang";

/// Tên tham số query để chọn ngôn ngữ cho một request (`?lang=vi`).
pub const LANG_QUERY: &str = "lang";

impl Lang {
    pub fn code(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::Vi => "vi",
        }
    }

    pub fn from_code(raw: &str) -> Lang {
        match raw.trim().to_ascii_lowercase().as_str() {
            "vi" | "vi-vn" => Lang::Vi,
            _ => Lang::En,
        }
    }

    pub fn from_opt(raw: Option<&str>) -> Lang {
        raw.map(Lang::from_code).unwrap_or_default()
    }

    /// Phân tích mã ngôn ngữ tường minh; trả `None` nếu không phải `en`/`vi`.
    /// Khác `from_code`, hàm này không mặc định về `En`, dùng cho resolver.
    pub fn parse(raw: &str) -> Option<Lang> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "en" | "en-us" | "en-gb" => Some(Lang::En),
            "vi" | "vi-vn" => Some(Lang::Vi),
            _ => None,
        }
    }
}

/// Chuẩn hóa ngôn ngữ của một request theo thứ tự ưu tiên:
/// 1. Query `?lang=` (tường minh trên request).
/// 2. Cookie `roodle_lang` (lựa chọn của khách).
/// 3. `user_locale` (cột `roodle_user.locale`).
/// 4. Mặc định `Lang::En` (tiếng Anh).
///
/// Tiếng Việt chỉ được dùng khi một trong các nguồn trên chọn `vi`; giá trị
/// không nhận dạng được bị bỏ qua để rơi xuống nguồn kế tiếp.
pub fn resolve_lang(query: Option<&str>, cookie: Option<&str>, user_locale: Option<&str>) -> Lang {
    query
        .and_then(Lang::parse)
        .or_else(|| cookie.and_then(Lang::parse))
        .or_else(|| user_locale.and_then(Lang::parse))
        .unwrap_or_default()
}

/// Lấy giá trị `lang` từ chuỗi query thô (không cần crate URL).
pub fn lang_from_query_string(query: &str) -> Option<&str> {
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        if key == LANG_QUERY {
            return Some(value);
        }
    }
    None
}

const EN_JSON: &str = include_str!("../locales/core_en.json");
const VI_JSON: &str = include_str!("../locales/core_vi.json");

type Dict = HashMap<String, String>;

fn parse_json(source: &str) -> Dict {
    let Ok(value) = serde_json::from_str::<Value>(source) else {
        return HashMap::new();
    };
    let Some(object) = value.as_object() else {
        return HashMap::new();
    };
    object
        .iter()
        .filter_map(|(key, value)| value.as_str().map(|text| (key.clone(), text.to_string())))
        .collect()
}

fn dict(lang: Lang) -> &'static Dict {
    static EN: OnceLock<Dict> = OnceLock::new();
    static VI: OnceLock<Dict> = OnceLock::new();
    match lang {
        Lang::En => EN.get_or_init(|| parse_json(EN_JSON)),
        Lang::Vi => VI.get_or_init(|| parse_json(VI_JSON)),
    }
}

/// Chọn chuỗi theo ngôn ngữ; tiếng Anh là mặc định, tiếng Việt là thứ hai.
pub fn pick(lang: Lang, en: &str, vi: &str) -> String {
    match lang {
        Lang::En => en.to_string(),
        Lang::Vi => vi.to_string(),
    }
}

/// Dịch khóa theo ngôn ngữ, fallback `vi` -> `en` -> key.
pub fn tr(lang: Lang, key: &str) -> String {
    if let Some(value) = dict(lang).get(key) {
        return value.clone();
    }
    if let Some(value) = dict(Lang::En).get(key) {
        return value.clone();
    }
    key.to_string()
}

/// Dịch khóa có placeholder dạng `{name}`, thay lần lượt theo cặp name/value.
pub fn tr_args(lang: Lang, key: &str, args: &[(&str, &str)]) -> String {
    let mut text = tr(lang, key);
    for (name, value) in args {
        text = text.replace(&format!("{{{name}}}"), value);
    }
    text
}

/// Dịch khóa có placeholder dạng `{name}` với các giá trị đã chuỗi hoá.
pub fn tr_fmt(lang: Lang, key: &str, args: &[(&str, String)]) -> String {
    let mut text = tr(lang, key);
    for (name, value) in args {
        text = text.replace(&format!("{{{name}}}"), value);
    }
    text
}

/// Khóa tiêu đề lỗi chuẩn (`error.*`) cho mã lỗi ổn định của `AppError`.
pub fn error_title_key(code: &str) -> Option<&'static str> {
    match code {
        "unauthenticated" | "unauthorized" => Some("error.unauthenticated"),
        "forbidden" => Some("error.forbidden"),
        "not_found" => Some("error.not_found"),
        "conflict" | "data_conflict" => Some("error.data_conflict"),
        "bad_request" => Some("error.invalid_request"),
        "unprocessable" => Some("error.invalid_data"),
        "invalid_value" => Some("error.invalid_value"),
        "rule_violation" => Some("error.business_rule_violation"),
        "invalid_transition" => Some("error.invalid_state_transition"),
        "currency_mismatch" => Some("error.currency_mismatch"),
        "money_overflow" => Some("error.money_overflow"),
        "payload_too_large" => Some("error.payload_too_large"),
        "unsupported_media_type" => Some("error.unsupported_media_type"),
        "too_many_requests" => Some("error.too_many_requests"),
        "internal_error"
        | "infra_database"
        | "infra_io"
        | "infra_timeout"
        | "infra_serialization"
        | "infra_external"
        | "infra_unavailable"
        | "infra_config"
        | "infra_other"
        | "timeout"
        | "unavailable" => Some("error.system"),
        _ => None,
    }
}

/// Tiêu đề lỗi theo ngôn ngữ cho một mã lỗi `AppError`; không rõ mã thì dùng
/// `error.system` (an toàn, không lộ chi tiết).
pub fn error_title(lang: Lang, code: &str) -> String {
    match error_title_key(code) {
        Some(key) => tr(lang, key),
        None => tr(lang, "error.system"),
    }
}

/// Bảng đảo `giá trị tiếng Anh -> khóa` dựng một lần.
fn reverse_en() -> &'static HashMap<String, String> {
    static REVERSE: OnceLock<HashMap<String, String>> = OnceLock::new();
    REVERSE.get_or_init(|| {
        let mut map = HashMap::new();
        for (key, value) in dict(Lang::En) {
            map.entry(value.clone()).or_insert_with(|| key.clone());
        }
        map
    })
}

/// Tách mẫu có placeholder `{name}` thành các đoạn văn bản và tên placeholder.
fn template_parts(template: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        if let Some(close_rel) = rest[open..].find('}') {
            let close = open + close_rel;
            parts.push(rest[..open].to_string());
            parts.push(rest[open + 1..close].to_string());
            rest = &rest[close + 1..];
        } else {
            break;
        }
    }
    parts.push(rest.to_string());
    parts
}

/// Thử dịch một chuỗi tiếng Anh đã sinh từ locale (`tr`/`tr_fmt`) sang ngôn
/// ngữ đích. Khớp chính xác trước, sau đó khớp mẫu placeholder. Trả nguyên
/// chuỗi nếu không tìm thấy (fallback en -> key).
pub fn translate_message(lang: Lang, text: &str) -> String {
    if lang == Lang::En || text.is_empty() {
        return text.to_string();
    }
    if let Some(key) = reverse_en().get(text) {
        if let Some(value) = dict(lang).get(key) {
            return value.clone();
        }
    }
    // Khớp mẫu: ưu tiên mẫu có nhiều ký tự cố định nhất.
    let mut best: Option<(usize, String)> = None;
    for (en_value, key) in reverse_en() {
        if !en_value.contains('{') {
            continue;
        }
        let Some(target) = dict(lang).get(key) else {
            continue;
        };
        let parts = template_parts(en_value);
        if parts.len() < 3 {
            continue;
        }
        let Some(captures) = match_template(&parts, text) else {
            continue;
        };
        let target_parts = template_parts(target);
        if target_parts.len() != parts.len() {
            continue;
        }
        let mut rendered = target_parts[0].clone();
        for (index, name) in parts.iter().skip(1).step_by(2).enumerate() {
            let value = captures
                .iter()
                .find(|(capture_name, _)| capture_name == name)
                .map(|(_, value)| value.as_str())
                .unwrap_or("");
            rendered.push_str(value);
            if let Some(literal) = target_parts.get(index * 2 + 2) {
                rendered.push_str(literal);
            }
        }
        let score = en_value.chars().filter(|c| *c != '{' && *c != '}').count();
        if best
            .as_ref()
            .is_none_or(|(best_score, _)| score > *best_score)
        {
            best = Some((score, rendered));
        }
    }
    best.map(|(_, value)| value)
        .unwrap_or_else(|| text.to_string())
}

/// Khớp chuỗi với mẫu `[literal, name, literal, name, ..., literal]`.
fn match_template(parts: &[String], text: &str) -> Option<Vec<(String, String)>> {
    let mut remaining = text;
    let first = &parts[0];
    if !first.is_empty() {
        remaining = remaining.strip_prefix(first.as_str())?;
    }
    let mut captures = Vec::new();
    let mut index = 1;
    while index + 1 < parts.len() {
        let name = parts[index].clone();
        let next_literal = &parts[index + 1];
        if next_literal.is_empty() {
            captures.push((name, remaining.to_string()));
            remaining = "";
        } else {
            let position = remaining.find(next_literal.as_str())?;
            captures.push((name, remaining[..position].to_string()));
            remaining = &remaining[position + next_literal.len()..];
        }
        index += 2;
    }
    if remaining.is_empty() {
        Some(captures)
    } else {
        None
    }
}

/// Danh sách ngôn ngữ hỗ trợ: tiếng Anh mặc định, tiếng Việt thứ hai.
/// Nhãn hiển thị theo ngôn ngữ nằm ở khóa locale `lang.en` / `lang.vi`;
/// hằng này giữ nhãn tiếng Anh để dùng tĩnh (không hard-code tiếng Việt).
pub const SUPPORTED: &[(&str, &str)] = &[("en", "English"), ("vi", "Vietnamese")];

/// Khóa locale đã có trong cả hai ngôn ngữ hay chưa (dùng cho test/CI).
pub fn has_key(lang: Lang, key: &str) -> bool {
    dict(lang).contains_key(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_english_and_vi_is_second() {
        assert_eq!(Lang::default(), Lang::En);
        assert_eq!(Lang::from_opt(None), Lang::En);
        assert_eq!(Lang::from_code("vi"), Lang::Vi);
        assert_eq!(SUPPORTED[0].0, "en");
        assert_eq!(SUPPORTED[1].0, "vi");
    }

    #[test]
    fn tr_falls_back_to_key_and_pick_uses_lang() {
        assert_eq!(tr(Lang::En, "missing.key"), "missing.key");
        assert_eq!(pick(Lang::En, "Hello", "Hello (vi label)"), "Hello");
        assert_eq!(
            pick(Lang::Vi, "Hello", "Hello (vi label)"),
            "Hello (vi label)"
        );
    }

    #[test]
    fn tr_fmt_replaces_named_placeholders() {
        assert_eq!(
            tr_fmt(
                Lang::En,
                "assessment.at_most_max_len_characters",
                &[("max_len", "200".to_string())]
            ),
            "at most 200 characters"
        );
        let vi = tr_fmt(
            Lang::Vi,
            "assessment.at_most_max_len_characters",
            &[("max_len", "200".to_string())],
        );
        assert!(
            vi.contains("200"),
            "vi placeholder must be substituted: {vi}"
        );
        assert!(!vi.contains("{max_len}"));
    }

    #[test]
    fn en_and_vi_locales_have_same_keys() {
        let en: std::collections::BTreeSet<String> = dict(Lang::En).keys().cloned().collect();
        let vi: std::collections::BTreeSet<String> = dict(Lang::Vi).keys().cloned().collect();
        assert_eq!(en, vi, "core_en.json and core_vi.json must keep key parity");
        assert!(has_key(Lang::En, "common.must_not_be_empty"));
        assert!(has_key(Lang::Vi, "common.must_not_be_empty"));
        assert_eq!(
            tr(Lang::En, "common.must_not_be_empty"),
            "must not be empty"
        );
        let vi_value = tr(Lang::Vi, "common.must_not_be_empty");
        assert!(!vi_value.is_empty());
        assert_ne!(vi_value, tr(Lang::En, "common.must_not_be_empty"));
        assert_eq!(tr(Lang::En, "lang.vi"), "Vietnamese");
    }

    #[test]
    fn resolve_lang_defaults_english_and_vi_only_when_chosen() {
        assert_eq!(resolve_lang(None, None, None), Lang::En);
        assert_eq!(resolve_lang(Some("en"), Some("vi"), Some("vi")), Lang::En);
        assert_eq!(resolve_lang(Some("vi"), None, None), Lang::Vi);
        assert_eq!(resolve_lang(None, Some("vi"), None), Lang::Vi);
        assert_eq!(resolve_lang(None, None, Some("vi-VN")), Lang::Vi);
        assert_eq!(resolve_lang(Some("fr"), Some("vi"), None), Lang::Vi);
        assert_eq!(resolve_lang(Some("fr"), Some("de"), None), Lang::En);
        assert_eq!(resolve_lang(Some("vi"), Some("en"), Some("en")), Lang::Vi);
        assert_eq!(lang_from_query_string("a=1&lang=vi&b=2"), Some("vi"));
        assert_eq!(lang_from_query_string("a=1"), None);
    }

    #[test]
    fn translate_message_maps_english_locale_values_and_templates() {
        assert_eq!(
            translate_message(Lang::Vi, "must not be empty"),
            tr(Lang::Vi, "common.must_not_be_empty")
        );
        let en = tr_fmt(Lang::En, "openapi.page_size_1_100_default_20", &[]);
        assert_eq!(en, "Page size (1..=100, default 20)");
        let vi = translate_message(Lang::Vi, &en);
        assert_eq!(vi, tr(Lang::Vi, "openapi.page_size_1_100_default_20"));
        assert_eq!(
            translate_message(Lang::En, "must not be empty"),
            "must not be empty"
        );
        assert_eq!(
            translate_message(Lang::Vi, "unmapped text"),
            "unmapped text"
        );
        assert_eq!(
            translate_message(Lang::Vi, "API token lacks scope course.create"),
            format!(
                "{} course.create",
                tr(Lang::Vi, "common.api_token_lacks_scope_arg0").trim_end_matches(" {arg0}")
            )
        );
    }

    #[test]
    fn error_title_is_localized_with_fallback() {
        assert_eq!(error_title(Lang::En, "not_found"), "Not found");
        assert_eq!(
            error_title(Lang::Vi, "not_found"),
            tr(Lang::Vi, "error.not_found")
        );
        assert_eq!(
            error_title(Lang::Vi, "internal_error"),
            tr(Lang::Vi, "error.system")
        );
        assert_eq!(
            error_title(Lang::Vi, "unknown_code"),
            tr(Lang::Vi, "error.system")
        );
    }
}
