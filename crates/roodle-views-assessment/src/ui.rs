//! Cầu nối i18n cho template Askama của miền assessment.
//!
//! View chỉ giữ `Lang` của request; template gọi `ui.t("key")` để lấy nhãn từ
//! `roodle_core::i18n::tr(lang, key)`. Mặc định tiếng Anh, tiếng Việt là ngôn
//! ngữ thứ hai.

use roodle_core::i18n::{tr, Lang};

/// Ngôn ngữ hiển thị của một trang (do route truyền vào view).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UiText {
    /// Ngôn ngữ request (`Lang::En` mặc định).
    pub lang: Lang,
}

impl UiText {
    /// Dựng cầu nối i18n cho ngôn ngữ `lang`.
    pub fn new(lang: Lang) -> Self {
        Self { lang }
    }

    /// Nhãn theo khóa locale; thiếu khóa thì fallback `vi -> en -> key`.
    pub fn t(&self, key: &str) -> String {
        tr(self.lang, key)
    }

    /// Mã ngôn ngữ (`en`/`vi`) cho thuộc tính `<html lang>`.
    pub fn lang_code(&self) -> &'static str {
        self.lang.code()
    }

    /// Đang hiển thị tiếng Việt hay không (để đánh dấu nút chuyển ngôn ngữ).
    pub fn is_vi(&self) -> bool {
        self.lang == Lang::Vi
    }

    /// Đang hiển thị tiếng Anh hay không.
    pub fn is_en(&self) -> bool {
        self.lang == Lang::En
    }
}
