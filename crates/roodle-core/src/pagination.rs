//! Phân trang offset/limit dùng chung cho service và REST.
//!
//! Kernel chỉ định nghĩa kiểu dữ liệu và kiểm tra biên; DTO HTTP/cursor nằm ở
//! `roodle-http-common` (bước `openapi-v1-foundation`).

use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::error::DomainError;
use crate::i18n::{tr_fmt, Lang};

/// Số bản ghi mặc định một trang.
pub const DEFAULT_LIMIT: u32 = 20;
/// Số bản ghi tối đa một trang (chặn client kéo cả bảng).
pub const MAX_LIMIT: u32 = 100;

/// Yêu cầu phân trang đã kiểm tra biên.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct Pagination {
    /// Số bản ghi mỗi trang, `1..=MAX_LIMIT`.
    pub limit: u32,
    /// Vị trí bắt đầu (0-based).
    pub offset: u32,
}

impl Pagination {
    /// Tạo phân trang và kiểm tra `limit` trong `1..=MAX_LIMIT`.
    pub fn new(limit: u32, offset: u32) -> Result<Self, DomainError> {
        if limit == 0 || limit > MAX_LIMIT {
            return Err(DomainError::rule_violation(
                "pagination.limit",
                tr_fmt(
                    Lang::En,
                    "core.limit_must_be_within_1_max_limit_got_limit",
                    &[
                        ("MAX_LIMIT", (MAX_LIMIT).to_string()),
                        ("limit", (limit).to_string()),
                    ],
                ),
            ));
        }
        Ok(Self { limit, offset })
    }

    /// Tạo phân trang từ tham số tuỳ chọn của client: thiếu `limit` dùng mặc
    /// định, `limit` quá lớn bị kẹp về `MAX_LIMIT`, `offset` thiếu là 0.
    pub fn clamped(limit: Option<u32>, offset: Option<u32>) -> Self {
        let limit = limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
        Self {
            limit,
            offset: offset.unwrap_or(0),
        }
    }

    /// `limit` dạng `usize` cho slice/iterator.
    pub const fn limit_usize(self) -> usize {
        self.limit as usize
    }

    /// `offset` dạng `usize` cho slice/iterator.
    pub const fn offset_usize(self) -> usize {
        self.offset as usize
    }

    /// `limit` dạng `i64` để bind SQL `LIMIT`.
    pub const fn limit_i64(self) -> i64 {
        self.limit as i64
    }

    /// `offset` dạng `i64` để bind SQL `OFFSET`.
    pub const fn offset_i64(self) -> i64 {
        self.offset as i64
    }

    /// Trang kế tiếp (cùng `limit`, `offset` cộng thêm `limit`), bão hoà khi
    /// vượt `u32::MAX`.
    pub const fn next(self) -> Self {
        Self {
            limit: self.limit,
            offset: self.offset.saturating_add(self.limit),
        }
    }

    /// Khoảng chỉ số `[offset, offset + limit)` trong một danh sách đầy đủ.
    pub fn window(self) -> Range<usize> {
        let start = self.offset_usize();
        let end = start.saturating_add(self.limit_usize());
        start..end
    }
}

impl Default for Pagination {
    fn default() -> Self {
        Self {
            limit: DEFAULT_LIMIT,
            offset: 0,
        }
    }
}

/// Một trang kết quả kèm tổng số bản ghi (nếu service đếm được).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Page<T> {
    /// Các bản ghi của trang hiện tại.
    pub items: Vec<T>,
    /// Tổng số bản ghi khớp điều kiện (tuỳ chọn, tránh `COUNT(*)` đắt).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    /// Tham số phân trang đã dùng.
    pub pagination: Pagination,
}

impl<T> Page<T> {
    /// Dựng trang kết quả.
    pub const fn new(items: Vec<T>, total: Option<u64>, pagination: Pagination) -> Self {
        Self {
            items,
            total,
            pagination,
        }
    }

    /// Trang rỗng.
    pub const fn empty(pagination: Pagination) -> Self {
        Self {
            items: Vec::new(),
            total: Some(0),
            pagination,
        }
    }

    /// Còn bản ghi ở trang sau hay không (cần `total` để biết chính xác).
    pub fn has_more(&self) -> Option<bool> {
        self.total
            .map(|total| u64::from(self.pagination.offset) + (self.items.len() as u64) < total)
    }

    /// Phân trang cho trang kế tiếp.
    pub const fn next_pagination(&self) -> Pagination {
        self.pagination.next()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_validates_bounds() {
        assert!(Pagination::new(1, 0).is_ok());
        assert!(Pagination::new(MAX_LIMIT, 0).is_ok());
        assert!(Pagination::new(0, 0).is_err());
        assert!(Pagination::new(MAX_LIMIT + 1, 0).is_err());
    }

    #[test]
    fn clamped_uses_default_and_caps() {
        assert_eq!(
            Pagination::clamped(None, None),
            Pagination {
                limit: DEFAULT_LIMIT,
                offset: 0
            }
        );
        assert_eq!(Pagination::clamped(Some(0), Some(5)).limit, 1);
        assert_eq!(Pagination::clamped(Some(9999), None).limit, MAX_LIMIT);
        assert_eq!(Pagination::clamped(Some(10), Some(30)).offset, 30);
    }

    #[test]
    fn window_and_next() {
        let page = Pagination::new(10, 20).unwrap();
        assert_eq!(page.window(), 20..30);
        assert_eq!(page.next(), Pagination::new(10, 30).unwrap());
        assert_eq!(
            Pagination::new(10, u32::MAX).unwrap().next().offset,
            u32::MAX
        );
        assert_eq!(page.limit_i64(), 10);
        assert_eq!(page.offset_i64(), 20);
    }

    #[test]
    fn page_has_more_and_serde() {
        let pagination = Pagination::new(2, 0).unwrap();
        let page = Page::new(vec!["a", "b"], Some(5), pagination);
        assert_eq!(page.has_more(), Some(true));
        assert_eq!(page.next_pagination(), Pagination::new(2, 2).unwrap());

        let last = Page::new(vec!["e"], Some(5), Pagination::new(2, 4).unwrap());
        assert_eq!(last.has_more(), Some(false));

        let unknown_total: Page<i32> = Page::new(vec![], None, pagination);
        assert_eq!(unknown_total.has_more(), None);

        let json = serde_json::to_value(&page).unwrap();
        assert_eq!(json["items"][0], "a");
        assert_eq!(json["total"], 5);
        assert_eq!(json["pagination"]["limit"], 2);
        let back: Page<String> = serde_json::from_value(json).unwrap();
        assert_eq!(back.total, Some(5));
        assert_eq!(back.items, vec!["a".to_string(), "b".to_string()]);
    }
}
