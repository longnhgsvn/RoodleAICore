//! Bảng dịch mô tả OpenAPI core sang tiếng Anh (mặc định tiếng Anh).
//!
//! Nguồn `utoipa` vẫn giữ doc comment tiếng Việt; khi serve
//! `/api/v1/openapi.json`, mọi chuỗi khớp bảng dịch được thay bằng tiếng Anh.

use std::collections::HashMap;

use serde_json::Value;

const TABLE: &str = include_str!("../openapi_en.tsv");

fn unescape(raw: &str) -> String {
    raw.replace("\\n", "\n")
}

fn load_map() -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in TABLE.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((old, new)) = line.split_once(" ||| ") {
            map.insert(unescape(old), unescape(new));
        }
    }
    map
}

fn walk(value: &mut Value, map: &HashMap<String, String>) {
    match value {
        Value::String(text) => {
            if let Some(english) = map.get(text.as_str()) {
                *text = english.clone();
            }
        }
        Value::Array(items) => {
            for item in items {
                walk(item, map);
            }
        }
        Value::Object(entries) => {
            for item in entries.values_mut() {
                walk(item, map);
            }
        }
        _ => {}
    }
}

fn walk_translate(value: &mut Value, lang: roodle_core::Lang) {
    match value {
        Value::String(text) => {
            *text = roodle_core::i18n::translate_message(lang, text);
        }
        Value::Array(items) => {
            for item in items {
                walk_translate(item, lang);
            }
        }
        Value::Object(entries) => {
            for item in entries.values_mut() {
                walk_translate(item, lang);
            }
        }
        _ => {}
    }
}

/// Dịch các giá trị chuỗi trong JSON OpenAPI.
///
/// - `Lang::En` (mặc định): thay chuỗi tiếng Việt bằng bản tiếng Anh.
/// - `Lang::Vi`: dịch mô tả tiếng Anh (sinh từ khóa locale bằng `tr(Lang::En, ..)`)
///   sang tiếng Việt; chuỗi không có khóa giữ nguyên.
pub fn translate_raw(raw: &str, lang: roodle_core::Lang) -> String {
    match serde_json::from_str::<Value>(raw) {
        Ok(mut value) => {
            match lang {
                roodle_core::Lang::En => {
                    let map = load_map();
                    walk(&mut value, &map);
                }
                roodle_core::Lang::Vi => walk_translate(&mut value, lang),
            }
            value.to_string()
        }
        Err(_) => raw.to_string(),
    }
}
