//! Che secret/PII khi ghi log, span va audit (kernel thuần, không phụ thuộc
//! crate ngoài nào ngoài `serde_json`).
//!
//! Nguyên tắc: log không được chứa mật khẩu, token, cookie, API key, JWT,
//! chuỗi kết nối có mật khẩu, email hay số điện thoại đầy đủ. Module này cung
//! cấp hàm che văn bản tự do, query string và JSON object (đệ quy theo tên
//! khóa), dùng chung cho `slow_log`, middleware request và `roodle-reporting`.

use serde_json::{Map, Value};

/// Chữ thay thế cho giá trị bị che.
pub const REDACTED: &str = "[REDACTED]";

/// Tên khóa nhạy cảm (so sau khi bỏ `_`, `-`, khoảng trắng và hạ chữ thường).
const SENSITIVE_KEY_PARTS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "apikey",
    "authorization",
    "cookie",
    "csrf",
    "session",
    "jwt",
    "bearer",
    "privatekey",
    "credential",
    "connectionstring",
    "databaseurl",
    "dsn",
];

/// Kiểm tra tên khóa có nhạy cảm không.
pub fn is_sensitive_key(key: &str) -> bool {
    let normalized: String = key
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    SENSITIVE_KEY_PARTS
        .iter()
        .any(|part| normalized.contains(part))
}

/// Che giá trị văn bản tự do: JWT, Bearer token, `key=value` nhạy cảm, email,
/// URL có credential (`scheme://user:pass@host`) và số điện thoại dài.
pub fn redact_text(input: &str) -> String {
    let mut text = redact_url_credentials(input);
    text = redact_bearer_words(&text);
    text = redact_key_value_pairs(&text);
    text = redact_jwts(&text);
    text = redact_emails(&text);
    text = redact_phone_numbers(&text);
    text
}

/// Che query string theo từng cặp `k=v`: khóa nhạy cảm -> `[REDACTED]`, giá
/// trị khác chạy qua [`redact_text`].
pub fn redact_query(query: &str) -> String {
    query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((key, value)) => {
                if is_sensitive_key(key) {
                    format!("{key}={REDACTED}")
                } else {
                    format!("{key}={}", redact_text(value))
                }
            }
            None => redact_text(pair),
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Đường dẫn + query đã che để đưa vào span/log (`/path?email=[REDACTED]`).
pub fn redact_uri(uri: &str) -> String {
    match uri.split_once('?') {
        Some((path, query)) => format!("{}?{}", redact_text(path), redact_query(query)),
        None => redact_text(uri),
    }
}

/// Che JSON đệ quy: khóa nhạy cảm thay toàn bộ giá trị, chuỗi khác chạy qua
/// [`redact_text`], mảng/object đi sâu vào trong.
pub fn redact_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (key, inner) in map {
                if is_sensitive_key(key) {
                    out.insert(key.clone(), Value::String(REDACTED.to_string()));
                } else {
                    out.insert(key.clone(), redact_json(inner));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_json).collect()),
        Value::String(text) => Value::String(redact_text(text)),
        other => other.clone(),
    }
}

fn redact_url_credentials(input: &str) -> String {
    // Che `scheme://user:pass@host` -> `scheme://[REDACTED]@host`.
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find("://") {
        let (head, tail) = rest.split_at(pos + 3);
        out.push_str(head);
        let end = tail
            .find(|ch: char| ch.is_whitespace() || ch == '"' || ch == '\'' || ch == ')')
            .unwrap_or(tail.len());
        let authority = &tail[..end];
        if let Some(at) = authority.rfind('@') {
            out.push_str(REDACTED);
            out.push('@');
            out.push_str(&authority[at + 1..]);
        } else {
            out.push_str(authority);
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

fn redact_bearer_words(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut idx = 0usize;
    while let Some(found) = lower[idx..].find("bearer ") {
        let start = idx + found;
        out.push_str(&input[idx..start + "bearer ".len()]);
        let value_start = start + "bearer ".len();
        let value_end = input[value_start..]
            .find(|ch: char| ch.is_whitespace() || ch == '"' || ch == '\'' || ch == ',')
            .map(|rel| value_start + rel)
            .unwrap_or(input.len());
        if value_end > value_start {
            out.push_str(REDACTED);
        }
        idx = value_end;
    }
    out.push_str(&input[idx..]);
    out
}

fn redact_jwts(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if input[i..].starts_with("eyJ") {
            let end = input[i..]
                .find(|ch: char| {
                    !(ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-')
                })
                .map(|rel| i + rel)
                .unwrap_or(input.len());
            let candidate = &input[i..end];
            let parts = candidate.split('.').count();
            if parts >= 2 && candidate.len() >= 16 {
                out.push_str(REDACTED);
                i = end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_key_value_pairs(input: &str) -> String {
    // Tách theo các dấu phân cách phổ biến của query/form/header; nếu tên khóa
    // nhạy cảm thì che phần giá trị.
    let separators = ['&', ';', ' ', '\n', '\t'];
    let mut out = String::with_capacity(input.len());
    let mut token = String::new();
    let flush = |token: &mut String, out: &mut String| {
        if token.is_empty() {
            return;
        }
        let redacted = match token.split_once('=') {
            Some((key, _)) if is_sensitive_key(key) => format!("{key}={REDACTED}"),
            Some((_, value)) if value.starts_with(REDACTED) => token.clone(),
            _ => token.clone(),
        };
        out.push_str(&redacted);
        token.clear();
    };
    for ch in input.chars() {
        if separators.contains(&ch) {
            flush(&mut token, &mut out);
            out.push(ch);
        } else {
            token.push(ch);
        }
    }
    flush(&mut token, &mut out);
    out
}

fn redact_emails(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i].is_ascii_alphanumeric() || matches!(chars[i], '.' | '_' | '%' | '+' | '-') {
            let start = i;
            while i < chars.len()
                && (chars[i].is_ascii_alphanumeric()
                    || matches!(chars[i], '.' | '_' | '%' | '+' | '-'))
            {
                i += 1;
            }
            if i < chars.len() && chars[i] == '@' && i > start {
                let mut end = i + 1;
                while end < chars.len()
                    && (chars[end].is_ascii_alphanumeric() || matches!(chars[end], '.' | '-'))
                {
                    end += 1;
                }
                if end > i + 1 && chars[end - 1].is_ascii_alphanumeric() {
                    out.push_str("[EMAIL]");
                    i = end;
                    continue;
                }
            }
            for ch in &chars[start..i] {
                out.push(*ch);
            }
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn redact_phone_numbers(input: &str) -> String {
    // Chỉ coi là số điện thoại khi có >= 10 chữ số liên tiếp, tùy chọn bắt đầu
    // bằng `+`; chuỗi số ngắn (id, mã) giữ nguyên.
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < chars.len() {
        let start = i;
        if chars[i] == '+' {
            i += 1;
        }
        let digits_start = i;
        while i < chars.len() && chars[i].is_ascii_digit() {
            i += 1;
        }
        let digits = i - digits_start;
        if digits == 0 {
            let ch = chars[i];
            out.push(ch);
            i += 1;
            continue;
        }
        let boundary_after =
            i >= chars.len() || !(chars[i].is_ascii_alphanumeric() || chars[i] == '_');
        if (10..=15).contains(&digits) && boundary_after {
            out.push_str("[PHONE]");
            continue;
        }
        for ch in &chars[start..i] {
            out.push(*ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sensitive_keys_detected() {
        assert!(is_sensitive_key("password"));
        assert!(is_sensitive_key("X-Api-Key"));
        assert!(is_sensitive_key("set_cookie"));
        assert!(!is_sensitive_key("username"));
        assert!(!is_sensitive_key("action"));
    }

    #[test]
    fn redacts_secrets_and_pii_from_text() {
        let raw = "login user=a@b.c password=hunter2 Bearer sk_live_123 token=abc \
                   mail: student@example.edu db=postgres://u:secret@host/db \
                   jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig phone +84912345678";
        let out = redact_text(raw);
        assert!(!out.contains("hunter2"), "{out}");
        assert!(!out.contains("sk_live_123"), "{out}");
        assert!(!out.contains("token=abc"), "{out}");
        assert!(!out.contains("a@b.c"), "{out}");
        assert!(!out.contains("student@example.edu"), "{out}");
        assert!(!out.contains("secret@host"), "{out}");
        assert!(!out.contains("eyJhbGciOiJIUzI1NiJ9"), "{out}");
        assert!(!out.contains("84912345678"), "{out}");
    }

    #[test]
    fn redacts_query_and_uri() {
        let uri = "/login?email=student@example.edu&token=abc123&page=2";
        let out = redact_uri(uri);
        assert!(out.starts_with("/login?"));
        assert!(!out.contains("student@example.edu"));
        assert!(!out.contains("abc123"));
        assert!(out.contains("page=2"));
    }

    #[test]
    fn redacts_json_recursively() {
        let value = json!({
            "email": "student@example.edu",
            "password": "hunter2",
            "nested": {"api_token": "rl3_abcdef0123456789", "name": "An"},
            "list": ["a@b.c", {"secret": "xyz"}]
        });
        let out = redact_json(&value);
        let text = out.to_string();
        assert!(!text.contains("hunter2"));
        assert!(!text.contains("rl3_abcdef0123456789"));
        assert!(!text.contains("student@example.edu"));
        assert!(!text.contains("a@b.c"));
        assert!(text.contains("An"));
        assert_eq!(out["password"], REDACTED);
        assert_eq!(out["nested"]["api_token"], REDACTED);
    }

    #[test]
    fn keeps_short_numbers() {
        let out = redact_text("request 123456 id 42 time 2026-12-26");
        assert!(out.contains("123456"));
        assert!(out.contains("42"));
        assert!(out.contains("2026-12-26"));
    }
}
