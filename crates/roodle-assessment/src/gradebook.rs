//! Gradebook: category, item, grade, lịch sử điểm, trọng số và tổng hợp điểm
//! (roadmap `gradebook-domain`, P4 order 37).
//!
//! Phạm vi:
//! - Dùng các bảng schema sạch đã có từ `migrations_core/0001_init.sql`:
//!   `roodle_grade_category`, `roodle_grade_item`, `roodle_grade`,
//!   `roodle_grade_history` (không cần migration mới; cột `aggregation` của
//!   category và `version` của item là additive-ready).
//! - Hàm thuần: [`calculate_final_grade`], [`calculate_course_grade`],
//!   [`validate_grade_item`], [`validate_category_input`],
//!   [`validate_weight_total`], [`validate_category_weights`].
//! - Service: [`GradebookService`] tạo category, tạo/sửa grade item (optimistic
//!   lock `version`), nhập/sửa điểm (`roodle_grade` + `roodle_grade_history`,
//!   optimistic lock `version`), xem gradebook cho teacher/student.
//!
//! Quy ước tính điểm (tất cả bằng `rust_decimal::Decimal`, làm tròn
//! `MidpointAwayFromZero` về 4 chữ số, không dùng `f32`/`f64`):
//!
//! | aggregation    | `final_score`                                                        |
//! |----------------|----------------------------------------------------------------------|
//! | `weighted_sum` | `Σ(pct_i * weight_i) / Σ(weight_i)`, bỏ item chưa có điểm; item     |
//! |                | `weight = 0` không đóng góp; tổng weight bằng 0 → `0`                |
//! | `natural`      | `Σ(score_i) / Σ(max_points_i) * 100` (bỏ qua weight)                 |
//! | `mean`         | trung bình cộng `pct_i` của các item có điểm                          |
//! | `max` / `min`  | `pct_i` lớn nhất / nhỏ nhất của các item có điểm                     |
//! | `sum`          | `Σ(score_i)` (tổng điểm thô, không quy về phần trăm)                 |
//!
//! Trong đó `pct_i = round(score_i * 100 / max_points_i)` và item chưa có
//! điểm (`score = None`) bị loại khỏi mọi phép tổng hợp (đếm ở
//! `missing_items`). Điểm khóa học ([`calculate_course_grade`]) là trung bình
//! trọng số theo `category.weight` của phần trăm từng category (category chưa
//! có item nào được chấm bị bỏ qua).

#![allow(clippy::explicit_auto_deref)]

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use roodle_core::{
    ActivityId, AppError, Capability, Clock, CourseId, DomainError, OrgId, RequestContext,
    SystemClock, UserId,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Row};

use crate::authz::authorize_course_capability;
use crate::rubric::{
    grade_from_row, infra_err, insert_grade_history, load_grade_for_update, load_grade_row,
    map_db_error, max_grade_value, parse_db_decimal, parse_db_decimal_opt, round_grade,
    GradeHistoryEntry, GradeHistoryRecord, GradeRecord, GRADE_COLUMNS, MAX_FEEDBACK_LEN,
    MAX_REASON_LEN,
};
use roodle_core::i18n::{tr, tr_fmt, Lang};

/// Số category tối đa trong một khóa học.
pub const MAX_CATEGORIES: usize = 100;

/// Số hạng mục tối đa trong một lần tính điểm / một category.
pub const MAX_ITEMS: usize = 500;

/// Độ dài tối đa tên category/item.
pub const MAX_NAME_LEN: usize = 200;

// ===========================================================================
// Kiểu enum
// ===========================================================================

/// Cách tổng hợp điểm trong một category / khóa học.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GradeAggregation {
    /// Trung bình trọng số theo `weight` của từng item.
    WeightedSum,
    /// Tổng điểm thô chia tổng điểm tối đa (bỏ qua weight).
    Natural,
    /// Trung bình cộng phần trăm các item có điểm.
    Mean,
    /// Phần trăm lớn nhất.
    Max,
    /// Phần trăm nhỏ nhất.
    Min,
    /// Tổng điểm thô.
    Sum,
}

impl GradeAggregation {
    /// Mã ổn định khớp CHECK constraint `roodle_grade_category_aggregation_check`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WeightedSum => "weighted_sum",
            Self::Natural => "natural",
            Self::Mean => "mean",
            Self::Max => "max",
            Self::Min => "min",
            Self::Sum => "sum",
        }
    }

    /// Parse mã aggregation; sai mã là `DomainError::InvalidValue`.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        match value.trim() {
            "weighted_sum" => Ok(Self::WeightedSum),
            "natural" => Ok(Self::Natural),
            "mean" => Ok(Self::Mean),
            "max" => Ok(Self::Max),
            "min" => Ok(Self::Min),
            "sum" => Ok(Self::Sum),
            other => Err(DomainError::invalid_value(
                "aggregation",
                tr_fmt(
                    Lang::En,
                    "assessment.other_must_be_weighted_sum_natural_mean_max_min_sum",
                    &[("other", (other).to_string())],
                ),
            )),
        }
    }
}

/// Loại điểm của hạng mục, khớp CHECK constraint `roodle_grade_item_grade_type_check`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GradeType {
    /// Thang điểm số.
    Value,
    /// Thang mô tả (scale).
    Scale,
    /// Điểm chữ.
    Letter,
    /// Đạt/không đạt.
    PassFail,
    /// Không tính điểm (chỉ hiển thị).
    None,
}

impl GradeType {
    /// Mã ổn định khớp ràng buộc DB.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Value => "value",
            Self::Scale => "scale",
            Self::Letter => "letter",
            Self::PassFail => "pass_fail",
            Self::None => "none",
        }
    }

    /// Parse mã loại điểm; sai mã là `DomainError::InvalidValue`.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        match value.trim() {
            "value" => Ok(Self::Value),
            "scale" => Ok(Self::Scale),
            "letter" => Ok(Self::Letter),
            "pass_fail" => Ok(Self::PassFail),
            "none" => Ok(Self::None),
            other => Err(DomainError::invalid_value(
                "grade_type",
                tr_fmt(
                    Lang::En,
                    "assessment.other_must_be_value_scale_letter_pass_fail_none",
                    &[("other", (other).to_string())],
                ),
            )),
        }
    }
}

// ===========================================================================
// Hàm thuần: validate trọng số và input
// ===========================================================================

fn normalize_name(raw: &str, field: &'static str) -> Result<String, DomainError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DomainError::invalid_value(
            field,
            tr(Lang::En, "common.must_not_be_empty"),
        ));
    }
    if trimmed.chars().count() > MAX_NAME_LEN {
        return Err(DomainError::invalid_value(
            field,
            tr_fmt(
                Lang::En,
                "assessment.at_most_max_name_len_characters",
                &[("MAX_NAME_LEN", (MAX_NAME_LEN).to_string())],
            ),
        ));
    }
    Ok(trimmed.to_owned())
}

fn normalize_weight(weight: Decimal, field: &'static str) -> Result<Decimal, DomainError> {
    if weight < Decimal::ZERO {
        return Err(DomainError::invalid_value(
            field,
            tr(Lang::En, "assessment.must_not_be_negative"),
        ));
    }
    if weight > max_grade_value() {
        return Err(DomainError::invalid_value(
            field,
            tr_fmt(
                Lang::En,
                "assessment.exceeds_arg0",
                &[("arg0", (max_grade_value()).to_string())],
            ),
        ));
    }
    Ok(round_grade(weight))
}

fn normalize_max_points(max_points: Decimal, field: &'static str) -> Result<Decimal, DomainError> {
    if max_points <= Decimal::ZERO {
        return Err(DomainError::invalid_value(
            field,
            tr(Lang::En, "assessment.must_be_greater_than_0"),
        ));
    }
    if max_points > max_grade_value() {
        return Err(DomainError::invalid_value(
            field,
            tr_fmt(
                Lang::En,
                "assessment.exceeds_arg0",
                &[("arg0", (max_grade_value()).to_string())],
            ),
        ));
    }
    let rounded = round_grade(max_points);
    if rounded <= Decimal::ZERO {
        return Err(DomainError::invalid_value(
            field,
            tr(
                Lang::En,
                "assessment.must_be_greater_than_0_after_rounding_to_4_decimals",
            ),
        ));
    }
    Ok(rounded)
}

/// Kiểm tra một danh sách trọng số: không âm, không vượt `NUMERIC(10,4)`, và
/// với `WeightedSum` thì tổng trọng số của danh sách không rỗng phải > 0.
///
/// Dùng cho cả item trong một category (truyền các `item.weight`) và category
/// trong một khóa học. Trả tổng trọng số đã làm tròn.
pub fn validate_weight_total(
    weights: &[Decimal],
    aggregation: GradeAggregation,
) -> Result<Decimal, DomainError> {
    let mut total = Decimal::ZERO;
    for (index, weight) in weights.iter().enumerate() {
        let normalized = normalize_weight(*weight, "weight").map_err(|_| {
            DomainError::invalid_value(
                "weight",
                tr_fmt(
                    Lang::En,
                    "assessment.item_index_weight_is_invalid_0_weight_arg0",
                    &[
                        ("index", (index).to_string()),
                        ("weight", (weight).to_string()),
                        ("arg0", (max_grade_value()).to_string()),
                    ],
                ),
            )
        })?;
        total = total.checked_add(normalized).ok_or_else(|| {
            DomainError::rule_violation(
                "gradebook.weight",
                tr(Lang::En, "assessment.overflow_while_summing_weights"),
            )
        })?;
    }
    if aggregation == GradeAggregation::WeightedSum && !weights.is_empty() && total <= Decimal::ZERO
    {
        return Err(DomainError::invalid_value(
            "weight",
            tr(
                Lang::En,
                "assessment.total_weight_must_be_greater_than_0_for_weighted_sum_aggregation",
            ),
        ));
    }
    Ok(total)
}

/// Kiểm tra trọng số của các category trong khóa học (tổng phải > 0 nếu có
/// category). Trả tổng trọng số.
pub fn validate_category_weights(weights: &[Decimal]) -> Result<Decimal, DomainError> {
    validate_weight_total(weights, GradeAggregation::WeightedSum)
}

/// Input tạo category (đã validate).
#[derive(Clone, Debug, PartialEq)]
pub struct ValidatedCategoryInput {
    /// Khóa học sở hữu.
    pub course_id: CourseId,
    /// Tên category.
    pub name: String,
    /// Trọng số category (>= 0).
    pub weight: Decimal,
    /// Cách tổng hợp điểm trong category.
    pub aggregation: GradeAggregation,
    /// Thứ tự hiển thị.
    pub position: i32,
}

/// Input tạo category.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateGradeCategoryInput {
    /// Khóa học sở hữu.
    pub course_id: CourseId,
    /// Tên category.
    pub name: String,
    /// Trọng số category (>= 0).
    pub weight: Decimal,
    /// Cách tổng hợp điểm trong category.
    pub aggregation: GradeAggregation,
    /// Thứ tự hiển thị.
    pub position: i32,
}

/// Validate thuần input tạo category.
pub fn validate_category_input(
    input: &CreateGradeCategoryInput,
) -> Result<ValidatedCategoryInput, DomainError> {
    let name = normalize_name(&input.name, "name")?;
    let weight = normalize_weight(input.weight, "weight")?;
    if input.position < 0 {
        return Err(DomainError::invalid_value(
            "position",
            tr(Lang::En, "assessment.must_not_be_negative"),
        ));
    }
    Ok(ValidatedCategoryInput {
        course_id: input.course_id,
        name,
        weight,
        aggregation: input.aggregation,
        position: input.position,
    })
}

/// Input tạo grade item.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateGradeItemInput {
    /// Khóa học sở hữu.
    pub course_id: CourseId,
    /// Category chứa item (tùy chọn; phải cùng khóa học).
    pub category_id: Option<i64>,
    /// Activity gắn item (tùy chọn; phải cùng khóa học).
    pub activity_id: Option<ActivityId>,
    /// Tên item.
    pub name: String,
    /// Loại điểm.
    pub grade_type: GradeType,
    /// Điểm tối đa (> 0).
    pub max_points: Decimal,
    /// Trọng số (>= 0).
    pub weight: Decimal,
    /// Ẩn khỏi học viên.
    pub hidden: bool,
    /// Thứ tự hiển thị.
    pub position: i32,
}

/// Grade item đã validate.
#[derive(Clone, Debug, PartialEq)]
pub struct ValidatedGradeItemInput {
    /// Khóa học sở hữu.
    pub course_id: CourseId,
    /// Category chứa item.
    pub category_id: Option<i64>,
    /// Activity gắn item.
    pub activity_id: Option<ActivityId>,
    /// Tên item.
    pub name: String,
    /// Loại điểm.
    pub grade_type: GradeType,
    /// Điểm tối đa đã làm tròn.
    pub max_points: Decimal,
    /// Trọng số đã làm tròn.
    pub weight: Decimal,
    /// Ẩn khỏi học viên.
    pub hidden: bool,
    /// Thứ tự hiển thị.
    pub position: i32,
}

/// Validate thuần input grade item.
pub fn validate_grade_item(
    input: &CreateGradeItemInput,
) -> Result<ValidatedGradeItemInput, DomainError> {
    let name = normalize_name(&input.name, "name")?;
    let max_points = normalize_max_points(input.max_points, "max_points")?;
    let weight = normalize_weight(input.weight, "weight")?;
    if input.position < 0 {
        return Err(DomainError::invalid_value(
            "position",
            tr(Lang::En, "assessment.must_not_be_negative"),
        ));
    }
    if let Some(category_id) = input.category_id {
        if category_id <= 0 {
            return Err(DomainError::invalid_value(
                "category_id",
                tr(Lang::En, "common.must_be_0"),
            ));
        }
    }
    if let Some(activity_id) = input.activity_id {
        if activity_id.get() <= 0 {
            return Err(DomainError::invalid_value(
                "activity_id",
                tr(Lang::En, "common.must_be_0"),
            ));
        }
    }
    Ok(ValidatedGradeItemInput {
        course_id: input.course_id,
        category_id: input.category_id,
        activity_id: input.activity_id,
        name,
        grade_type: input.grade_type,
        max_points,
        weight,
        hidden: input.hidden,
        position: input.position,
    })
}

// ===========================================================================
// Hàm thuần: tính điểm
// ===========================================================================

/// Một hạng mục đưa vào phép tính điểm.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GradeScoreInput {
    /// ID hạng mục (chỉ để truy vết; phép tính không phụ thuộc).
    pub grade_item_id: i64,
    /// Điểm tối đa của hạng mục (> 0).
    pub max_points: Decimal,
    /// Trọng số (>= 0).
    pub weight: Decimal,
    /// Điểm thô đạt được; `None` = chưa có điểm (missing).
    pub score: Option<Decimal>,
}

/// Kết quả tính điểm cuối của một tập hạng mục.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FinalGrade {
    /// Cách tổng hợp đã dùng.
    pub aggregation: GradeAggregation,
    /// Số hạng mục có điểm.
    pub graded_items: usize,
    /// Số hạng mục chưa có điểm.
    pub missing_items: usize,
    /// Tổng điểm thô của các hạng mục có điểm.
    pub total_score: Decimal,
    /// Tổng điểm tối đa của các hạng mục có điểm.
    pub total_max_points: Decimal,
    /// Tổng trọng số của các hạng mục có điểm.
    pub total_weight: Decimal,
    /// Điểm cuối: phần trăm `0..=100` (trừ `Sum`: tổng điểm thô).
    pub final_score: Decimal,
}

fn checked_add_decimal(
    left: Decimal,
    right: Decimal,
    rule: &'static str,
) -> Result<Decimal, DomainError> {
    left.checked_add(right).ok_or_else(|| {
        DomainError::rule_violation(
            rule,
            tr(Lang::En, "assessment.overflow_while_computing_grade"),
        )
    })
}

fn checked_mul_decimal(
    left: Decimal,
    right: Decimal,
    rule: &'static str,
) -> Result<Decimal, DomainError> {
    left.checked_mul(right).ok_or_else(|| {
        DomainError::rule_violation(
            rule,
            tr(Lang::En, "assessment.overflow_while_computing_grade"),
        )
    })
}

fn checked_div_decimal(
    left: Decimal,
    right: Decimal,
    rule: &'static str,
) -> Result<Decimal, DomainError> {
    if right <= Decimal::ZERO {
        return Err(DomainError::rule_violation(
            rule,
            tr(Lang::En, "assessment.cannot_divide_by_0"),
        ));
    }
    left.checked_div(right).ok_or_else(|| {
        DomainError::rule_violation(
            rule,
            tr(Lang::En, "assessment.overflow_while_dividing_grades"),
        )
    })
}

fn percent_of(score: Decimal, max_points: Decimal) -> Result<Decimal, DomainError> {
    let scaled = checked_mul_decimal(score, Decimal::from(100), "gradebook.percent")?;
    let percent = checked_div_decimal(scaled, max_points, "gradebook.percent")?;
    Ok(round_grade(percent))
}

/// Tính điểm cuối thuần cho một tập hạng mục theo `aggregation`.
///
/// Kiểm tra: `max_points > 0` và <= `NUMERIC(10,4)`, `weight >= 0`,
/// `score` trong `0..=max_points`. Hạng mục chưa có điểm (`score = None`) bị
/// bỏ khỏi tổng hợp và chỉ tăng `missing_items`. Không có hạng mục nào có
/// điểm → `final_score = 0`.
///
/// `WeightedSum` bỏ qua hạng mục có `weight = 0`; nếu tổng trọng số của các
/// hạng mục có điểm bằng 0 thì `final_score = 0` (cấu hình toàn weight 0 phải
/// bị từ chối ở [`validate_weight_total`] khi tạo/sửa).
pub fn calculate_final_grade(
    items: &[GradeScoreInput],
    aggregation: GradeAggregation,
) -> Result<FinalGrade, DomainError> {
    if items.len() > MAX_ITEMS {
        return Err(DomainError::invalid_value(
            "items",
            tr_fmt(
                Lang::En,
                "assessment.at_most_max_items_items",
                &[("MAX_ITEMS", (MAX_ITEMS).to_string())],
            ),
        ));
    }

    let mut graded_items = 0usize;
    let mut missing_items = 0usize;
    let mut total_score = Decimal::ZERO;
    let mut total_max_points = Decimal::ZERO;
    let mut total_weight = Decimal::ZERO;
    let mut percent_sum = Decimal::ZERO;
    let mut weighted_sum = Decimal::ZERO;
    let mut max_percent: Option<Decimal> = None;
    let mut min_percent: Option<Decimal> = None;

    for item in items {
        let max_points = normalize_max_points(item.max_points, "max_points")?;
        let weight = normalize_weight(item.weight, "weight")?;
        let Some(raw_score) = item.score else {
            missing_items += 1;
            continue;
        };
        if raw_score < Decimal::ZERO {
            return Err(DomainError::invalid_value(
                "score",
                tr(Lang::En, "assessment.must_not_be_negative"),
            ));
        }
        if raw_score > max_grade_value() {
            return Err(DomainError::invalid_value(
                "score",
                tr_fmt(
                    Lang::En,
                    "assessment.exceeds_arg0",
                    &[("arg0", (max_grade_value()).to_string())],
                ),
            ));
        }
        let score = round_grade(raw_score);
        if score > max_points {
            return Err(DomainError::invalid_value(
                "score",
                tr_fmt(
                    Lang::En,
                    "assessment.exceeds_max_points_max_points",
                    &[("max_points", (max_points).to_string())],
                ),
            ));
        }

        graded_items += 1;
        total_score = checked_add_decimal(total_score, score, "gradebook.total_score")?;
        total_max_points =
            checked_add_decimal(total_max_points, max_points, "gradebook.total_max_points")?;
        total_weight = checked_add_decimal(total_weight, weight, "gradebook.total_weight")?;

        let percent = percent_of(score, max_points)?;
        percent_sum = checked_add_decimal(percent_sum, percent, "gradebook.percent_sum")?;
        max_percent = Some(match max_percent {
            Some(current) if current >= percent => current,
            _ => percent,
        });
        min_percent = Some(match min_percent {
            Some(current) if current <= percent => current,
            _ => percent,
        });

        if weight > Decimal::ZERO {
            let contribution = checked_mul_decimal(percent, weight, "gradebook.weighted_sum")?;
            weighted_sum =
                checked_add_decimal(weighted_sum, contribution, "gradebook.weighted_sum")?;
        }
    }

    let final_score = if graded_items == 0 {
        Decimal::ZERO
    } else {
        match aggregation {
            GradeAggregation::WeightedSum => {
                if total_weight <= Decimal::ZERO {
                    Decimal::ZERO
                } else {
                    round_grade(checked_div_decimal(
                        weighted_sum,
                        total_weight,
                        "gradebook.weighted_sum",
                    )?)
                }
            }
            GradeAggregation::Natural => round_grade(checked_div_decimal(
                checked_mul_decimal(total_score, Decimal::from(100), "gradebook.natural")?,
                total_max_points,
                "gradebook.natural",
            )?),
            GradeAggregation::Mean => {
                let count = Decimal::from(graded_items as i64);
                round_grade(checked_div_decimal(percent_sum, count, "gradebook.mean")?)
            }
            GradeAggregation::Max => max_percent.unwrap_or(Decimal::ZERO),
            GradeAggregation::Min => min_percent.unwrap_or(Decimal::ZERO),
            GradeAggregation::Sum => round_grade(total_score),
        }
    };

    if final_score < Decimal::ZERO {
        return Err(DomainError::rule_violation(
            "gradebook.final_score",
            tr(Lang::En, "assessment.final_grade_must_not_be_negative"),
        ));
    }
    if final_score > max_grade_value() {
        return Err(DomainError::invalid_value(
            "final_score",
            tr_fmt(
                Lang::En,
                "assessment.exceeds_arg0",
                &[("arg0", (max_grade_value()).to_string())],
            ),
        ));
    }

    Ok(FinalGrade {
        aggregation,
        graded_items,
        missing_items,
        total_score,
        total_max_points,
        total_weight,
        final_score,
    })
}

/// Quy đổi kết quả [`FinalGrade`] về phần trăm `0..=100` (với `Sum` thì chia
/// theo tổng điểm tối đa) để dùng khi tổng hợp lên khóa học.
pub fn final_grade_percent(result: &FinalGrade) -> Decimal {
    match result.aggregation {
        GradeAggregation::Sum => {
            if result.total_max_points > Decimal::ZERO {
                percent_of(result.total_score, result.total_max_points).unwrap_or(Decimal::ZERO)
            } else {
                Decimal::ZERO
            }
        }
        _ => result.final_score,
    }
}

/// Input một category khi tính điểm khóa học.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CategoryGradeInput {
    /// ID category; `None` = nhóm item không thuộc category nào.
    pub category_id: Option<i64>,
    /// Trọng số category trong khóa học (>= 0).
    pub weight: Decimal,
    /// Cách tổng hợp trong category.
    pub aggregation: GradeAggregation,
    /// Các hạng mục của category.
    pub items: Vec<GradeScoreInput>,
}

/// Kết quả tính điểm một category.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CategoryGradeResult {
    /// ID category.
    pub category_id: Option<i64>,
    /// Trọng số category.
    pub weight: Decimal,
    /// Cách tổng hợp trong category.
    pub aggregation: GradeAggregation,
    /// Kết quả trong category.
    pub grade: FinalGrade,
}

/// Kết quả tính điểm cả khóa học.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CourseGradeResult {
    /// Kết quả từng category theo thứ tự đầu vào.
    pub categories: Vec<CategoryGradeResult>,
    /// Điểm cuối khóa học: trung bình trọng số theo `category.weight` của phần
    /// trăm từng category có điểm.
    pub final_grade: FinalGrade,
}

/// Tính điểm cuối khóa học từ các category (thuần).
///
/// Category chưa có hạng mục nào được chấm bị bỏ qua. Điểm cuối khóa học là
/// `weighted_sum` trên phần trăm (`0..=100`) của từng category với trọng số
/// `category.weight`; nếu tất cả category có điểm đều weight 0 thì điểm cuối
/// bằng 0.
pub fn calculate_course_grade(
    categories: &[CategoryGradeInput],
) -> Result<CourseGradeResult, DomainError> {
    if categories.len() > MAX_CATEGORIES {
        return Err(DomainError::invalid_value(
            "categories",
            tr_fmt(
                Lang::En,
                "assessment.at_most_max_categories_categories",
                &[("MAX_CATEGORIES", (MAX_CATEGORIES).to_string())],
            ),
        ));
    }
    let mut results = Vec::with_capacity(categories.len());
    let mut synthetic = Vec::with_capacity(categories.len());
    for (index, category) in categories.iter().enumerate() {
        let weight = normalize_weight(category.weight, "weight")?;
        let grade = calculate_final_grade(&category.items, category.aggregation)?;
        let score = if grade.graded_items > 0 {
            Some(final_grade_percent(&grade))
        } else {
            None
        };
        synthetic.push(GradeScoreInput {
            grade_item_id: index as i64 + 1,
            max_points: Decimal::from(100),
            weight,
            score,
        });
        results.push(CategoryGradeResult {
            category_id: category.category_id,
            weight,
            aggregation: category.aggregation,
            grade,
        });
    }
    let final_grade = calculate_final_grade(&synthetic, GradeAggregation::WeightedSum)?;
    Ok(CourseGradeResult {
        categories: results,
        final_grade,
    })
}

// ===========================================================================
// Bản ghi và input service
// ===========================================================================

/// Một category trong `roodle_grade_category`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GradeCategoryRecord {
    /// ID category.
    pub id: i64,
    /// Tổ chức.
    pub org_id: OrgId,
    /// Khóa học.
    pub course_id: CourseId,
    /// Tên.
    pub name: String,
    /// Trọng số.
    pub weight: Decimal,
    /// Cách tổng hợp.
    pub aggregation: GradeAggregation,
    /// Thứ tự.
    pub position: i32,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm cập nhật.
    pub updated_at: DateTime<Utc>,
}

/// Một hạng mục trong `roodle_grade_item`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GradeItemRecord {
    /// ID item.
    pub id: i64,
    /// Tổ chức.
    pub org_id: OrgId,
    /// Khóa học.
    pub course_id: CourseId,
    /// Category (tùy chọn).
    pub category_id: Option<i64>,
    /// Activity (tùy chọn).
    pub activity_id: Option<ActivityId>,
    /// Tên.
    pub name: String,
    /// Loại điểm.
    pub grade_type: GradeType,
    /// Điểm tối đa.
    pub max_points: Decimal,
    /// Trọng số.
    pub weight: Decimal,
    /// Ẩn khỏi học viên.
    pub hidden: bool,
    /// Thứ tự.
    pub position: i32,
    /// Khóa lạc quan.
    pub version: i32,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm cập nhật.
    pub updated_at: DateTime<Utc>,
}

/// Input cập nhật grade item (thay toàn bộ trường cấu hình, có version).
#[derive(Clone, Debug, PartialEq)]
pub struct UpdateGradeItemInput {
    /// ID item cần sửa.
    pub grade_item_id: i64,
    /// Version hiện tại mà client đã đọc (lệch → 409).
    pub expected_version: i32,
    /// Category (tùy chọn, phải cùng khóa học).
    pub category_id: Option<i64>,
    /// Tên.
    pub name: String,
    /// Loại điểm.
    pub grade_type: GradeType,
    /// Điểm tối đa.
    pub max_points: Decimal,
    /// Trọng số.
    pub weight: Decimal,
    /// Ẩn khỏi học viên.
    pub hidden: bool,
    /// Thứ tự.
    pub position: i32,
}

/// Input nhập/sửa điểm một học viên cho một grade item.
#[derive(Clone, Debug, PartialEq)]
pub struct SetGradeInput {
    /// Grade item.
    pub grade_item_id: i64,
    /// Học viên được nhập điểm.
    pub user_id: UserId,
    /// `None` = tạo điểm mới; `Some(v)` = sửa điểm, yêu cầu version hiện tại
    /// đúng bằng `v` (lệch → 409).
    pub expected_version: Option<i32>,
    /// Điểm thô trong `0..=max_points`.
    pub score: Decimal,
    /// Nhận xét (tùy chọn).
    pub feedback: Option<String>,
    /// Lý do sửa (ghi `roodle_grade_history.reason`).
    pub reason: Option<String>,
}

/// Ai đang xem gradebook.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GradebookAudience {
    /// Giáo viên/quản trị: thấy mọi học viên, mọi item (kể cả `hidden`).
    Teacher,
    /// Học viên: chỉ thấy điểm của mình, item `hidden` bị lọc bỏ.
    Student,
}

/// Điểm tổng hợp của một category trong một dòng gradebook.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CategoryGradeSummary {
    /// Category; `None` = nhóm item không thuộc category nào.
    pub category_id: Option<i64>,
    /// Phần trăm `0..=100` của category (category `Sum` đã quy đổi).
    pub final_score: Decimal,
    /// Số hạng mục có điểm.
    pub graded_items: usize,
    /// Số hạng mục chưa có điểm.
    pub missing_items: usize,
}

/// Một dòng học viên trong gradebook.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GradebookRow {
    /// Học viên.
    pub user_id: UserId,
    /// Điểm theo từng item, cùng thứ tự với [`GradebookView::items`];
    /// `None` = chưa có điểm.
    pub grades: Vec<Option<GradeRecord>>,
    /// Tổng hợp theo từng category của khóa học (và nhóm không category nếu
    /// có item không category).
    pub category_grades: Vec<CategoryGradeSummary>,
    /// Điểm cuối khóa học (phần trăm `0..=100`).
    pub final_score: Decimal,
    /// Số hạng mục có điểm (tính trên các item hiển thị).
    pub graded_items: usize,
    /// Số hạng mục chưa có điểm (tính trên các item hiển thị).
    pub missing_items: usize,
}

/// Kết quả API xem gradebook cho teacher hoặc student.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GradebookView {
    /// Khóa học.
    pub course_id: CourseId,
    /// Ai đang xem.
    pub audience: GradebookAudience,
    /// Các category (`student`: chỉ category có item hiển thị).
    pub categories: Vec<GradeCategoryRecord>,
    /// Các hạng mục (`student`: đã lọc item `hidden`).
    pub items: Vec<GradeItemRecord>,
    /// Các dòng điểm: teacher thấy mọi học viên đang ghi danh; student chỉ
    /// thấy chính mình.
    pub rows: Vec<GradebookRow>,
}

// ===========================================================================
// Row mapping và repo
// ===========================================================================

const CATEGORY_COLUMNS: &str = "id, org_id, course_id, name, weight::text as weight, \
    aggregation, position, created_at, updated_at";

const ITEM_COLUMNS: &str = "id, org_id, course_id, category_id, activity_id, name, \
    grade_type, max_points::text as max_points, weight::text as weight, hidden, \
    position, version, created_at, updated_at";

fn aggregation_from_db(raw: &str) -> Result<GradeAggregation, AppError> {
    GradeAggregation::parse(raw).map_err(|error| {
        AppError::internal(tr_fmt(
            Lang::En,
            "assessment.invalid_roodle_grade_category_aggregation_in_db_error",
            &[("error", (error).to_string())],
        ))
    })
}

fn grade_type_from_db(raw: &str) -> Result<GradeType, AppError> {
    GradeType::parse(raw).map_err(|error| {
        AppError::internal(tr_fmt(
            Lang::En,
            "assessment.invalid_roodle_grade_item_grade_type_in_db_error",
            &[("error", (error).to_string())],
        ))
    })
}

fn category_from_row(row: &PgRow) -> Result<GradeCategoryRecord, AppError> {
    Ok(GradeCategoryRecord {
        id: row.get("id"),
        org_id: OrgId::new(row.get("org_id")),
        course_id: CourseId::new(row.get("course_id")),
        name: row.get("name"),
        weight: parse_db_decimal(&row.get::<String, _>("weight"), "grade_category.weight")?,
        aggregation: aggregation_from_db(&row.get::<String, _>("aggregation"))?,
        position: row.get("position"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

fn item_from_row(row: &PgRow) -> Result<GradeItemRecord, AppError> {
    Ok(GradeItemRecord {
        id: row.get("id"),
        org_id: OrgId::new(row.get("org_id")),
        course_id: CourseId::new(row.get("course_id")),
        category_id: row.get("category_id"),
        activity_id: row
            .get::<Option<i64>, _>("activity_id")
            .map(ActivityId::new),
        name: row.get("name"),
        grade_type: grade_type_from_db(&row.get::<String, _>("grade_type"))?,
        max_points: parse_db_decimal(&row.get::<String, _>("max_points"), "grade_item.max_points")?,
        weight: parse_db_decimal(&row.get::<String, _>("weight"), "grade_item.weight")?,
        hidden: row.get("hidden"),
        position: row.get("position"),
        version: row.get("version"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

async fn load_categories(
    conn: &mut PgConnection,
    org_id: OrgId,
    course_id: CourseId,
) -> Result<Vec<GradeCategoryRecord>, AppError> {
    let sql = format!(
        "select {CATEGORY_COLUMNS} from roodle_grade_category \
         where org_id = $1 and course_id = $2 \
         order by position, id"
    );
    let rows = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(course_id.get())
        .fetch_all(&mut *conn)
        .await
        .map_err(|error| map_db_error("find roodle_grade_category", error))?;
    let mut categories = Vec::with_capacity(rows.len());
    for row in rows {
        categories.push(category_from_row(&row)?);
    }
    Ok(categories)
}

async fn load_items(
    conn: &mut PgConnection,
    org_id: OrgId,
    course_id: CourseId,
    include_hidden: bool,
) -> Result<Vec<GradeItemRecord>, AppError> {
    let sql = if include_hidden {
        format!(
            "select {ITEM_COLUMNS} from roodle_grade_item \
             where org_id = $1 and course_id = $2 \
             order by position, id"
        )
    } else {
        format!(
            "select {ITEM_COLUMNS} from roodle_grade_item \
             where org_id = $1 and course_id = $2 and hidden = false \
             order by position, id"
        )
    };
    let rows = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(course_id.get())
        .fetch_all(&mut *conn)
        .await
        .map_err(|error| map_db_error("find roodle_grade_item", error))?;
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        items.push(item_from_row(&row)?);
    }
    Ok(items)
}

async fn load_course_grades(
    conn: &mut PgConnection,
    org_id: OrgId,
    course_id: CourseId,
    only_user: Option<UserId>,
) -> Result<HashMap<(UserId, i64), GradeRecord>, AppError> {
    let columns = GRADE_COLUMNS
        .split(", ")
        .map(|column| format!("g.{column}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = if only_user.is_some() {
        format!(
            "select {columns} from roodle_grade g \
             join roodle_grade_item gi on gi.org_id = g.org_id and gi.id = g.grade_item_id \
             where g.org_id = $1 and gi.course_id = $2 and g.user_id = $3 \
             order by g.grade_item_id, g.id"
        )
    } else {
        format!(
            "select {columns} from roodle_grade g \
             join roodle_grade_item gi on gi.org_id = g.org_id and gi.id = g.grade_item_id \
             where g.org_id = $1 and gi.course_id = $2 \
             order by g.user_id, g.grade_item_id"
        )
    };
    let mut query = sqlx::query(&sql).bind(org_id.get()).bind(course_id.get());
    if let Some(user_id) = only_user {
        query = query.bind(user_id.get());
    }
    let rows = query
        .fetch_all(&mut *conn)
        .await
        .map_err(|error| map_db_error("find roodle_grade by course", error))?;
    let mut by_user_item: HashMap<(UserId, i64), GradeRecord> = HashMap::new();
    for row in rows {
        let grade = grade_from_row(&row)?;
        by_user_item.insert((grade.user_id, grade.grade_item_id), grade);
    }
    Ok(by_user_item)
}

fn score_input(item: &GradeItemRecord, grade: Option<&GradeRecord>) -> GradeScoreInput {
    GradeScoreInput {
        grade_item_id: item.id,
        max_points: item.max_points,
        weight: item.weight,
        score: grade.and_then(|grade| grade.final_score.or(grade.raw_score)),
    }
}

fn build_gradebook_row(
    user_id: UserId,
    categories: &[GradeCategoryRecord],
    items: &[GradeItemRecord],
    all_grades: &HashMap<(UserId, i64), GradeRecord>,
) -> Result<GradebookRow, AppError> {
    let grades: Vec<Option<GradeRecord>> = items
        .iter()
        .map(|item| all_grades.get(&(user_id, item.id)).cloned())
        .collect();

    let mut group_inputs: Vec<CategoryGradeInput> = Vec::new();
    for category in categories {
        let group_items: Vec<GradeScoreInput> = items
            .iter()
            .zip(grades.iter())
            .filter(|(item, _)| item.category_id == Some(category.id))
            .map(|(item, grade)| score_input(item, grade.as_ref()))
            .collect();
        group_inputs.push(CategoryGradeInput {
            category_id: Some(category.id),
            weight: category.weight,
            aggregation: category.aggregation,
            items: group_items,
        });
    }
    let uncategorized: Vec<GradeScoreInput> = items
        .iter()
        .zip(grades.iter())
        .filter(|(item, _)| item.category_id.is_none())
        .map(|(item, grade)| score_input(item, grade.as_ref()))
        .collect();
    if !uncategorized.is_empty() {
        group_inputs.push(CategoryGradeInput {
            category_id: None,
            weight: Decimal::ONE,
            aggregation: GradeAggregation::WeightedSum,
            items: uncategorized,
        });
    }

    let graded_items = grades
        .iter()
        .filter(|grade| {
            grade
                .as_ref()
                .and_then(|grade| grade.final_score.or(grade.raw_score))
                .is_some()
        })
        .count();
    let missing_items = items.len().saturating_sub(graded_items);

    if group_inputs.is_empty() {
        return Ok(GradebookRow {
            user_id,
            grades,
            category_grades: Vec::new(),
            final_score: Decimal::ZERO,
            graded_items: 0,
            missing_items: 0,
        });
    }

    let course = calculate_course_grade(&group_inputs).map_err(|error| {
        AppError::unprocessable(tr_fmt(
            Lang::En,
            "assessment.invalid_gradebook_configuration_error",
            &[("error", (error).to_string())],
        ))
    })?;
    let category_grades = course
        .categories
        .iter()
        .map(|category| CategoryGradeSummary {
            category_id: category.category_id,
            final_score: final_grade_percent(&category.grade),
            graded_items: category.grade.graded_items,
            missing_items: category.grade.missing_items,
        })
        .collect();

    Ok(GradebookRow {
        user_id,
        grades,
        category_grades,
        final_score: course.final_grade.final_score,
        graded_items,
        missing_items,
    })
}

fn normalize_optional_text(
    raw: Option<&str>,
    field: &'static str,
    max_len: usize,
) -> Result<Option<String>, DomainError> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(None),
        Some(text) => {
            if text.chars().count() > max_len {
                return Err(DomainError::invalid_value(
                    field,
                    tr_fmt(
                        Lang::En,
                        "assessment.at_most_max_len_characters",
                        &[("max_len", (max_len).to_string())],
                    ),
                ));
            }
            Ok(Some(text.to_owned()))
        }
    }
}

async fn item_course(
    pool: &PgPool,
    org_id: OrgId,
    grade_item_id: i64,
) -> Result<Option<(CourseId, Decimal)>, AppError> {
    let mut conn = pool
        .acquire()
        .await
        .map_err(|error| infra_err("gradebook.item.acquire", error))?;
    let row = sqlx::query(
        "select course_id, max_points::text as max_points from roodle_grade_item \
         where org_id = $1 and id = $2",
    )
    .bind(org_id.get())
    .bind(grade_item_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|error| map_db_error("find roodle_grade_item", error))?;
    match row {
        None => Ok(None),
        Some(row) => {
            let max_points =
                parse_db_decimal(&row.get::<String, _>("max_points"), "grade_item.max_points")?;
            Ok(Some((CourseId::new(row.get("course_id")), max_points)))
        }
    }
}

async fn ensure_item_references(
    conn: &mut PgConnection,
    org_id: OrgId,
    course_id: CourseId,
    category_id: Option<i64>,
    activity_id: Option<ActivityId>,
) -> Result<(), AppError> {
    if let Some(category_id) = category_id {
        let found: Option<i64> = sqlx::query_scalar(
            "select id from roodle_grade_category \
             where org_id = $1 and course_id = $2 and id = $3",
        )
        .bind(org_id.get())
        .bind(course_id.get())
        .bind(category_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| map_db_error("gradebook.item.category", error))?;
        if found.is_none() {
            return Err(AppError::from(DomainError::invalid_value(
                "category_id",
                tr(
                    Lang::En,
                    "assessment.category_does_not_belong_to_the_course_or_does_not_exist",
                ),
            )));
        }
    }
    if let Some(activity_id) = activity_id {
        let found: Option<i64> = sqlx::query_scalar(
            "select id from roodle_activity \
             where org_id = $1 and id = $2 and course_id = $3 and deleted_at is null",
        )
        .bind(org_id.get())
        .bind(activity_id.get())
        .bind(course_id.get())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| map_db_error("gradebook.item.activity", error))?;
        if found.is_none() {
            return Err(AppError::from(DomainError::invalid_value(
                "activity_id",
                tr(
                    Lang::En,
                    "assessment.activity_does_not_belong_to_the_course_or_does_not_exist",
                ),
            )));
        }
    }
    Ok(())
}

async fn actor_is_grade_manager(
    pool: &PgPool,
    now: DateTime<Utc>,
    ctx: &RequestContext,
    course_id: CourseId,
) -> Result<bool, AppError> {
    match authorize_course_capability(pool, now, ctx, Capability::GradeManage, course_id).await {
        Ok(_) => Ok(true),
        Err(AppError::Forbidden { .. }) => Ok(false),
        Err(other) => Err(other),
    }
}

// ===========================================================================
// Service
// ===========================================================================

struct GradebookServiceInner {
    pool: PgPool,
    clock: Arc<dyn Clock>,
}

/// Service gradebook: category, item, điểm, lịch sử và tổng hợp điểm.
#[derive(Clone)]
pub struct GradebookService {
    inner: Arc<GradebookServiceInner>,
}

impl GradebookService {
    /// Service với đồng hồ hệ thống.
    pub fn new(pool: PgPool) -> Self {
        Self::with_clock(pool, Arc::new(SystemClock))
    }

    /// Service với `Clock` tùy chọn (test tất định).
    pub fn with_clock(pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        Self {
            inner: Arc::new(GradebookServiceInner { pool, clock }),
        }
    }

    /// Pool nội bộ (dùng cho test/service ghép).
    pub fn pool(&self) -> &PgPool {
        &self.inner.pool
    }

    fn now(&self) -> DateTime<Utc> {
        self.inner.clock.now()
    }

    /// Tạo category cho khóa học. Cần `assessment.manage` trên khóa học.
    pub async fn create_category(
        &self,
        ctx: &RequestContext,
        input: CreateGradeCategoryInput,
    ) -> Result<GradeCategoryRecord, AppError> {
        let valid = validate_category_input(&input).map_err(AppError::from)?;
        authorize_course_capability(
            &self.inner.pool,
            self.now(),
            ctx,
            Capability::AssessmentManage,
            valid.course_id,
        )
        .await?;

        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("gradebook.category.acquire", error))?;
        let sql = format!(
            "insert into roodle_grade_category \
               (org_id, course_id, name, weight, aggregation, position) \
             values ($1, $2, $3, $4::numeric, $5, $6) \
             returning {CATEGORY_COLUMNS}"
        );
        let row = sqlx::query(&sql)
            .bind(ctx.org_id.get())
            .bind(valid.course_id.get())
            .bind(&valid.name)
            .bind(valid.weight.to_string())
            .bind(valid.aggregation.as_str())
            .bind(valid.position)
            .fetch_one(&mut *conn)
            .await
            .map_err(|error| map_db_error("insert roodle_grade_category", error))?;
        category_from_row(&row)
    }

    /// Tạo grade item. Cần `assessment.manage` trên khóa học.
    pub async fn create_grade_item(
        &self,
        ctx: &RequestContext,
        input: CreateGradeItemInput,
    ) -> Result<GradeItemRecord, AppError> {
        let valid = validate_grade_item(&input).map_err(AppError::from)?;
        authorize_course_capability(
            &self.inner.pool,
            self.now(),
            ctx,
            Capability::AssessmentManage,
            valid.course_id,
        )
        .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("begin gradebook.item", error))?;
        ensure_item_references(
            &mut tx,
            ctx.org_id,
            valid.course_id,
            valid.category_id,
            valid.activity_id,
        )
        .await?;
        let sql = format!(
            "insert into roodle_grade_item \
               (org_id, course_id, category_id, activity_id, name, grade_type, \
                max_points, weight, hidden, position) \
             values ($1, $2, $3, $4, $5, $6, $7::numeric, $8::numeric, $9, $10) \
             returning {ITEM_COLUMNS}"
        );
        let row = sqlx::query(&sql)
            .bind(ctx.org_id.get())
            .bind(valid.course_id.get())
            .bind(valid.category_id)
            .bind(valid.activity_id.map(ActivityId::get))
            .bind(&valid.name)
            .bind(valid.grade_type.as_str())
            .bind(valid.max_points.to_string())
            .bind(valid.weight.to_string())
            .bind(valid.hidden)
            .bind(valid.position)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| map_db_error("insert roodle_grade_item", error))?;
        let item = item_from_row(&row)?;
        tx.commit()
            .await
            .map_err(|error| infra_err("commit gradebook.item", error))?;
        Ok(item)
    }

    /// Cập nhật grade item với optimistic lock `version`.
    /// Cần `assessment.manage` trên khóa học.
    pub async fn update_grade_item(
        &self,
        ctx: &RequestContext,
        input: UpdateGradeItemInput,
    ) -> Result<GradeItemRecord, AppError> {
        let (course_id, _) = item_course(&self.inner.pool, ctx.org_id, input.grade_item_id)
            .await?
            .ok_or(AppError::NotFound)?;
        authorize_course_capability(
            &self.inner.pool,
            self.now(),
            ctx,
            Capability::AssessmentManage,
            course_id,
        )
        .await?;

        let valid = validate_grade_item(&CreateGradeItemInput {
            course_id,
            category_id: input.category_id,
            activity_id: None,
            name: input.name.clone(),
            grade_type: input.grade_type,
            max_points: input.max_points,
            weight: input.weight,
            hidden: input.hidden,
            position: input.position,
        })
        .map_err(AppError::from)?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("begin gradebook.item.update", error))?;
        ensure_item_references(&mut tx, ctx.org_id, course_id, valid.category_id, None).await?;
        let sql = format!(
            "update roodle_grade_item \
             set category_id = $3, name = $4, grade_type = $5, \
                 max_points = $6::numeric, weight = $7::numeric, \
                 hidden = $8, position = $9, version = version + 1 \
             where org_id = $1 and id = $2 and version = $10 \
             returning {ITEM_COLUMNS}"
        );
        let row = sqlx::query(&sql)
            .bind(ctx.org_id.get())
            .bind(input.grade_item_id)
            .bind(valid.category_id)
            .bind(&valid.name)
            .bind(valid.grade_type.as_str())
            .bind(valid.max_points.to_string())
            .bind(valid.weight.to_string())
            .bind(valid.hidden)
            .bind(valid.position)
            .bind(input.expected_version)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_error("update roodle_grade_item", error))?;
        let Some(row) = row else {
            let current: Option<i32> = sqlx::query_scalar(
                "select version from roodle_grade_item where org_id = $1 and id = $2",
            )
            .bind(ctx.org_id.get())
            .bind(input.grade_item_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_error("find roodle_grade_item version", error))?;
            return match current {
                Some(version) => Err(AppError::conflict(tr_fmt(
                    Lang::En,
                    "assessment.version_conflict_current_version_required_arg0",
                    &[
                        ("version", (version).to_string()),
                        ("arg0", (input.expected_version).to_string()),
                    ],
                ))),
                None => Err(AppError::NotFound),
            };
        };
        let item = item_from_row(&row)?;
        tx.commit()
            .await
            .map_err(|error| infra_err("commit gradebook.item.update", error))?;
        Ok(item)
    }

    /// Nhập hoặc sửa điểm một học viên (`roodle_grade` + `roodle_grade_history`)
    /// với optimistic lock `version`. Cần `grade.manage` trên khóa học.
    pub async fn set_grade(
        &self,
        ctx: &RequestContext,
        input: SetGradeInput,
    ) -> Result<GradeRecord, AppError> {
        let (course_id, max_points) =
            item_course(&self.inner.pool, ctx.org_id, input.grade_item_id)
                .await?
                .ok_or(AppError::NotFound)?;
        let actor = authorize_course_capability(
            &self.inner.pool,
            self.now(),
            ctx,
            Capability::GradeManage,
            course_id,
        )
        .await?;

        if input.score < Decimal::ZERO {
            return Err(AppError::from(DomainError::invalid_value(
                "score",
                tr(Lang::En, "assessment.must_not_be_negative"),
            )));
        }
        if input.score > max_grade_value() {
            return Err(AppError::from(DomainError::invalid_value(
                "score",
                tr_fmt(
                    Lang::En,
                    "assessment.exceeds_arg0",
                    &[("arg0", (max_grade_value()).to_string())],
                ),
            )));
        }
        let score = round_grade(input.score);
        if score > max_points {
            return Err(AppError::from(DomainError::invalid_value(
                "score",
                tr_fmt(
                    Lang::En,
                    "assessment.exceeds_max_points_max_points",
                    &[("max_points", (max_points).to_string())],
                ),
            )));
        }
        let feedback =
            normalize_optional_text(input.feedback.as_deref(), "feedback", MAX_FEEDBACK_LEN)
                .map_err(AppError::from)?;
        let reason = normalize_optional_text(input.reason.as_deref(), "reason", MAX_REASON_LEN)
            .map_err(AppError::from)?;

        let now = self.now();
        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("begin gradebook.set_grade", error))?;

        // Người học phải thuộc đúng tổ chức và có ghi danh trong khóa học.
        let user_ok: Option<i64> = sqlx::query_scalar(
            "select id from roodle_user \
             where org_id = $1 and id = $2 and deleted_at is null",
        )
        .bind(ctx.org_id.get())
        .bind(input.user_id.get())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| map_db_error("gradebook.set_grade.user", error))?;
        if user_ok.is_none() {
            return Err(AppError::from(DomainError::invalid_value(
                "user_id",
                tr(
                    Lang::En,
                    "assessment.user_does_not_belong_to_the_organization_or_does_not_exist",
                ),
            )));
        }
        let enrolled: Option<i64> = sqlx::query_scalar(
            "select id from roodle_enrollment \
             where org_id = $1 and course_id = $2 and user_id = $3",
        )
        .bind(ctx.org_id.get())
        .bind(course_id.get())
        .bind(input.user_id.get())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| map_db_error("gradebook.set_grade.enrollment", error))?;
        if enrolled.is_none() {
            return Err(AppError::from(DomainError::invalid_value(
                "user_id",
                tr(Lang::En, "assessment.user_is_not_enrolled_in_the_course"),
            )));
        }

        let existing =
            load_grade_for_update(&mut *tx, ctx.org_id, input.grade_item_id, input.user_id).await?;

        match (&existing, input.expected_version) {
            (None, None) => {
                let grade_id: i64 = sqlx::query_scalar(
                    "insert into roodle_grade \
                       (org_id, grade_item_id, user_id, raw_score, final_score, \
                        feedback, graded_by, graded_at) \
                     values ($1, $2, $3, $4::numeric, $5::numeric, $6, $7, $8) \
                     returning id",
                )
                .bind(ctx.org_id.get())
                .bind(input.grade_item_id)
                .bind(input.user_id.get())
                .bind(score.to_string())
                .bind(score.to_string())
                .bind(feedback.as_deref())
                .bind(actor.get())
                .bind(now)
                .fetch_one(&mut *tx)
                .await
                .map_err(|error| map_db_error("insert roodle_grade", error))?;
                let default_reason = tr(Lang::En, "assessment.first_grade_entry");
                insert_grade_history(
                    &mut *tx,
                    &GradeHistoryEntry {
                        org_id: ctx.org_id,
                        grade_id,
                        old_raw: None,
                        old_final: None,
                        new_raw: score,
                        new_final: score,
                        changed_by: actor,
                        changed_at: now,
                        reason: Some(reason.as_deref().unwrap_or(&default_reason)),
                    },
                )
                .await?;
            }
            (None, Some(version)) => {
                return Err(AppError::conflict(tr_fmt(
                    Lang::En,
                    "assessment.no_grade_to_update_with_expected_version_version",
                    &[("version", (version).to_string())],
                )));
            }
            (Some(current), None) => {
                return Err(AppError::conflict(tr_fmt(Lang::En, "assessment.grade_already_exists_version_arg0_expected_version_is_required_to_upda", &[("arg0", (current.version).to_string())])));
            }
            (Some(current), Some(expected)) => {
                if current.version != expected {
                    return Err(AppError::conflict(tr_fmt(
                        Lang::En,
                        "assessment.version_conflict_current_arg0_required_arg1",
                        &[
                            ("arg0", (current.version).to_string()),
                            ("arg1", (expected).to_string()),
                        ],
                    )));
                }
                let result = sqlx::query(
                    "update roodle_grade \
                     set raw_score = $3::numeric, final_score = $4::numeric, \
                         feedback = $5, graded_by = $6, graded_at = $7, \
                         version = version + 1 \
                     where org_id = $1 and id = $2 and version = $8",
                )
                .bind(ctx.org_id.get())
                .bind(current.id)
                .bind(score.to_string())
                .bind(score.to_string())
                .bind(feedback.as_deref())
                .bind(actor.get())
                .bind(now)
                .bind(expected)
                .execute(&mut *tx)
                .await
                .map_err(|error| map_db_error("update roodle_grade", error))?;
                if result.rows_affected() != 1 {
                    return Err(AppError::conflict(tr(
                        Lang::En,
                        "assessment.version_conflict_while_updating_grade_modified_concurrently",
                    )));
                }
                let default_reason = tr(Lang::En, "assessment.update_grade");
                insert_grade_history(
                    &mut *tx,
                    &GradeHistoryEntry {
                        org_id: ctx.org_id,
                        grade_id: current.id,
                        old_raw: current.raw_score,
                        old_final: current.final_score,
                        new_raw: score,
                        new_final: score,
                        changed_by: actor,
                        changed_at: now,
                        reason: Some(reason.as_deref().unwrap_or(&default_reason)),
                    },
                )
                .await?;
            }
        }

        let grade = load_grade_row(&mut *tx, ctx.org_id, input.grade_item_id, input.user_id)
            .await?
            .ok_or_else(|| {
                AppError::internal(tr(
                    Lang::En,
                    "assessment.written_roodle_grade_could_not_be_read_back",
                ))
            })?;
        tx.commit()
            .await
            .map_err(|error| infra_err("commit gradebook.set_grade", error))?;
        Ok(grade)
    }

    /// Lịch sử điểm của một `roodle_grade.id` (append-only). Cần `grade.read`
    /// trên khóa học; học viên chỉ đọc được lịch sử của chính mình.
    pub async fn grade_history(
        &self,
        ctx: &RequestContext,
        grade_id: i64,
    ) -> Result<Vec<GradeHistoryRecord>, AppError> {
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("gradebook.history.acquire", error))?;
        let row = sqlx::query(
            "select g.user_id, gi.course_id \
             from roodle_grade g \
             join roodle_grade_item gi on gi.org_id = g.org_id and gi.id = g.grade_item_id \
             where g.org_id = $1 and g.id = $2",
        )
        .bind(ctx.org_id.get())
        .bind(grade_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| map_db_error("find roodle_grade by id", error))?;
        let Some(row) = row else {
            return Err(AppError::NotFound);
        };
        let grade_user = UserId::new(row.get::<i64, _>("user_id"));
        let course_id = CourseId::new(row.get::<i64, _>("course_id"));
        let now = self.now();
        authorize_course_capability(&self.inner.pool, now, ctx, Capability::GradeRead, course_id)
            .await?;
        let actor = ctx.require_actor().map_err(AppError::from)?;
        if actor != grade_user
            && !actor_is_grade_manager(&self.inner.pool, now, ctx, course_id).await?
        {
            return Err(AppError::forbidden(tr(
                Lang::En,
                "assessment.you_may_only_view_your_own_grade_history",
            )));
        }

        let rows = sqlx::query(
            "select id, grade_id, \
                    old_raw_score::text as old_raw_score, \
                    old_final_score::text as old_final_score, \
                    new_raw_score::text as new_raw_score, \
                    new_final_score::text as new_final_score, \
                    changed_by, changed_at, reason \
             from roodle_grade_history \
             where org_id = $1 and grade_id = $2 \
             order by changed_at, id",
        )
        .bind(ctx.org_id.get())
        .bind(grade_id)
        .fetch_all(&mut *conn)
        .await
        .map_err(|error| map_db_error("find roodle_grade_history", error))?;
        let mut history = Vec::with_capacity(rows.len());
        for row in rows {
            history.push(GradeHistoryRecord {
                id: row.get("id"),
                grade_id: row.get("grade_id"),
                old_raw_score: parse_db_decimal_opt(
                    row.get("old_raw_score"),
                    "history.old_raw_score",
                )?,
                old_final_score: parse_db_decimal_opt(
                    row.get("old_final_score"),
                    "history.old_final_score",
                )?,
                new_raw_score: parse_db_decimal_opt(
                    row.get("new_raw_score"),
                    "history.new_raw_score",
                )?,
                new_final_score: parse_db_decimal_opt(
                    row.get("new_final_score"),
                    "history.new_final_score",
                )?,
                changed_by: row.get::<Option<i64>, _>("changed_by").map(UserId::new),
                changed_at: row.get("changed_at"),
                reason: row.get("reason"),
            });
        }
        Ok(history)
    }

    /// API xem gradebook (cùng một hàm cho teacher/student).
    ///
    /// - Người có `grade.manage` trên khóa học: `audience = Teacher`, thấy mọi
    ///   học viên đang ghi danh (`status = 'active'`), mọi category và item
    ///   (kể cả `hidden`).
    /// - Người không có `grade.manage`: cần `grade.read` và ghi danh `active`
    ///   trong khóa học; `audience = Student`, chỉ thấy dòng của chính mình và
    ///   item `hidden` bị lọc bỏ.
    ///
    /// Khóa học không thuộc tổ chức → `404`; thiếu quyền → `403`.
    pub async fn view_gradebook(
        &self,
        ctx: &RequestContext,
        course_id: CourseId,
    ) -> Result<GradebookView, AppError> {
        let now = self.now();
        let teacher = actor_is_grade_manager(&self.inner.pool, now, ctx, course_id).await?;
        authorize_course_capability(&self.inner.pool, now, ctx, Capability::GradeRead, course_id)
            .await?;
        let actor = ctx.require_actor().map_err(AppError::from)?;

        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("gradebook.view.acquire", error))?;
        let all_categories = load_categories(&mut conn, ctx.org_id, course_id).await?;
        let items = load_items(&mut conn, ctx.org_id, course_id, teacher).await?;

        if teacher {
            let grades = load_course_grades(&mut conn, ctx.org_id, course_id, None).await?;
            let user_ids: Vec<i64> = sqlx::query_scalar(
                "select user_id from roodle_enrollment \
                 where org_id = $1 and course_id = $2 and status = 'active' \
                 order by user_id",
            )
            .bind(ctx.org_id.get())
            .bind(course_id.get())
            .fetch_all(&mut *conn)
            .await
            .map_err(|error| map_db_error("gradebook.view.enrollments", error))?;
            let mut rows = Vec::with_capacity(user_ids.len());
            for raw_user_id in user_ids {
                rows.push(build_gradebook_row(
                    UserId::new(raw_user_id),
                    &all_categories,
                    &items,
                    &grades,
                )?);
            }
            Ok(GradebookView {
                course_id,
                audience: GradebookAudience::Teacher,
                categories: all_categories,
                items,
                rows,
            })
        } else {
            let status: Option<String> = sqlx::query_scalar(
                "select status from roodle_enrollment \
                 where org_id = $1 and course_id = $2 and user_id = $3",
            )
            .bind(ctx.org_id.get())
            .bind(course_id.get())
            .bind(actor.get())
            .fetch_optional(&mut *conn)
            .await
            .map_err(|error| map_db_error("gradebook.view.my_enrollment", error))?;
            match status.as_deref() {
                Some("active") => {}
                Some(_) => {
                    return Err(AppError::forbidden(tr(
                        Lang::En,
                        "assessment.course_enrollment_is_not_active",
                    )));
                }
                None => {
                    return Err(AppError::forbidden(tr(
                        Lang::En,
                        "assessment.not_enrolled_in_the_course",
                    )));
                }
            }

            let grades = load_course_grades(&mut conn, ctx.org_id, course_id, Some(actor)).await?;
            // Chỉ giữ category có ít nhất một item hiển thị.
            let visible_category_ids: std::collections::HashSet<i64> =
                items.iter().filter_map(|item| item.category_id).collect();
            let categories: Vec<GradeCategoryRecord> = all_categories
                .into_iter()
                .filter(|category| visible_category_ids.contains(&category.id))
                .collect();
            let row = build_gradebook_row(actor, &categories, &items, &grades)?;
            Ok(GradebookView {
                course_id,
                audience: GradebookAudience::Student,
                categories,
                items,
                rows: vec![row],
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn dec(text: &str) -> Decimal {
        Decimal::from_str(text).unwrap()
    }

    fn item(id: i64, max_points: &str, weight: &str, score: Option<&str>) -> GradeScoreInput {
        GradeScoreInput {
            grade_item_id: id,
            max_points: dec(max_points),
            weight: dec(weight),
            score: score.map(dec),
        }
    }

    #[test]
    fn aggregation_roundtrip_matches_db_constraints() {
        for value in ["weighted_sum", "natural", "mean", "max", "min", "sum"] {
            let parsed = GradeAggregation::parse(value).expect("valid aggregation");
            assert_eq!(parsed.as_str(), value);
        }
        assert!(GradeAggregation::parse("median").is_err());
        for value in ["value", "scale", "letter", "pass_fail", "none"] {
            let parsed = GradeType::parse(value).expect("valid grade_type");
            assert_eq!(parsed.as_str(), value);
        }
        assert!(GradeType::parse("points").is_err());
    }

    #[test]
    fn weighted_sum_exact_decimal() {
        // Item 1: 8/10 = 80% weight 2; item 2: 5/5 = 100% weight 1.
        // (80*2 + 100*1) / 3 = 86.666666... -> 86.6667
        let result = calculate_final_grade(
            &[item(1, "10", "2", Some("8")), item(2, "5", "1", Some("5"))],
            GradeAggregation::WeightedSum,
        )
        .expect("valid");
        assert_eq!(result.graded_items, 2);
        assert_eq!(result.missing_items, 0);
        assert_eq!(result.total_score, dec("13"));
        assert_eq!(result.total_max_points, dec("15"));
        assert_eq!(result.total_weight, dec("3"));
        assert_eq!(result.final_score, dec("86.6667"));
    }

    #[test]
    fn all_aggregations_have_expected_values() {
        let items = [item(1, "10", "1", Some("8")), item(2, "4", "3", Some("2"))];
        // natural = (8+2)/(10+4)*100 = 71.428571 -> 71.4286
        let natural = calculate_final_grade(&items, GradeAggregation::Natural).unwrap();
        assert_eq!(natural.final_score, dec("71.4286"));
        // mean = (80 + 50)/2 = 65
        let mean = calculate_final_grade(&items, GradeAggregation::Mean).unwrap();
        assert_eq!(mean.final_score, dec("65"));
        let max = calculate_final_grade(&items, GradeAggregation::Max).unwrap();
        assert_eq!(max.final_score, dec("80"));
        let min = calculate_final_grade(&items, GradeAggregation::Min).unwrap();
        assert_eq!(min.final_score, dec("50"));
        let sum = calculate_final_grade(&items, GradeAggregation::Sum).unwrap();
        assert_eq!(sum.final_score, dec("10"));
        // sum quy đổi phần trăm = 10/14*100 = 71.428571 -> 71.4286
        assert_eq!(final_grade_percent(&sum), dec("71.4286"));
    }

    #[test]
    fn missing_grade_is_ignored_and_counted() {
        let with_missing = calculate_final_grade(
            &[item(1, "10", "2", Some("8")), item(2, "10", "8", None)],
            GradeAggregation::WeightedSum,
        )
        .unwrap();
        assert_eq!(with_missing.graded_items, 1);
        assert_eq!(with_missing.missing_items, 1);
        assert_eq!(with_missing.final_score, dec("80"));

        let empty =
            calculate_final_grade(&[item(1, "10", "1", None)], GradeAggregation::WeightedSum)
                .unwrap();
        assert_eq!(empty.final_score, Decimal::ZERO);
        assert_eq!(empty.graded_items, 0);
        assert_eq!(empty.missing_items, 1);
    }

    #[test]
    fn zero_weight_item_does_not_contribute_to_weighted_sum() {
        let result = calculate_final_grade(
            &[
                item(1, "10", "1", Some("10")),
                item(2, "10", "0", Some("0")),
            ],
            GradeAggregation::WeightedSum,
        )
        .unwrap();
        assert_eq!(result.final_score, dec("100"));
    }

    #[test]
    fn rejects_invalid_weight_and_score() {
        let negative_weight = calculate_final_grade(
            &[item(1, "10", "-1", Some("5"))],
            GradeAggregation::WeightedSum,
        )
        .expect_err("negative weight must fail");
        assert!(matches!(
            negative_weight,
            DomainError::InvalidValue {
                field: "weight",
                ..
            }
        ));

        let score_over_max = calculate_final_grade(
            &[item(1, "10", "1", Some("11"))],
            GradeAggregation::WeightedSum,
        )
        .expect_err("score exceeding max_points must fail");
        assert!(matches!(
            score_over_max,
            DomainError::InvalidValue { field: "score", .. }
        ));

        let zero_max = calculate_final_grade(
            &[item(1, "0", "1", Some("0"))],
            GradeAggregation::WeightedSum,
        )
        .expect_err("max_points 0 must fail");
        assert!(matches!(
            zero_max,
            DomainError::InvalidValue {
                field: "max_points",
                ..
            }
        ));

        // Tổng trọng số 0 bị từ chối với weighted_sum.
        assert!(
            validate_weight_total(&[dec("0"), dec("0")], GradeAggregation::WeightedSum).is_err()
        );
        assert!(validate_category_weights(&[dec("0")]).is_err());
        assert!(validate_category_weights(&[dec("-1"), dec("2")]).is_err());
        assert_eq!(
            validate_category_weights(&[dec("1.5"), dec("2.5")]).unwrap(),
            dec("4.0")
        );
        // Natural không yêu cầu tổng trọng số > 0.
        assert_eq!(
            validate_weight_total(&[dec("0")], GradeAggregation::Natural).unwrap(),
            Decimal::ZERO
        );
    }

    #[test]
    fn validate_grade_item_input() {
        let base = CreateGradeItemInput {
            course_id: CourseId::new(1),
            category_id: Some(5),
            activity_id: Some(ActivityId::new(7)),
            name: "  Bai tap 1  ".to_string(),
            grade_type: GradeType::Value,
            max_points: dec("10"),
            weight: dec("2"),
            hidden: false,
            position: 0,
        };
        let valid = validate_grade_item(&base).unwrap();
        assert_eq!(valid.name, "Bai tap 1");
        assert_eq!(valid.max_points, dec("10.0000"));
        assert_eq!(valid.weight, dec("2.0000"));

        let mut bad = base.clone();
        bad.weight = dec("-0.5");
        assert!(validate_grade_item(&bad).is_err());

        let mut bad = base.clone();
        bad.max_points = dec("0");
        assert!(validate_grade_item(&bad).is_err());

        let mut bad = base.clone();
        bad.name = "   ".to_string();
        assert!(validate_grade_item(&bad).is_err());

        let mut bad = base.clone();
        bad.position = -1;
        assert!(validate_grade_item(&bad).is_err());

        let mut bad = base;
        bad.category_id = Some(0);
        assert!(validate_grade_item(&bad).is_err());
    }

    #[test]
    fn course_grade_weighted_by_category() {
        let course = calculate_course_grade(&[
            CategoryGradeInput {
                category_id: Some(1),
                weight: dec("2"),
                aggregation: GradeAggregation::WeightedSum,
                items: vec![item(1, "10", "1", Some("9"))], // 90%
            },
            CategoryGradeInput {
                category_id: Some(2),
                weight: dec("1"),
                aggregation: GradeAggregation::Mean,
                items: vec![item(2, "20", "1", Some("10"))], // 50%
            },
            CategoryGradeInput {
                category_id: Some(3),
                weight: dec("1"),
                aggregation: GradeAggregation::Mean,
                items: vec![item(3, "10", "1", None)], // chưa chấm -> bỏ qua
            },
        ])
        .unwrap();
        // (90*2 + 50*1)/3 = 76.666666... -> 76.6667
        assert_eq!(course.final_grade.final_score, dec("76.6667"));
        assert_eq!(course.categories.len(), 3);
        assert_eq!(course.categories[2].grade.graded_items, 0);
    }
}
