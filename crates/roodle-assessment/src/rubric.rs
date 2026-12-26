//! Rubric, chấm điểm theo tiêu chí, feedback và lịch sử điểm
//! (roadmap `rubric-grading`, P4 order 36).
//!
//! Phạm vi:
//! - Bảng mới trong `migrations_core/0007_rubric_grading.sql`:
//!   `roodle_rubric`, `roodle_rubric_criterion`, `roodle_rubric_level`,
//!   `roodle_rubric_grade`, `roodle_feedback`.
//! - Điểm tổng hợp ghi vào `roodle_grade` (0001) và mọi lần tạo/sửa điểm ghi
//!   `roodle_grade_history` (append-only), cùng transaction với
//!   `roodle_rubric_grade`.
//! - Mọi phép tính điểm dùng `rust_decimal::Decimal` (NUMERIC(10,4) trong DB),
//!   làm tròn rõ ràng `MidpointAwayFromZero` về 4 chữ số thập phân. Không dùng
//!   `f32`/`f64` cho điểm.
//! - Sửa điểm dùng optimistic lock qua `roodle_grade.version`:
//!   `expected_version = None` chỉ tạo mới; `Some(v)` yêu cầu version hiện tại
//!   đúng bằng `v`. Hai request sửa đồng thời cùng version: một request thắng,
//!   request còn lại nhận `AppError::Conflict` (409) do `SELECT ... FOR UPDATE`
//!   cộng điều kiện `where version = $expected`.

#![allow(clippy::explicit_auto_deref)]

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use roodle_core::{
    ActivityId, AppError, Capability, Clock, CourseId, DomainError, InfraError, OrgId,
    RequestContext, SubmissionId, SystemClock, UserId,
};
use rust_decimal::prelude::RoundingStrategy;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Row};

use crate::authz::authorize_course_capability;
use roodle_core::i18n::{tr, tr_fmt, Lang};

/// Số chữ số thập phân của điểm (khớp `NUMERIC(10,4)`).
pub const GRADE_SCALE: u32 = 4;

/// Giá trị lớn nhất biểu diễn được trong `NUMERIC(10,4)`.
pub fn max_grade_value() -> Decimal {
    Decimal::new(9_999_999_999, 4)
}

/// Độ dài tối đa của một đoạn feedback.
pub const MAX_FEEDBACK_LEN: usize = 4000;

/// Độ dài tối đa của lý do sửa điểm ghi vào lịch sử.
pub const MAX_REASON_LEN: usize = 500;

/// Làm tròn điểm rõ ràng về 4 chữ số thập phân (half away from zero).
pub fn round_grade(value: Decimal) -> Decimal {
    value.round_dp_with_strategy(GRADE_SCALE, RoundingStrategy::MidpointAwayFromZero)
}

fn ensure_grade_bounds(value: Decimal, field: &'static str) -> Result<Decimal, DomainError> {
    if value < Decimal::ZERO {
        return Err(DomainError::invalid_value(
            field,
            tr(Lang::En, "assessment.must_not_be_negative"),
        ));
    }
    if value > max_grade_value() {
        return Err(DomainError::invalid_value(
            field,
            tr_fmt(
                Lang::En,
                "assessment.exceeds_arg0",
                &[("arg0", (max_grade_value()).to_string())],
            ),
        ));
    }
    Ok(round_grade(value))
}

fn normalize_text(raw: &str, field: &'static str, max_len: usize) -> Result<String, DomainError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DomainError::invalid_value(
            field,
            tr(Lang::En, "common.must_not_be_empty"),
        ));
    }
    if trimmed.chars().count() > max_len {
        return Err(DomainError::invalid_value(
            field,
            tr_fmt(
                Lang::En,
                "assessment.at_most_max_len_characters",
                &[("max_len", (max_len).to_string())],
            ),
        ));
    }
    Ok(trimmed.to_owned())
}

fn normalize_optional(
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

// ===========================================================================
// Kiểu dữ liệu miền
// ===========================================================================

/// Một mức đánh giá trong tiêu chí rubric.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LevelRecord {
    /// ID mức.
    pub id: i64,
    /// Tiêu chí sở hữu.
    pub criterion_id: i64,
    /// Nhãn mức (ví dụ "Tốt", "Đạt").
    pub label: String,
    /// Mô tả chi tiết.
    pub description: Option<String>,
    /// Điểm của mức (Decimal, >= 0).
    pub points: Decimal,
    /// Thứ tự hiển thị.
    pub position: i32,
}

/// Một tiêu chí của rubric.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CriterionRecord {
    /// ID tiêu chí.
    pub id: i64,
    /// Rubric sở hữu.
    pub rubric_id: i64,
    /// Tên tiêu chí.
    pub name: String,
    /// Mô tả.
    pub description: Option<String>,
    /// Thứ tự hiển thị.
    pub position: i32,
    /// Trọng số (Decimal > 0).
    pub weight: Decimal,
    /// Các mức của tiêu chí theo thứ tự.
    pub levels: Vec<LevelRecord>,
}

/// Đầu mục rubric.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RubricRecord {
    /// ID rubric.
    pub id: i64,
    /// Tổ chức sở hữu.
    pub org_id: OrgId,
    /// Khóa học.
    pub course_id: CourseId,
    /// Activity gắn rubric (tùy chọn).
    pub activity_id: Option<ActivityId>,
    /// Tên rubric.
    pub name: String,
    /// Mô tả.
    pub description: Option<String>,
    /// Thang điểm tối đa.
    pub max_points: Decimal,
    /// Khóa lạc quan.
    pub version: i32,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm cập nhật.
    pub updated_at: DateTime<Utc>,
}

/// Rubric đầy đủ kèm tiêu chí và mức.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RubricTree {
    /// Đầu mục rubric.
    pub rubric: RubricRecord,
    /// Tiêu chí theo thứ tự.
    pub criteria: Vec<CriterionRecord>,
}

/// Input tạo một mức.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateLevelInput {
    /// Nhãn mức.
    pub label: String,
    /// Mô tả.
    pub description: Option<String>,
    /// Điểm của mức.
    pub points: Decimal,
}

/// Input tạo một tiêu chí.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateCriterionInput {
    /// Tên tiêu chí.
    pub name: String,
    /// Mô tả.
    pub description: Option<String>,
    /// Trọng số.
    pub weight: Decimal,
    /// Các mức (không rỗng).
    pub levels: Vec<CreateLevelInput>,
}

/// Input tạo rubric.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateRubricInput {
    /// Khóa học sở hữu.
    pub course_id: CourseId,
    /// Activity gắn rubric (tùy chọn, nếu có phải cùng khóa học).
    pub activity_id: Option<ActivityId>,
    /// Tên rubric.
    pub name: String,
    /// Mô tả.
    pub description: Option<String>,
    /// Thang điểm tối đa.
    pub max_points: Decimal,
    /// Tiêu chí (không rỗng).
    pub criteria: Vec<CreateCriterionInput>,
}

/// Mức đã validate.
#[derive(Clone, Debug, PartialEq)]
pub struct ValidatedLevel {
    /// Nhãn đã trim.
    pub label: String,
    /// Mô tả đã trim.
    pub description: Option<String>,
    /// Điểm đã làm tròn 4 chữ số.
    pub points: Decimal,
}

/// Tiêu chí đã validate.
#[derive(Clone, Debug, PartialEq)]
pub struct ValidatedCriterion {
    /// Tên đã trim.
    pub name: String,
    /// Mô tả đã trim.
    pub description: Option<String>,
    /// Trọng số đã làm tròn.
    pub weight: Decimal,
    /// Các mức đã validate.
    pub levels: Vec<ValidatedLevel>,
}

/// Rubric đã validate.
#[derive(Clone, Debug, PartialEq)]
pub struct ValidatedRubricInput {
    /// Khóa học.
    pub course_id: CourseId,
    /// Activity.
    pub activity_id: Option<ActivityId>,
    /// Tên.
    pub name: String,
    /// Mô tả.
    pub description: Option<String>,
    /// Thang điểm tối đa.
    pub max_points: Decimal,
    /// Tiêu chí.
    pub criteria: Vec<ValidatedCriterion>,
}

/// Validate thuần input tạo rubric.
///
/// Đảm bảo: tên không rỗng, `max_points > 0`, mỗi tiêu chí có ít nhất một
/// mức, điểm mức trong `0..=max_points`, và tổng điểm tối đa có thể đạt
/// (tổng `max(level.points) * weight`) không vượt `max_points`.
pub fn validate_create_rubric(
    input: &CreateRubricInput,
) -> Result<ValidatedRubricInput, DomainError> {
    let name = normalize_text(&input.name, "name", 200)?;
    let description = normalize_optional(input.description.as_deref(), "description", 4000)?;
    if input.max_points <= Decimal::ZERO {
        return Err(DomainError::invalid_value(
            "max_points",
            tr(Lang::En, "assessment.must_be_greater_than_0"),
        ));
    }
    let max_points = round_grade(input.max_points);
    if max_points <= Decimal::ZERO {
        return Err(DomainError::invalid_value(
            "max_points",
            tr(
                Lang::En,
                "assessment.must_be_greater_than_0_after_rounding_to_4_decimals",
            ),
        ));
    }
    ensure_grade_bounds(max_points, "max_points")?;
    if input.criteria.is_empty() {
        return Err(DomainError::invalid_value(
            "criteria",
            tr(Lang::En, "assessment.must_have_at_least_one_criterion"),
        ));
    }
    if input.criteria.len() > 50 {
        return Err(DomainError::invalid_value(
            "criteria",
            tr(Lang::En, "assessment.at_most_50_criteria"),
        ));
    }

    let mut criteria = Vec::with_capacity(input.criteria.len());
    let mut max_total = Decimal::ZERO;
    for criterion in &input.criteria {
        let criterion_name = normalize_text(&criterion.name, "criteria.name", 200)?;
        let criterion_description = normalize_optional(
            criterion.description.as_deref(),
            "criteria.description",
            4000,
        )?;
        if criterion.weight <= Decimal::ZERO {
            return Err(DomainError::invalid_value(
                "criteria.weight",
                tr(Lang::En, "assessment.must_be_greater_than_0"),
            ));
        }
        let weight = ensure_grade_bounds(criterion.weight, "criteria.weight")?;
        if criterion.levels.is_empty() {
            return Err(DomainError::invalid_value(
                "criteria.levels",
                tr(
                    Lang::En,
                    "assessment.each_criterion_must_have_at_least_one_level",
                ),
            ));
        }
        if criterion.levels.len() > 20 {
            return Err(DomainError::invalid_value(
                "criteria.levels",
                tr(Lang::En, "assessment.at_most_20_levels_per_criterion"),
            ));
        }
        let mut levels = Vec::with_capacity(criterion.levels.len());
        let mut max_level_points = Decimal::ZERO;
        for level in &criterion.levels {
            let label = normalize_text(&level.label, "levels.label", 200)?;
            let level_description =
                normalize_optional(level.description.as_deref(), "levels.description", 4000)?;
            if level.points < Decimal::ZERO {
                return Err(DomainError::invalid_value(
                    "levels.points",
                    tr(Lang::En, "assessment.must_not_be_negative"),
                ));
            }
            let points = ensure_grade_bounds(level.points, "levels.points")?;
            if points > max_points {
                return Err(DomainError::invalid_value(
                    "levels.points",
                    tr_fmt(
                        Lang::En,
                        "assessment.exceeds_max_points_arg0",
                        &[("arg0", (max_points).to_string())],
                    ),
                ));
            }
            if points > max_level_points {
                max_level_points = points;
            }
            levels.push(ValidatedLevel {
                label,
                description: level_description,
                points,
            });
        }
        let contribution = round_grade(max_level_points * weight);
        max_total = max_total.checked_add(contribution).ok_or_else(|| {
            DomainError::rule_violation(
                "rubric.score",
                tr(Lang::En, "assessment.overflow_while_computing_grade"),
            )
        })?;
        criteria.push(ValidatedCriterion {
            name: criterion_name,
            description: criterion_description,
            weight,
            levels,
        });
    }
    if max_total > max_points {
        return Err(DomainError::invalid_value(
            "criteria",
            tr_fmt(
                Lang::En,
                "assessment.maximum_total_max_total_exceeds_max_points_max_points",
                &[
                    ("max_total", (max_total).to_string()),
                    ("max_points", (max_points).to_string()),
                ],
            ),
        ));
    }
    Ok(ValidatedRubricInput {
        course_id: input.course_id,
        activity_id: input.activity_id,
        name,
        description,
        max_points,
        criteria,
    })
}

/// Lựa chọn mức cho một tiêu chí khi chấm.
#[derive(Clone, Debug, PartialEq)]
pub struct CriterionScoreInput {
    /// Tiêu chí được chấm.
    pub criterion_id: i64,
    /// Mức được chọn (phải thuộc tiêu chí).
    pub level_id: i64,
    /// Nhận xét riêng cho tiêu chí (tùy chọn).
    pub feedback: Option<String>,
}

/// Input chấm/sửa điểm theo rubric.
#[derive(Clone, Debug, PartialEq)]
pub struct RubricGradeInput {
    /// Rubric dùng để chấm.
    pub rubric_id: i64,
    /// `None` = tạo điểm mới (lỗi 409 nếu đã có); `Some(v)` = sửa điểm và yêu
    /// cầu version hiện tại đúng bằng `v` (lệch → 409).
    pub expected_version: Option<i32>,
    /// Điểm từng tiêu chí (phải đủ mọi tiêu chí, không trùng).
    pub scores: Vec<CriterionScoreInput>,
    /// Nhận xét chung (ghi `roodle_grade.feedback` và `roodle_feedback`).
    pub feedback: Option<String>,
    /// Lý do sửa điểm (ghi `roodle_grade_history.reason`).
    pub reason: Option<String>,
}

/// Điểm một tiêu chí đã tính.
#[derive(Clone, Debug, PartialEq)]
pub struct ComputedCriterionScore {
    /// Tiêu chí.
    pub criterion_id: i64,
    /// Mức được chọn.
    pub level_id: i64,
    /// Điểm của mức.
    pub points: Decimal,
    /// Trọng số tiêu chí.
    pub weight: Decimal,
    /// Đóng góp vào tổng (`round(points * weight)`).
    pub contribution: Decimal,
    /// Nhận xét tiêu chí.
    pub feedback: Option<String>,
}

/// Kết quả tính điểm thuần (chưa ghi DB).
#[derive(Clone, Debug, PartialEq)]
pub struct ComputedRubricGrade {
    /// Điểm từng tiêu chí theo thứ tự rubric.
    pub criteria: Vec<ComputedCriterionScore>,
    /// Điểm thô (tổng đóng góp đã làm tròn).
    pub raw_score: Decimal,
    /// Điểm cuối (bằng raw_score; giữ trường riêng cho gradebook).
    pub final_score: Decimal,
}

/// Tính điểm rubric thuần từ cây rubric và lựa chọn mức.
///
/// Kiểm tra: đủ tiêu chí, không trùng/lạ, mức thuộc đúng tiêu chí, điểm mức
/// trong thang `0..=max_points`, tổng điểm <= `max_points`.
pub fn compute_rubric_grade(
    tree: &RubricTree,
    scores: &[CriterionScoreInput],
) -> Result<ComputedRubricGrade, DomainError> {
    let criteria_by_id: HashMap<i64, &CriterionRecord> =
        tree.criteria.iter().map(|c| (c.id, c)).collect();
    let mut chosen: HashMap<i64, &CriterionScoreInput> = HashMap::new();
    for score in scores {
        if !criteria_by_id.contains_key(&score.criterion_id) {
            return Err(DomainError::invalid_value(
                "scores.criterion_id",
                tr_fmt(
                    Lang::En,
                    "assessment.criterion_arg0_does_not_belong_to_the_rubric",
                    &[("arg0", (score.criterion_id).to_string())],
                ),
            ));
        }
        if chosen.insert(score.criterion_id, score).is_some() {
            return Err(DomainError::invalid_value(
                "scores.criterion_id",
                tr_fmt(
                    Lang::En,
                    "assessment.duplicate_criterion_arg0",
                    &[("arg0", (score.criterion_id).to_string())],
                ),
            ));
        }
    }

    let mut computed = Vec::with_capacity(tree.criteria.len());
    let mut total = Decimal::ZERO;
    for criterion in &tree.criteria {
        let Some(score) = chosen.get(&criterion.id) else {
            return Err(DomainError::invalid_value(
                "scores",
                tr_fmt(
                    Lang::En,
                    "assessment.missing_score_for_criterion_arg0",
                    &[("arg0", (criterion.id).to_string())],
                ),
            ));
        };
        let Some(level) = criterion
            .levels
            .iter()
            .find(|level| level.id == score.level_id)
        else {
            return Err(DomainError::invalid_value(
                "scores.level_id",
                tr_fmt(
                    Lang::En,
                    "assessment.level_arg0_does_not_belong_to_criterion_arg1",
                    &[
                        ("arg0", (score.level_id).to_string()),
                        ("arg1", (criterion.id).to_string()),
                    ],
                ),
            ));
        };
        if level.points < Decimal::ZERO || level.points > tree.rubric.max_points {
            return Err(DomainError::invalid_value(
                "levels.points",
                tr_fmt(
                    Lang::En,
                    "assessment.grade_arg0_is_outside_the_scale_0_arg1",
                    &[
                        ("arg0", (level.points).to_string()),
                        ("arg1", (tree.rubric.max_points).to_string()),
                    ],
                ),
            ));
        }
        let contribution = round_grade(level.points * criterion.weight);
        total = total.checked_add(contribution).ok_or_else(|| {
            DomainError::rule_violation(
                "rubric.score",
                tr(Lang::En, "assessment.overflow_while_computing_grade"),
            )
        })?;
        let feedback = normalize_optional(
            score.feedback.as_deref(),
            "scores.feedback",
            MAX_FEEDBACK_LEN,
        )?;
        computed.push(ComputedCriterionScore {
            criterion_id: criterion.id,
            level_id: level.id,
            points: level.points,
            weight: criterion.weight,
            contribution,
            feedback,
        });
    }
    let final_score = round_grade(total);
    if final_score > tree.rubric.max_points {
        return Err(DomainError::rule_violation(
            "rubric.max_points",
            tr_fmt(
                Lang::En,
                "assessment.total_grade_arg0_exceeds_the_scale_arg1",
                &[
                    ("arg0", (final_score).to_string()),
                    ("arg1", (tree.rubric.max_points).to_string()),
                ],
            ),
        ));
    }
    Ok(ComputedRubricGrade {
        criteria: computed,
        raw_score: final_score,
        final_score,
    })
}

/// Dòng điểm theo tiêu chí (`roodle_rubric_grade`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RubricGradeRow {
    /// ID dòng.
    pub id: i64,
    /// Rubric.
    pub rubric_id: i64,
    /// Tiêu chí.
    pub criterion_id: i64,
    /// Bài nộp.
    pub submission_id: SubmissionId,
    /// Mức được chọn.
    pub level_id: Option<i64>,
    /// Điểm của mức.
    pub points: Decimal,
    /// Nhận xét tiêu chí.
    pub feedback: Option<String>,
    /// Người chấm.
    pub graded_by: Option<UserId>,
    /// Thời điểm chấm.
    pub graded_at: DateTime<Utc>,
}

/// Dòng điểm tổng hợp trong gradebook (`roodle_grade`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GradeRecord {
    /// ID điểm.
    pub id: i64,
    /// Tổ chức.
    pub org_id: OrgId,
    /// Grade item.
    pub grade_item_id: i64,
    /// Học viên.
    pub user_id: UserId,
    /// Điểm thô.
    pub raw_score: Option<Decimal>,
    /// Điểm cuối.
    pub final_score: Option<Decimal>,
    /// Nhận xét chung.
    pub feedback: Option<String>,
    /// Người chấm.
    pub graded_by: Option<UserId>,
    /// Thời điểm chấm.
    pub graded_at: Option<DateTime<Utc>>,
    /// Khóa lạc quan (tăng mỗi lần sửa).
    pub version: i32,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm cập nhật.
    pub updated_at: DateTime<Utc>,
}

/// Một dòng lịch sử điểm (`roodle_grade_history`, append-only).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GradeHistoryRecord {
    /// ID dòng lịch sử.
    pub id: i64,
    /// Grade id.
    pub grade_id: i64,
    /// Điểm thô cũ.
    pub old_raw_score: Option<Decimal>,
    /// Điểm cuối cũ.
    pub old_final_score: Option<Decimal>,
    /// Điểm thô mới.
    pub new_raw_score: Option<Decimal>,
    /// Điểm cuối mới.
    pub new_final_score: Option<Decimal>,
    /// Người thay đổi.
    pub changed_by: Option<UserId>,
    /// Thời điểm thay đổi.
    pub changed_at: DateTime<Utc>,
    /// Lý do.
    pub reason: Option<String>,
}

/// Một dòng feedback (`roodle_feedback`, append-only).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FeedbackRecord {
    /// ID feedback.
    pub id: i64,
    /// Bài nộp.
    pub submission_id: SubmissionId,
    /// Người viết.
    pub author_id: Option<UserId>,
    /// Nội dung.
    pub body: String,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
}

/// Kết quả chấm/sửa điểm rubric.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RubricGradeResult {
    /// Điểm tổng hợp trong gradebook.
    pub grade: GradeRecord,
    /// Điểm từng tiêu chí.
    pub criteria: Vec<RubricGradeRow>,
    /// Feedback vừa ghi (nếu có nội dung).
    pub feedback: Option<FeedbackRecord>,
}

// ===========================================================================
// Error mapping và row mapping
// ===========================================================================

pub(crate) fn map_db_error(operation: &'static str, error: sqlx::Error) -> AppError {
    if let sqlx::Error::Database(db) = &error {
        match db.code().as_deref() {
            Some("23505") => {
                return AppError::Conflict {
                    detail: tr_fmt(
                        Lang::En,
                        "common.operation_unique_constraint_violation",
                        &[("operation", (operation).to_string())],
                    ),
                };
            }
            Some("23503") => {
                return AppError::Unprocessable {
                    detail: tr_fmt(
                        Lang::En,
                        "common.operation_invalid_reference",
                        &[("operation", (operation).to_string())],
                    ),
                };
            }
            Some("23514") => {
                return AppError::Unprocessable {
                    detail: tr_fmt(
                        Lang::En,
                        "common.operation_data_constraint_violation",
                        &[("operation", (operation).to_string())],
                    ),
                };
            }
            _ => {}
        }
    }
    AppError::Infra(InfraError::database(operation, error.to_string()))
}

pub(crate) fn infra_err(operation: &'static str, error: sqlx::Error) -> AppError {
    AppError::from(InfraError::database(operation, error.to_string()))
}

pub(crate) fn parse_db_decimal(text: &str, operation: &'static str) -> Result<Decimal, AppError> {
    Decimal::from_str(text).map_err(|error| {
        AppError::internal(tr_fmt(
            Lang::En,
            "assessment.operation_cannot_read_decimal_from_db_error",
            &[
                ("operation", (operation).to_string()),
                ("error", (error).to_string()),
            ],
        ))
    })
}

pub(crate) fn parse_db_decimal_opt(
    text: Option<String>,
    operation: &'static str,
) -> Result<Option<Decimal>, AppError> {
    match text {
        None => Ok(None),
        Some(value) => Ok(Some(parse_db_decimal(&value, operation)?)),
    }
}

const RUBRIC_COLUMNS: &str = "id, org_id, course_id, activity_id, name, description, \
    max_points::text as max_points, version, created_at, updated_at";

pub(crate) const GRADE_COLUMNS: &str = "id, org_id, grade_item_id, user_id, \
    raw_score::text as raw_score, final_score::text as final_score, feedback, \
    graded_by, graded_at, version, created_at, updated_at";

const RUBRIC_GRADE_COLUMNS: &str = "id, rubric_id, criterion_id, submission_id, level_id, \
    points::text as points, feedback, graded_by, graded_at";

fn rubric_from_row(row: &PgRow) -> Result<RubricRecord, AppError> {
    let max_points = parse_db_decimal(&row.get::<String, _>("max_points"), "rubric.max_points")?;
    Ok(RubricRecord {
        id: row.get("id"),
        org_id: OrgId::new(row.get("org_id")),
        course_id: CourseId::new(row.get("course_id")),
        activity_id: row
            .get::<Option<i64>, _>("activity_id")
            .map(ActivityId::new),
        name: row.get("name"),
        description: row.get("description"),
        max_points,
        version: row.get("version"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

pub(crate) fn grade_from_row(row: &PgRow) -> Result<GradeRecord, AppError> {
    Ok(GradeRecord {
        id: row.get("id"),
        org_id: OrgId::new(row.get("org_id")),
        grade_item_id: row.get("grade_item_id"),
        user_id: UserId::new(row.get("user_id")),
        raw_score: parse_db_decimal_opt(row.get("raw_score"), "grade.raw_score")?,
        final_score: parse_db_decimal_opt(row.get("final_score"), "grade.final_score")?,
        feedback: row.get("feedback"),
        graded_by: row.get::<Option<i64>, _>("graded_by").map(UserId::new),
        graded_at: row.get("graded_at"),
        version: row.get("version"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

// ===========================================================================
// Repo (nhận &mut PgConnection từ transaction của service)
// ===========================================================================

async fn load_rubric_tree(
    conn: &mut PgConnection,
    org_id: OrgId,
    rubric_id: i64,
) -> Result<Option<RubricTree>, AppError> {
    let sql = format!("select {RUBRIC_COLUMNS} from roodle_rubric where org_id = $1 and id = $2");
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(rubric_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| map_db_error("find roodle_rubric", error))?;
    let Some(row) = row else {
        return Ok(None);
    };
    let rubric = rubric_from_row(&row)?;

    let criterion_rows = sqlx::query(
        "select id, rubric_id, name, description, position, weight::text as weight \
         from roodle_rubric_criterion \
         where org_id = $1 and rubric_id = $2 \
         order by position, id",
    )
    .bind(org_id.get())
    .bind(rubric_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(|error| map_db_error("find roodle_rubric_criterion", error))?;

    let criterion_ids: Vec<i64> = criterion_rows.iter().map(|row| row.get("id")).collect();
    let level_rows = if criterion_ids.is_empty() {
        Vec::new()
    } else {
        sqlx::query(
            "select id, criterion_id, label, description, \
                    points::text as points, position \
             from roodle_rubric_level \
             where org_id = $1 and criterion_id = any($2) \
             order by criterion_id, position, id",
        )
        .bind(org_id.get())
        .bind(&criterion_ids)
        .fetch_all(&mut *conn)
        .await
        .map_err(|error| map_db_error("find roodle_rubric_level", error))?
    };

    let mut levels_by_criterion: HashMap<i64, Vec<LevelRecord>> = HashMap::new();
    for row in level_rows {
        let criterion_id: i64 = row.get("criterion_id");
        let points = parse_db_decimal(&row.get::<String, _>("points"), "level.points")?;
        levels_by_criterion
            .entry(criterion_id)
            .or_default()
            .push(LevelRecord {
                id: row.get("id"),
                criterion_id,
                label: row.get("label"),
                description: row.get("description"),
                points,
                position: row.get("position"),
            });
    }

    let mut criteria = Vec::with_capacity(criterion_rows.len());
    for row in criterion_rows {
        let id: i64 = row.get("id");
        let weight = parse_db_decimal(&row.get::<String, _>("weight"), "criterion.weight")?;
        criteria.push(CriterionRecord {
            id,
            rubric_id,
            name: row.get("name"),
            description: row.get("description"),
            position: row.get("position"),
            weight,
            levels: levels_by_criterion.remove(&id).unwrap_or_default(),
        });
    }
    Ok(Some(RubricTree { rubric, criteria }))
}

async fn insert_rubric(
    conn: &mut PgConnection,
    org_id: OrgId,
    valid: &ValidatedRubricInput,
) -> Result<i64, AppError> {
    let id: i64 = sqlx::query_scalar(
        "insert into roodle_rubric \
           (org_id, course_id, activity_id, name, description, max_points) \
         values ($1, $2, $3, $4, $5, $6::numeric) \
         returning id",
    )
    .bind(org_id.get())
    .bind(valid.course_id.get())
    .bind(valid.activity_id.map(ActivityId::get))
    .bind(&valid.name)
    .bind(valid.description.as_deref())
    .bind(valid.max_points.to_string())
    .fetch_one(&mut *conn)
    .await
    .map_err(|error| map_db_error("insert roodle_rubric", error))?;

    for (criterion_pos, criterion) in valid.criteria.iter().enumerate() {
        let criterion_id: i64 = sqlx::query_scalar(
            "insert into roodle_rubric_criterion \
               (org_id, rubric_id, name, description, position, weight) \
             values ($1, $2, $3, $4, $5, $6::numeric) \
             returning id",
        )
        .bind(org_id.get())
        .bind(id)
        .bind(&criterion.name)
        .bind(criterion.description.as_deref())
        .bind(criterion_pos as i32)
        .bind(criterion.weight.to_string())
        .fetch_one(&mut *conn)
        .await
        .map_err(|error| map_db_error("insert roodle_rubric_criterion", error))?;

        for (level_pos, level) in criterion.levels.iter().enumerate() {
            sqlx::query(
                "insert into roodle_rubric_level \
                   (org_id, criterion_id, label, description, points, position) \
                 values ($1, $2, $3, $4, $5::numeric, $6)",
            )
            .bind(org_id.get())
            .bind(criterion_id)
            .bind(&level.label)
            .bind(level.description.as_deref())
            .bind(level.points.to_string())
            .bind(level_pos as i32)
            .execute(&mut *conn)
            .await
            .map_err(|error| map_db_error("insert roodle_rubric_level", error))?;
        }
    }
    Ok(id)
}

/// Bối cảnh bài nộp cần cho chấm điểm: người nộp, assignment, khóa học.
struct SubmissionContext {
    user_id: UserId,
    assignment_id: ActivityId,
    course_id: CourseId,
}

async fn find_submission_context(
    conn: &mut PgConnection,
    org_id: OrgId,
    submission_id: SubmissionId,
) -> Result<Option<SubmissionContext>, AppError> {
    let row = sqlx::query(
        "select s.user_id, s.assignment_id, act.course_id \
         from roodle_submission s \
         join roodle_assignment a \
           on a.org_id = s.org_id and a.activity_id = s.assignment_id \
         join roodle_activity act \
           on act.org_id = a.org_id and act.id = a.activity_id \
         where s.org_id = $1 and s.id = $2 and act.deleted_at is null",
    )
    .bind(org_id.get())
    .bind(submission_id.get())
    .fetch_optional(&mut *conn)
    .await
    .map_err(|error| map_db_error("find submission context", error))?;
    Ok(row.map(|row| SubmissionContext {
        user_id: UserId::new(row.get("user_id")),
        assignment_id: ActivityId::new(row.get("assignment_id")),
        course_id: CourseId::new(row.get("course_id")),
    }))
}

pub(crate) async fn load_grade_row(
    conn: &mut PgConnection,
    org_id: OrgId,
    grade_item_id: i64,
    user_id: UserId,
) -> Result<Option<GradeRecord>, AppError> {
    let sql = format!(
        "select {GRADE_COLUMNS} from roodle_grade \
         where org_id = $1 and grade_item_id = $2 and user_id = $3"
    );
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(grade_item_id)
        .bind(user_id.get())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| map_db_error("find roodle_grade", error))?;
    match row {
        None => Ok(None),
        Some(row) => Ok(Some(grade_from_row(&row)?)),
    }
}

pub(crate) async fn load_grade_for_update(
    conn: &mut PgConnection,
    org_id: OrgId,
    grade_item_id: i64,
    user_id: UserId,
) -> Result<Option<GradeRecord>, AppError> {
    let sql = format!(
        "select {GRADE_COLUMNS} from roodle_grade \
         where org_id = $1 and grade_item_id = $2 and user_id = $3 \
         for update"
    );
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(grade_item_id)
        .bind(user_id.get())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| map_db_error("lock roodle_grade", error))?;
    match row {
        None => Ok(None),
        Some(row) => Ok(Some(grade_from_row(&row)?)),
    }
}

/// Dữ liệu một dòng lịch sử điểm cần ghi.
pub(crate) struct GradeHistoryEntry<'a> {
    pub(crate) org_id: OrgId,
    pub(crate) grade_id: i64,
    pub(crate) old_raw: Option<Decimal>,
    pub(crate) old_final: Option<Decimal>,
    pub(crate) new_raw: Decimal,
    pub(crate) new_final: Decimal,
    pub(crate) changed_by: UserId,
    pub(crate) changed_at: DateTime<Utc>,
    pub(crate) reason: Option<&'a str>,
}

pub(crate) async fn insert_grade_history(
    conn: &mut PgConnection,
    entry: &GradeHistoryEntry<'_>,
) -> Result<(), AppError> {
    sqlx::query(
        "insert into roodle_grade_history \
           (org_id, grade_id, old_raw_score, old_final_score, \
            new_raw_score, new_final_score, changed_by, changed_at, reason) \
         values ($1, $2, $3::numeric, $4::numeric, $5::numeric, $6::numeric, $7, $8, $9)",
    )
    .bind(entry.org_id.get())
    .bind(entry.grade_id)
    .bind(entry.old_raw.map(|value| value.to_string()))
    .bind(entry.old_final.map(|value| value.to_string()))
    .bind(entry.new_raw.to_string())
    .bind(entry.new_final.to_string())
    .bind(entry.changed_by.get())
    .bind(entry.changed_at)
    .bind(entry.reason)
    .execute(&mut *conn)
    .await
    .map_err(|error| map_db_error("insert roodle_grade_history", error))?;
    Ok(())
}

async fn upsert_rubric_grade(
    conn: &mut PgConnection,
    org_id: OrgId,
    rubric_id: i64,
    submission_id: SubmissionId,
    score: &ComputedCriterionScore,
    graded_by: UserId,
    graded_at: DateTime<Utc>,
) -> Result<(), AppError> {
    sqlx::query(
        "insert into roodle_rubric_grade \
           (org_id, rubric_id, criterion_id, submission_id, level_id, points, \
            feedback, graded_by, graded_at) \
         values ($1, $2, $3, $4, $5, $6::numeric, $7, $8, $9) \
         on conflict (submission_id, criterion_id) do update set \
           rubric_id = excluded.rubric_id, \
           level_id = excluded.level_id, \
           points = excluded.points, \
           feedback = excluded.feedback, \
           graded_by = excluded.graded_by, \
           graded_at = excluded.graded_at, \
           updated_at = now()",
    )
    .bind(org_id.get())
    .bind(rubric_id)
    .bind(score.criterion_id)
    .bind(submission_id.get())
    .bind(score.level_id)
    .bind(score.points.to_string())
    .bind(score.feedback.as_deref())
    .bind(graded_by.get())
    .bind(graded_at)
    .execute(&mut *conn)
    .await
    .map_err(|error| map_db_error("upsert roodle_rubric_grade", error))?;
    Ok(())
}

async fn load_rubric_grade_rows(
    conn: &mut PgConnection,
    org_id: OrgId,
    submission_id: SubmissionId,
) -> Result<Vec<RubricGradeRow>, AppError> {
    let sql = format!(
        "select {RUBRIC_GRADE_COLUMNS} from roodle_rubric_grade \
         where org_id = $1 and submission_id = $2 \
         order by criterion_id, id"
    );
    let rows = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(submission_id.get())
        .fetch_all(&mut *conn)
        .await
        .map_err(|error| map_db_error("find roodle_rubric_grade", error))?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(RubricGradeRow {
            id: row.get("id"),
            rubric_id: row.get("rubric_id"),
            criterion_id: row.get("criterion_id"),
            submission_id: SubmissionId::new(row.get("submission_id")),
            level_id: row.get("level_id"),
            points: parse_db_decimal(&row.get::<String, _>("points"), "rubric_grade.points")?,
            feedback: row.get("feedback"),
            graded_by: row.get::<Option<i64>, _>("graded_by").map(UserId::new),
            graded_at: row.get("graded_at"),
        });
    }
    Ok(out)
}

async fn insert_feedback(
    conn: &mut PgConnection,
    org_id: OrgId,
    submission_id: SubmissionId,
    author_id: UserId,
    body: &str,
) -> Result<FeedbackRecord, AppError> {
    let row = sqlx::query(
        "insert into roodle_feedback (org_id, submission_id, author_id, body) \
         values ($1, $2, $3, $4) \
         returning id, submission_id, author_id, body, created_at",
    )
    .bind(org_id.get())
    .bind(submission_id.get())
    .bind(author_id.get())
    .bind(body)
    .fetch_one(&mut *conn)
    .await
    .map_err(|error| map_db_error("insert roodle_feedback", error))?;
    Ok(FeedbackRecord {
        id: row.get("id"),
        submission_id: SubmissionId::new(row.get("submission_id")),
        author_id: row.get::<Option<i64>, _>("author_id").map(UserId::new),
        body: row.get("body"),
        created_at: row.get("created_at"),
    })
}

// ===========================================================================
// Service
// ===========================================================================

struct RubricServiceInner {
    pool: PgPool,
    clock: Arc<dyn Clock>,
}

/// Service rubric + chấm điểm + lịch sử điểm.
#[derive(Clone)]
pub struct RubricService {
    inner: Arc<RubricServiceInner>,
}

impl RubricService {
    /// Service với đồng hồ hệ thống.
    pub fn new(pool: PgPool) -> Self {
        Self::with_clock(pool, Arc::new(SystemClock))
    }

    /// Service với `Clock` tùy chọn (test tất định).
    pub fn with_clock(pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        Self {
            inner: Arc::new(RubricServiceInner { pool, clock }),
        }
    }

    fn now(&self) -> DateTime<Utc> {
        self.inner.clock.now()
    }

    /// Tạo rubric kèm tiêu chí và mức. Cần `assessment.manage` trên khóa học.
    pub async fn create_rubric(
        &self,
        ctx: &RequestContext,
        input: CreateRubricInput,
    ) -> Result<RubricTree, AppError> {
        let valid = validate_create_rubric(&input).map_err(AppError::from)?;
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
            .map_err(|error| infra_err("begin rubric.create", error))?;

        if let Some(activity_id) = valid.activity_id {
            let ok: Option<i64> = sqlx::query_scalar(
                "select id from roodle_activity \
                 where org_id = $1 and id = $2 and course_id = $3 and deleted_at is null",
            )
            .bind(ctx.org_id.get())
            .bind(activity_id.get())
            .bind(valid.course_id.get())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_error("rubric.create.activity", error))?;
            if ok.is_none() {
                return Err(AppError::from(DomainError::invalid_value(
                    "activity_id",
                    tr(
                        Lang::En,
                        "assessment.activity_does_not_belong_to_the_course_or_does_not_exist",
                    ),
                )));
            }
        }

        let rubric_id = insert_rubric(&mut tx, ctx.org_id, &valid).await?;
        let tree = load_rubric_tree(&mut tx, ctx.org_id, rubric_id)
            .await?
            .ok_or_else(|| {
                AppError::internal(tr(
                    Lang::En,
                    "assessment.created_rubric_could_not_be_read_back",
                ))
            })?;
        tx.commit()
            .await
            .map_err(|error| infra_err("commit rubric.create", error))?;
        Ok(tree)
    }

    /// Đọc rubric kèm tiêu chí/mức. Cần `assessment.read` trên khóa học.
    pub async fn get_rubric(
        &self,
        ctx: &RequestContext,
        rubric_id: i64,
    ) -> Result<RubricTree, AppError> {
        let tree = {
            let mut conn = self
                .inner
                .pool
                .acquire()
                .await
                .map_err(|error| infra_err("rubric.get.acquire", error))?;
            load_rubric_tree(&mut conn, ctx.org_id, rubric_id)
                .await?
                .ok_or(AppError::NotFound)?
        };
        authorize_course_capability(
            &self.inner.pool,
            self.now(),
            ctx,
            Capability::AssessmentRead,
            tree.rubric.course_id,
        )
        .await?;
        Ok(tree)
    }

    /// Chấm điểm hoặc sửa điểm theo rubric.
    ///
    /// - `expected_version = None`: tạo điểm mới (409 nếu đã có điểm).
    /// - `expected_version = Some(v)`: sửa điểm, yêu cầu version hiện tại = `v`
    ///   (lệch → 409). Ghi `roodle_grade`, `roodle_grade_history`,
    ///   `roodle_rubric_grade` và `roodle_feedback` (nếu có) cùng transaction.
    pub async fn grade_submission(
        &self,
        ctx: &RequestContext,
        submission_id: SubmissionId,
        input: RubricGradeInput,
    ) -> Result<RubricGradeResult, AppError> {
        let actor = ctx.require_actor().map_err(AppError::from)?;

        let (context, tree) = {
            let mut conn = self
                .inner
                .pool
                .acquire()
                .await
                .map_err(|error| infra_err("rubric.grade.acquire", error))?;
            let context = find_submission_context(&mut conn, ctx.org_id, submission_id)
                .await?
                .ok_or(AppError::NotFound)?;
            let tree = load_rubric_tree(&mut conn, ctx.org_id, input.rubric_id)
                .await?
                .ok_or(AppError::NotFound)?;
            (context, tree)
        };

        if tree.rubric.activity_id.is_some()
            && tree.rubric.activity_id != Some(context.assignment_id)
        {
            return Err(AppError::from(DomainError::rule_violation(
                "rubric.activity_id",
                tr(
                    Lang::En,
                    "assessment.rubric_is_not_attached_to_the_assignment_of_the_submission",
                ),
            )));
        }
        authorize_course_capability(
            &self.inner.pool,
            self.now(),
            ctx,
            Capability::GradeManage,
            context.course_id,
        )
        .await?;

        let computed = compute_rubric_grade(&tree, &input.scores).map_err(AppError::from)?;
        let overall_feedback =
            normalize_optional(input.feedback.as_deref(), "feedback", MAX_FEEDBACK_LEN)
                .map_err(AppError::from)?;
        let reason = normalize_optional(input.reason.as_deref(), "reason", MAX_REASON_LEN)
            .map_err(AppError::from)?;
        let now = self.now();

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("begin rubric.grade", error))?;

        // Đọc lại trong transaction để khóa nhất quán với trạng thái mới nhất.
        let context = find_submission_context(&mut *tx, ctx.org_id, submission_id)
            .await?
            .ok_or(AppError::NotFound)?;

        let grade_item_id: Option<i64> = sqlx::query_scalar(
            "select grade_item_id from roodle_assignment \
             where org_id = $1 and activity_id = $2",
        )
        .bind(ctx.org_id.get())
        .bind(context.assignment_id.get())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| map_db_error("rubric.grade.assignment", error))?
        .flatten();
        let Some(grade_item_id) = grade_item_id else {
            return Err(AppError::from(DomainError::rule_violation(
                "assignment.grade_item_id",
                tr(
                    Lang::En,
                    "assessment.assignment_has_no_grade_item_attached_to_record_grades",
                ),
            )));
        };

        let existing =
            load_grade_for_update(&mut *tx, ctx.org_id, grade_item_id, context.user_id).await?;

        let grade_id = match (&existing, input.expected_version) {
            (None, None) => {
                let id: i64 = sqlx::query_scalar(
                    "insert into roodle_grade \
                       (org_id, grade_item_id, user_id, raw_score, final_score, \
                        feedback, graded_by, graded_at) \
                     values ($1, $2, $3, $4::numeric, $5::numeric, $6, $7, $8) \
                     returning id",
                )
                .bind(ctx.org_id.get())
                .bind(grade_item_id)
                .bind(context.user_id.get())
                .bind(computed.raw_score.to_string())
                .bind(computed.final_score.to_string())
                .bind(overall_feedback.as_deref())
                .bind(actor.get())
                .bind(now)
                .fetch_one(&mut *tx)
                .await
                .map_err(|error| map_db_error("insert roodle_grade", error))?;
                let default_reason = tr(Lang::En, "assessment.first_grading");
                insert_grade_history(
                    &mut *tx,
                    &GradeHistoryEntry {
                        org_id: ctx.org_id,
                        grade_id: id,
                        old_raw: None,
                        old_final: None,
                        new_raw: computed.raw_score,
                        new_final: computed.final_score,
                        changed_by: actor,
                        changed_at: now,
                        reason: Some(reason.as_deref().unwrap_or(&default_reason)),
                    },
                )
                .await?;
                id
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
                let old_raw = current.raw_score;
                let old_final = current.final_score;
                let result = sqlx::query(
                    "update roodle_grade \
                     set raw_score = $3::numeric, final_score = $4::numeric, \
                         feedback = $5, graded_by = $6, graded_at = $7, \
                         version = version + 1 \
                     where org_id = $1 and id = $2 and version = $8",
                )
                .bind(ctx.org_id.get())
                .bind(current.id)
                .bind(computed.raw_score.to_string())
                .bind(computed.final_score.to_string())
                .bind(overall_feedback.as_deref())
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
                        old_raw,
                        old_final,
                        new_raw: computed.raw_score,
                        new_final: computed.final_score,
                        changed_by: actor,
                        changed_at: now,
                        reason: Some(reason.as_deref().unwrap_or(&default_reason)),
                    },
                )
                .await?;
                current.id
            }
        };

        for score in &computed.criteria {
            upsert_rubric_grade(
                &mut *tx,
                ctx.org_id,
                tree.rubric.id,
                submission_id,
                score,
                actor,
                now,
            )
            .await?;
        }

        let feedback = match overall_feedback.as_deref() {
            None => None,
            Some(body) => {
                Some(insert_feedback(&mut *tx, ctx.org_id, submission_id, actor, body).await?)
            }
        };

        let grade = load_grade_row(&mut *tx, ctx.org_id, grade_item_id, context.user_id)
            .await?
            .ok_or_else(|| {
                AppError::internal(tr(
                    Lang::En,
                    "assessment.written_roodle_grade_could_not_be_read_back",
                ))
            })?;
        debug_assert_eq!(grade.id, grade_id);
        let criteria = load_rubric_grade_rows(&mut *tx, ctx.org_id, submission_id).await?;

        tx.commit()
            .await
            .map_err(|error| infra_err("commit rubric.grade", error))?;

        Ok(RubricGradeResult {
            grade,
            criteria,
            feedback,
        })
    }

    /// Lịch sử điểm của bài nộp (theo grade item của assignment và người nộp).
    /// Cần `grade.read` trên khóa học.
    pub async fn grade_history(
        &self,
        ctx: &RequestContext,
        submission_id: SubmissionId,
    ) -> Result<Vec<GradeHistoryRecord>, AppError> {
        let context = {
            let mut conn = self
                .inner
                .pool
                .acquire()
                .await
                .map_err(|error| infra_err("rubric.history.acquire", error))?;
            find_submission_context(&mut conn, ctx.org_id, submission_id)
                .await?
                .ok_or(AppError::NotFound)?
        };
        authorize_course_capability(
            &self.inner.pool,
            self.now(),
            ctx,
            Capability::GradeRead,
            context.course_id,
        )
        .await?;

        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("rubric.history.conn", error))?;
        let grade_item_id: Option<i64> = sqlx::query_scalar(
            "select grade_item_id from roodle_assignment \
             where org_id = $1 and activity_id = $2",
        )
        .bind(ctx.org_id.get())
        .bind(context.assignment_id.get())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| map_db_error("rubric.history.assignment", error))?
        .flatten();
        let Some(grade_item_id) = grade_item_id else {
            return Ok(Vec::new());
        };
        let grade_id: Option<i64> = sqlx::query_scalar(
            "select id from roodle_grade \
             where org_id = $1 and grade_item_id = $2 and user_id = $3",
        )
        .bind(ctx.org_id.get())
        .bind(grade_item_id)
        .bind(context.user_id.get())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| map_db_error("rubric.history.grade", error))?;
        let Some(grade_id) = grade_id else {
            return Ok(Vec::new());
        };

        let rows = sqlx::query(
            "select id, grade_id, \
                    old_raw_score::text as old_raw_score, old_final_score::text as old_final_score, \
                    new_raw_score::text as new_raw_score, new_final_score::text as new_final_score, \
                    changed_by, changed_at, reason \
             from roodle_grade_history \
             where org_id = $1 and grade_id = $2 \
             order by changed_at, id",
        )
        .bind(ctx.org_id.get())
        .bind(grade_id)
        .fetch_all(&mut *conn)
        .await
        .map_err(|error| map_db_error("rubric.history.list", error))?;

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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dec(text: &str) -> Decimal {
        Decimal::from_str(text).unwrap()
    }

    fn sample_tree() -> RubricTree {
        RubricTree {
            rubric: RubricRecord {
                id: 1,
                org_id: OrgId::new(1),
                course_id: CourseId::new(1),
                activity_id: Some(ActivityId::new(1)),
                name: "Sample rubric".to_string(),
                description: None,
                max_points: dec("10.0000"),
                version: 1,
                created_at: Utc::now(),
                updated_at: Utc::now(),
            },
            criteria: vec![
                CriterionRecord {
                    id: 11,
                    rubric_id: 1,
                    name: "Content".to_string(),
                    description: None,
                    position: 0,
                    weight: dec("2.0000"),
                    levels: vec![
                        LevelRecord {
                            id: 111,
                            criterion_id: 11,
                            label: "Good".to_string(),
                            description: None,
                            points: dec("3.0000"),
                            position: 0,
                        },
                        LevelRecord {
                            id: 112,
                            criterion_id: 11,
                            label: "Pass".to_string(),
                            description: None,
                            points: dec("1.5000"),
                            position: 1,
                        },
                    ],
                },
                CriterionRecord {
                    id: 12,
                    rubric_id: 1,
                    name: "Presentation".to_string(),
                    description: None,
                    position: 1,
                    weight: dec("1.0000"),
                    levels: vec![
                        LevelRecord {
                            id: 121,
                            criterion_id: 12,
                            label: "Good".to_string(),
                            description: None,
                            points: dec("1.2500"),
                            position: 0,
                        },
                        LevelRecord {
                            id: 122,
                            criterion_id: 12,
                            label: "Pass".to_string(),
                            description: None,
                            points: dec("0.5000"),
                            position: 1,
                        },
                    ],
                },
            ],
        }
    }

    #[test]
    fn decimal_arithmetic_is_exact_not_float() {
        // 0.1 + 0.2 = 0.3 chính xác (f64 cho 0.30000000000000004).
        let a = dec("0.1");
        let b = dec("0.2");
        assert_eq!(a.checked_add(b).unwrap(), dec("0.3"));
        assert_eq!(a.checked_add(b).unwrap().to_string(), "0.3");
        // Theo kieu du lieu diem: Decimal, khong phai f32/f64.
        assert_eq!(
            std::any::type_name::<Decimal>(),
            "rust_decimal::decimal::Decimal"
        );
    }

    #[test]
    fn round_grade_half_away_from_zero() {
        assert_eq!(round_grade(dec("2.50005")), dec("2.5001"));
        assert_eq!(round_grade(dec("2.50004")), dec("2.5000"));
        assert_eq!(round_grade(dec("0.00005")), dec("0.0001"));
        assert_eq!(round_grade(dec("1.23445")), dec("1.2345"));
    }

    #[test]
    fn compute_rubric_grade_exact_weighted_total() {
        let tree = sample_tree();
        let computed = compute_rubric_grade(
            &tree,
            &[
                CriterionScoreInput {
                    criterion_id: 12,
                    level_id: 121,
                    feedback: Some("  clear  ".to_string()),
                },
                CriterionScoreInput {
                    criterion_id: 11,
                    level_id: 112,
                    feedback: None,
                },
            ],
        )
        .expect("valid");
        // 1.5 * 2 = 3.0; 1.25 * 1 = 1.25; tổng 4.25 trong thang 10.
        assert_eq!(computed.criteria[0].criterion_id, 11);
        assert_eq!(computed.criteria[0].contribution, dec("3.0000"));
        assert_eq!(computed.criteria[1].contribution, dec("1.2500"));
        assert_eq!(computed.criteria[1].feedback.as_deref(), Some("clear"));
        assert_eq!(computed.raw_score, dec("4.2500"));
        assert_eq!(computed.final_score, dec("4.2500"));
    }

    #[test]
    fn compute_rubric_grade_rejects_out_of_scale_and_bad_selection() {
        let tree = sample_tree();

        // Thiếu tiêu chí.
        let missing = compute_rubric_grade(
            &tree,
            &[CriterionScoreInput {
                criterion_id: 11,
                level_id: 111,
                feedback: None,
            }],
        )
        .expect_err("missing criterion must fail");
        assert!(matches!(
            missing,
            DomainError::InvalidValue {
                field: "scores",
                ..
            }
        ));

        // Trùng tiêu chí.
        let dup = compute_rubric_grade(
            &tree,
            &[
                CriterionScoreInput {
                    criterion_id: 11,
                    level_id: 111,
                    feedback: None,
                },
                CriterionScoreInput {
                    criterion_id: 11,
                    level_id: 112,
                    feedback: None,
                },
                CriterionScoreInput {
                    criterion_id: 12,
                    level_id: 121,
                    feedback: None,
                },
            ],
        )
        .expect_err("duplicate criterion must fail");
        assert!(matches!(
            dup,
            DomainError::InvalidValue {
                field: "scores.criterion_id",
                ..
            }
        ));

        // Mức thuộc tiêu chí khác.
        let wrong_level = compute_rubric_grade(
            &tree,
            &[
                CriterionScoreInput {
                    criterion_id: 11,
                    level_id: 121,
                    feedback: None,
                },
                CriterionScoreInput {
                    criterion_id: 12,
                    level_id: 121,
                    feedback: None,
                },
            ],
        )
        .expect_err("level from wrong criterion must fail");
        assert!(matches!(
            wrong_level,
            DomainError::InvalidValue {
                field: "scores.level_id",
                ..
            }
        ));

        // Tổng vượt thang điểm max_points.
        let mut tight = sample_tree();
        tight.rubric.max_points = dec("5.0000");
        let over = compute_rubric_grade(
            &tight,
            &[
                CriterionScoreInput {
                    criterion_id: 11,
                    level_id: 111,
                    feedback: None,
                },
                CriterionScoreInput {
                    criterion_id: 12,
                    level_id: 121,
                    feedback: None,
                },
            ],
        )
        .expect_err("exceeding scale must fail");
        assert!(matches!(
            over,
            DomainError::RuleViolation {
                rule: "rubric.max_points",
                ..
            }
        ));
    }

    #[test]
    fn validate_create_rubric_rules() {
        let ok_input = CreateRubricInput {
            course_id: CourseId::new(1),
            activity_id: Some(ActivityId::new(2)),
            name: "  Rubric 1  ".to_string(),
            description: Some("  mo ta  ".to_string()),
            max_points: dec("10"),
            criteria: vec![CreateCriterionInput {
                name: " Criterion 1 ".to_string(),
                description: None,
                weight: dec("1"),
                levels: vec![
                    CreateLevelInput {
                        label: " Good ".to_string(),
                        description: None,
                        points: dec("8"),
                    },
                    CreateLevelInput {
                        label: "Pass".to_string(),
                        description: None,
                        points: dec("5"),
                    },
                ],
            }],
        };
        let valid = validate_create_rubric(&ok_input).expect("valid");
        assert_eq!(valid.name, "Rubric 1");
        assert_eq!(valid.description.as_deref(), Some("mo ta"));
        assert_eq!(valid.criteria[0].levels[0].label, "Good");
        assert_eq!(valid.max_points, dec("10.0000"));

        let mut over_max = ok_input.clone();
        over_max.max_points = dec("5");
        over_max.criteria[0].levels[0].points = dec("4");
        over_max.criteria[0].levels[1].points = dec("2");
        over_max.criteria[0].weight = dec("2"); // 4 * 2 = 8 > 5
        assert!(matches!(
            validate_create_rubric(&over_max),
            Err(DomainError::InvalidValue {
                field: "criteria",
                ..
            })
        ));

        let mut level_too_high = ok_input.clone();
        level_too_high.criteria[0].levels[0].points = dec("11");
        assert!(matches!(
            validate_create_rubric(&level_too_high),
            Err(DomainError::InvalidValue {
                field: "levels.points",
                ..
            })
        ));

        let mut empty_criteria = ok_input.clone();
        empty_criteria.criteria.clear();
        assert!(matches!(
            validate_create_rubric(&empty_criteria),
            Err(DomainError::InvalidValue {
                field: "criteria",
                ..
            })
        ));

        let mut zero_weight = ok_input;
        zero_weight.criteria[0].weight = dec("0");
        assert!(matches!(
            validate_create_rubric(&zero_weight),
            Err(DomainError::InvalidValue {
                field: "criteria.weight",
                ..
            })
        ));
    }
}
