//! Quiz, attempt state machine và chấm điểm deterministic
//! (roadmap `quiz-attempt-state-machine`, P4 order 40).
//!
//! Phạm vi:
//! - Bảng đã có trong `migrations_core/0001_init.sql`: `roodle_quiz`,
//!   `roodle_quiz_question`, `roodle_quiz_attempt`, `roodle_quiz_attempt_question`,
//!   `roodle_quiz_attempt_event` (bước này không thêm migration mới).
//! - State machine attempt: `in_progress -> submitted -> graded`, và
//!   `in_progress -> abandoned`. Chuyển sai trả `DomainError::InvalidTransition`
//!   (409). `graded`/`abandoned` là trạng thái kết thúc.
//! - Unique attempt theo `(quiz_id, user_id, attempt_no)` do DB đảm bảo; service
//!   tính `max(attempt_no) + 1` và map `23505` thành `AppError::Conflict`.
//! - Nộp đồng thời: `submit_attempt` khóa dòng attempt bằng `SELECT ... FOR
//!   UPDATE` rồi kiểm tra trạng thái trong transaction, nên chỉ một request
//!   chuyển được `in_progress -> submitted`; request còn lại nhận 409.
//! - Chấm điểm deterministic bằng `Decimal` (không float) cho 4 qtype core:
//!   [`grade_question`] là hàm thuần, trả điểm trong `[0, max_marks]`.
//! - Hết giờ: `submit_attempt` tự động ghi `submitted_at` tại deadline nếu quá
//!   hạn; worker [`QuizService::sweep_expired_attempts`] chuyển các attempt
//!   `in_progress` quá `started_at + time_limit_secs` sang `submitted` rồi chấm
//!   `graded` (event `attempt.timeout_submitted`).
//! - Audit: mọi mutation ghi `roodle_audit_log`; mọi chuyển trạng thái ghi
//!   append-only `roodle_quiz_attempt_event` trong cùng transaction.
//!
//! Quy ước ADR 0001: service sở hữu transaction, repo nhận `&mut PgConnection`,
//! không có trait `Repository<T>`.

#![allow(clippy::explicit_auto_deref)]

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use roodle_core::{
    ActivityId, AppError, Capability, Clock, CourseId, DomainError, OrgId, RequestContext,
    SystemClock, UserId,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Row};

use crate::authz::authorize_course_capability;
use crate::qbank::{QuestionPayload, QuestionType};
use crate::rubric::{infra_err, map_db_error, parse_db_decimal};
use roodle_core::i18n::{tr, tr_fmt, Lang};

/// Độ dài tối đa của `event_type` theo CHECK trong DB.
pub const MAX_EVENT_TYPE_LEN: usize = 64;

/// Số attempt tối đa worker quét trong một lượt.
pub const DEFAULT_SWEEP_LIMIT: i64 = 100;

// ===========================================================================
// Enum miền
// ===========================================================================

/// Phương thức tổng hợp điểm nhiều attempt, khớp CHECK `roodle_quiz_grading_method_check`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum QuizGradingMethod {
    /// Điểm cao nhất.
    Highest,
    /// Điểm trung bình.
    Average,
    /// Lần đầu.
    First,
    /// Lần cuối.
    Last,
    /// Tổng.
    Sum,
}

impl QuizGradingMethod {
    /// Tất cả giá trị hợp lệ.
    pub const ALL: &'static [Self] = &[
        Self::Highest,
        Self::Average,
        Self::First,
        Self::Last,
        Self::Sum,
    ];

    /// Mã ổn định lưu DB.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Highest => "highest",
            Self::Average => "average",
            Self::First => "first",
            Self::Last => "last",
            Self::Sum => "sum",
        }
    }

    /// Parse mã phương thức; giá trị lạ là `DomainError::InvalidValue`.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        match value.trim() {
            "highest" => Ok(Self::Highest),
            "average" => Ok(Self::Average),
            "first" => Ok(Self::First),
            "last" => Ok(Self::Last),
            "sum" => Ok(Self::Sum),
            other => Err(DomainError::invalid_value(
                "grading_method",
                tr_fmt(
                    Lang::En,
                    "assessment.other_must_be_highest_average_first_last_sum",
                    &[("other", (other).to_string())],
                ),
            )),
        }
    }
}

impl fmt::Display for QuizGradingMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for QuizGradingMethod {
    type Err = DomainError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Trạng thái attempt, khớp CHECK `roodle_quiz_attempt_status_check`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AttemptStatus {
    /// Đang làm bài.
    InProgress,
    /// Đã nộp, chờ chấm.
    Submitted,
    /// Đã chấm điểm.
    Graded,
    /// Bỏ ngang / hết hạn không nộp.
    Abandoned,
}

impl AttemptStatus {
    /// Tất cả trạng thái hợp lệ.
    pub const ALL: &'static [Self] = &[
        Self::InProgress,
        Self::Submitted,
        Self::Graded,
        Self::Abandoned,
    ];

    /// Mã ổn định trong DB/JSON.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InProgress => "in_progress",
            Self::Submitted => "submitted",
            Self::Graded => "graded",
            Self::Abandoned => "abandoned",
        }
    }

    /// Parse mã trạng thái; sai mã là `DomainError::InvalidValue`.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        match value.trim() {
            "in_progress" => Ok(Self::InProgress),
            "submitted" => Ok(Self::Submitted),
            "graded" => Ok(Self::Graded),
            "abandoned" => Ok(Self::Abandoned),
            other => Err(DomainError::invalid_value(
                "status",
                tr_fmt(
                    Lang::En,
                    "assessment.other_must_be_in_progress_submitted_graded_abandoned",
                    &[("other", (other).to_string())],
                ),
            )),
        }
    }
}

impl fmt::Display for AttemptStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AttemptStatus {
    type Err = DomainError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Kiểm tra chuyển trạng thái attempt hợp lệ.
///
/// State machine:
/// - `in_progress -> submitted`
/// - `in_progress -> abandoned`
/// - `submitted -> graded`
///
/// `graded` và `abandoned` là trạng thái kết thúc; mọi chuyển khác trả
/// `DomainError::InvalidTransition` (409).
pub fn ensure_attempt_transition(
    current: AttemptStatus,
    next: AttemptStatus,
) -> Result<(), DomainError> {
    let allowed = matches!(
        (current, next),
        (AttemptStatus::InProgress, AttemptStatus::Submitted)
            | (AttemptStatus::InProgress, AttemptStatus::Abandoned)
            | (AttemptStatus::Submitted, AttemptStatus::Graded)
    );
    if allowed {
        Ok(())
    } else {
        Err(DomainError::invalid_transition(
            "quiz_attempt",
            current.as_str(),
            next.as_str(),
        ))
    }
}

// ===========================================================================
// Chấm điểm deterministic
// ===========================================================================

/// Parse `Decimal` từ giá trị JSON (chuỗi số hoặc số JSON hữu hạn).
fn decimal_from_json(value: &Value) -> Option<Decimal> {
    let text = match value {
        Value::String(text) => text.trim().to_string(),
        Value::Number(number) => number.to_string(),
        _ => return None,
    };
    if text.is_empty() {
        return None;
    }
    let decimal = Decimal::from_str(&text).ok()?;
    if decimal.to_string().bytes().any(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    Some(decimal)
}

/// Chấm một câu hỏi deterministic.
///
/// Quy ước response JSON (mỗi loại là object):
/// - `multichoice`: `{"selected": ["a", "b"]}` (hoặc chuỗi `"a"` cho câu một
///   đáp án). Đúng khi tập lựa chọn chọn **bằng đúng** tập đáp án đúng.
/// - `truefalse`: `{"answer": true|false}`.
/// - `shortanswer`: `{"answer": "..."}`; so khớp sau khi trim, không phân biệt
///   hoa/thường trừ khi `case_sensitive = true`.
/// - `numerical`: `{"answer": "12.5"}` (chuỗi số hoặc số JSON); đúng khi
///   `|answer - đáp án| <= tolerance`.
///
/// Luôn trả điểm trong `[0, max_marks]`: đúng được `max_marks`, sai/thiếu/
/// response sai dạng được `0` (không bao giờ panic hay lỗi). Hàm thuần, cùng
/// input luôn cho cùng output.
pub fn grade_question(
    payload: &QuestionPayload,
    response: Option<&Value>,
    max_marks: Decimal,
) -> Decimal {
    if max_marks <= Decimal::ZERO {
        return Decimal::ZERO;
    }
    let Some(response) = response else {
        return Decimal::ZERO;
    };
    if !response.is_object() {
        return Decimal::ZERO;
    }
    let correct = match payload {
        QuestionPayload::Multichoice(payload) => {
            let mut selected: HashSet<String> = HashSet::new();
            let mut valid_shape = true;
            match response.get("selected") {
                Some(Value::Array(items)) => {
                    for item in items {
                        match item.as_str() {
                            Some(id) => {
                                selected.insert(id.trim().to_string());
                            }
                            None => {
                                valid_shape = false;
                            }
                        }
                    }
                }
                Some(Value::String(id)) => {
                    selected.insert(id.trim().to_string());
                }
                _ => {
                    valid_shape = false;
                }
            }
            let expected: HashSet<String> = payload
                .choices
                .iter()
                .filter(|choice| choice.correct)
                .map(|choice| choice.id.clone())
                .collect();
            valid_shape && !selected.is_empty() && selected == expected
        }
        QuestionPayload::TrueFalse(payload) => {
            response.get("answer").and_then(Value::as_bool) == Some(payload.correct)
        }
        QuestionPayload::ShortAnswer(payload) => {
            match response.get("answer").and_then(Value::as_str) {
                Some(answer) => {
                    let answer = answer.trim();
                    if answer.is_empty() {
                        false
                    } else if payload.case_sensitive {
                        payload
                            .accepted_answers
                            .iter()
                            .any(|accepted| accepted == answer)
                    } else {
                        let answer = answer.to_lowercase();
                        payload
                            .accepted_answers
                            .iter()
                            .any(|accepted| accepted.to_lowercase() == answer)
                    }
                }
                None => false,
            }
        }
        QuestionPayload::Numerical(payload) => match response.get("answer") {
            Some(value) => match decimal_from_json(value) {
                Some(answer) => {
                    let diff = (answer - payload.answer).abs();
                    diff <= payload.tolerance
                }
                None => false,
            },
            None => false,
        },
    };
    if correct {
        max_marks
    } else {
        Decimal::ZERO
    }
}

/// Response đúng chuẩn cho một câu hỏi (dùng cho test và UI gợi ý đáp án).
pub fn correct_response(payload: &QuestionPayload) -> Value {
    match payload {
        QuestionPayload::Multichoice(payload) => {
            let selected: Vec<String> = payload
                .choices
                .iter()
                .filter(|choice| choice.correct)
                .map(|choice| choice.id.clone())
                .collect();
            json!({ "selected": selected })
        }
        QuestionPayload::TrueFalse(payload) => json!({ "answer": payload.correct }),
        QuestionPayload::ShortAnswer(payload) => {
            json!({ "answer": payload.accepted_answers.first().cloned().unwrap_or_default() })
        }
        QuestionPayload::Numerical(payload) => json!({ "answer": payload.answer.to_string() }),
    }
}

// ===========================================================================
// Input + validate thuần
// ===========================================================================

/// Input tạo quiz cho activity kind `quiz` đã có.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateQuizInput {
    /// Activity kind `quiz`.
    pub activity_id: ActivityId,
    /// Giới hạn thời gian (giây), `None` = không giới hạn.
    pub time_limit_secs: Option<i32>,
    /// Số lần làm tối đa, `0` = không giới hạn.
    pub max_attempts: i32,
    /// Phương thức tổng hợp điểm nhiều attempt.
    pub grading_method: QuizGradingMethod,
    /// Xáo thứ tự lựa chọn.
    pub shuffle_answers: bool,
    /// Xáo thứ tự câu hỏi.
    pub shuffle_questions: bool,
    /// Grade item gắn điểm (tùy chọn).
    pub grade_item_id: Option<i64>,
    /// Cấu hình mở rộng (JSON object).
    pub settings: Option<Value>,
}

/// Cấu hình quiz đã validate.
#[derive(Clone, Debug, PartialEq)]
pub struct ValidatedQuizConfig {
    /// Giới hạn thời gian đã kiểm.
    pub time_limit_secs: Option<i32>,
    /// Số lần tối đa.
    pub max_attempts: i32,
    /// Phương thức tổng hợp.
    pub grading_method: QuizGradingMethod,
    /// Xáo lựa chọn.
    pub shuffle_answers: bool,
    /// Xáo câu hỏi.
    pub shuffle_questions: bool,
    /// Grade item.
    pub grade_item_id: Option<i64>,
    /// Settings JSON object chuẩn.
    pub settings: Value,
}

/// Validate thuần cấu hình quiz.
pub fn validate_quiz_config(input: &CreateQuizInput) -> Result<ValidatedQuizConfig, DomainError> {
    if let Some(secs) = input.time_limit_secs {
        if secs <= 0 {
            return Err(DomainError::invalid_value(
                "time_limit_secs",
                tr_fmt(
                    Lang::En,
                    "assessment.secs_must_be_0",
                    &[("secs", (secs).to_string())],
                ),
            ));
        }
    }
    if input.max_attempts < 0 {
        return Err(DomainError::invalid_value(
            "max_attempts",
            tr_fmt(
                Lang::En,
                "assessment.arg0_must_be_0",
                &[("arg0", (input.max_attempts).to_string())],
            ),
        ));
    }
    let settings = match &input.settings {
        Some(value) if value.is_object() => value.clone(),
        Some(_) => {
            return Err(DomainError::invalid_value(
                "settings",
                tr(Lang::En, "common.must_be_a_json_object"),
            ))
        }
        None => json!({}),
    };
    Ok(ValidatedQuizConfig {
        time_limit_secs: input.time_limit_secs,
        max_attempts: input.max_attempts,
        grading_method: input.grading_method,
        shuffle_answers: input.shuffle_answers,
        shuffle_questions: input.shuffle_questions,
        grade_item_id: input.grade_item_id,
        settings,
    })
}

/// Một câu hỏi gán vào quiz với vị trí và điểm tối đa.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuizQuestionInput {
    /// Id câu hỏi trong `roodle_question`.
    pub question_id: i64,
    /// Thứ tự (>= 0).
    pub position: i32,
    /// Điểm tối đa (> 0).
    pub max_marks: Decimal,
}

/// Validate thuần danh sách câu hỏi của quiz.
pub fn validate_quiz_questions(
    inputs: &[QuizQuestionInput],
) -> Result<Vec<QuizQuestionInput>, DomainError> {
    let mut seen: HashSet<i64> = HashSet::new();
    let mut out = Vec::with_capacity(inputs.len());
    for input in inputs {
        if input.question_id <= 0 {
            return Err(DomainError::invalid_value(
                "question_id",
                tr_fmt(
                    Lang::En,
                    "assessment.arg0_must_be_0_2",
                    &[("arg0", (input.question_id).to_string())],
                ),
            ));
        }
        if input.position < 0 {
            return Err(DomainError::invalid_value(
                "position",
                tr_fmt(
                    Lang::En,
                    "assessment.arg0_must_be_0",
                    &[("arg0", (input.position).to_string())],
                ),
            ));
        }
        if input.max_marks <= Decimal::ZERO {
            return Err(DomainError::invalid_value(
                "max_marks",
                tr_fmt(
                    Lang::En,
                    "assessment.arg0_must_be_0_2",
                    &[("arg0", (input.max_marks).to_string())],
                ),
            ));
        }
        if !seen.insert(input.question_id) {
            return Err(DomainError::invalid_value(
                "question_id",
                tr_fmt(
                    Lang::En,
                    "assessment.duplicate_question_arg0",
                    &[("arg0", (input.question_id).to_string())],
                ),
            ));
        }
        out.push(input.clone());
    }
    Ok(out)
}

// ===========================================================================
// Record
// ===========================================================================

/// Quiz gắn với activity (`roodle_quiz`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuizRecord {
    /// Activity id (khóa chính).
    pub activity_id: ActivityId,
    /// Tổ chức.
    pub org_id: OrgId,
    /// Khóa học của activity.
    pub course_id: CourseId,
    /// Giới hạn thời gian (giây).
    pub time_limit_secs: Option<i32>,
    /// Số lần làm tối đa (0 = không giới hạn).
    pub max_attempts: i32,
    /// Phương thức tổng hợp điểm.
    pub grading_method: QuizGradingMethod,
    /// Xáo lựa chọn.
    pub shuffle_answers: bool,
    /// Xáo câu hỏi.
    pub shuffle_questions: bool,
    /// Grade item gắn điểm.
    pub grade_item_id: Option<i64>,
    /// Cấu hình mở rộng.
    pub settings: Value,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm cập nhật.
    pub updated_at: DateTime<Utc>,
}

/// Câu hỏi được gán vào quiz (`roodle_quiz_question`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuizQuestionRecord {
    /// Quiz/activity id.
    pub quiz_id: ActivityId,
    /// Câu hỏi.
    pub question_id: i64,
    /// Tổ chức.
    pub org_id: OrgId,
    /// Thứ tự.
    pub position: i32,
    /// Điểm tối đa.
    pub max_marks: Decimal,
}

/// Một lần làm bài (`roodle_quiz_attempt`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AttemptRecord {
    /// Id attempt.
    pub id: i64,
    /// Tổ chức.
    pub org_id: OrgId,
    /// Quiz/activity id.
    pub quiz_id: ActivityId,
    /// Người làm.
    pub user_id: UserId,
    /// Lần làm thứ mấy.
    pub attempt_no: i32,
    /// Trạng thái.
    pub status: AttemptStatus,
    /// Bắt đầu.
    pub started_at: DateTime<Utc>,
    /// Nộp (bắt buộc khác NULL khi không còn `in_progress`).
    pub submitted_at: Option<DateTime<Utc>>,
    /// Chấm điểm (chỉ khi `graded`).
    pub graded_at: Option<DateTime<Utc>>,
    /// Version optimistic.
    pub version: i32,
    /// Tổng điểm các câu (NULL khi chưa chấm).
    pub total_score: Option<Decimal>,
}

/// Câu hỏi trong một attempt (`roodle_quiz_attempt_question`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AttemptQuestionRecord {
    /// Attempt.
    pub attempt_id: i64,
    /// Thứ tự slot (>= 1).
    pub slot: i32,
    /// Tổ chức.
    pub org_id: OrgId,
    /// Câu hỏi.
    pub question_id: i64,
    /// Loại câu hỏi.
    pub qtype: QuestionType,
    /// Response JSON.
    pub response: Option<Value>,
    /// Điểm câu hỏi.
    pub score: Option<Decimal>,
    /// Chấm lúc.
    pub graded_at: Option<DateTime<Utc>>,
}

/// Sự kiện audit append-only của attempt (`roodle_quiz_attempt_event`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AttemptEventRecord {
    /// Id event.
    pub id: i64,
    /// Tổ chức.
    pub org_id: OrgId,
    /// Attempt.
    pub attempt_id: i64,
    /// Người thực hiện.
    pub user_id: UserId,
    /// Loại event (`attempt.*`).
    pub event_type: String,
    /// Payload JSON.
    pub payload: Value,
    /// Thời điểm.
    pub created_at: DateTime<Utc>,
}

// ===========================================================================
// Hằng SQL + row mapping
// ===========================================================================

const QUIZ_COLUMNS: &str = "q.activity_id, q.org_id, a.course_id, q.time_limit_secs, \
                            q.max_attempts, q.grading_method, q.shuffle_answers, \
                            q.shuffle_questions, q.grade_item_id, q.settings, \
                            q.created_at, q.updated_at";

const ATTEMPT_COLUMNS: &str = "a.id, a.org_id, a.quiz_id, a.user_id, a.attempt_no, \
    a.status, a.started_at, a.submitted_at, a.graded_at, a.version, \
    (select sum(aq.score)::text from roodle_quiz_attempt_question aq \
     where aq.org_id = a.org_id and aq.attempt_id = a.id) as total_score";

const ATTEMPT_QUESTION_COLUMNS: &str = "aq.attempt_id, aq.slot, aq.org_id, aq.question_id, \
    q.qtype, aq.response, aq.score::text as score, aq.graded_at";

const EVENT_COLUMNS: &str = "id, org_id, attempt_id, user_id, event_type, payload, created_at";

fn quiz_from_row(row: &PgRow) -> Result<QuizRecord, AppError> {
    let method: String = row.get("grading_method");
    Ok(QuizRecord {
        activity_id: ActivityId::new(row.get::<i64, _>("activity_id")),
        org_id: OrgId::new(row.get::<i64, _>("org_id")),
        course_id: CourseId::new(row.get::<i64, _>("course_id")),
        time_limit_secs: row.get("time_limit_secs"),
        max_attempts: row.get("max_attempts"),
        grading_method: QuizGradingMethod::parse(&method).map_err(AppError::from)?,
        shuffle_answers: row.get("shuffle_answers"),
        shuffle_questions: row.get("shuffle_questions"),
        grade_item_id: row.get("grade_item_id"),
        settings: row.get("settings"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

fn quiz_question_from_row(row: &PgRow) -> Result<QuizQuestionRecord, AppError> {
    let max_marks_text: String = row.get("max_marks");
    Ok(QuizQuestionRecord {
        quiz_id: ActivityId::new(row.get::<i64, _>("quiz_id")),
        question_id: row.get("question_id"),
        org_id: OrgId::new(row.get::<i64, _>("org_id")),
        position: row.get("position"),
        max_marks: parse_db_decimal(&max_marks_text, "quiz_question.max_marks")?.normalize(),
    })
}

fn attempt_from_row(row: &PgRow) -> Result<AttemptRecord, AppError> {
    let status: String = row.get("status");
    let total_score = match row.get::<Option<String>, _>("total_score") {
        Some(text) => Some(parse_db_decimal(&text, "quiz_attempt.total_score")?.normalize()),
        None => None,
    };
    Ok(AttemptRecord {
        id: row.get("id"),
        org_id: OrgId::new(row.get::<i64, _>("org_id")),
        quiz_id: ActivityId::new(row.get::<i64, _>("quiz_id")),
        user_id: UserId::new(row.get::<i64, _>("user_id")),
        attempt_no: row.get("attempt_no"),
        status: AttemptStatus::parse(&status).map_err(AppError::from)?,
        started_at: row.get("started_at"),
        submitted_at: row.get("submitted_at"),
        graded_at: row.get("graded_at"),
        version: row.get("version"),
        total_score,
    })
}

fn attempt_question_from_row(row: &PgRow) -> Result<AttemptQuestionRecord, AppError> {
    let qtype: String = row.get("qtype");
    let score = match row.get::<Option<String>, _>("score") {
        Some(text) => Some(parse_db_decimal(&text, "attempt_question.score")?.normalize()),
        None => None,
    };
    Ok(AttemptQuestionRecord {
        attempt_id: row.get("attempt_id"),
        slot: row.get("slot"),
        org_id: OrgId::new(row.get::<i64, _>("org_id")),
        question_id: row.get("question_id"),
        qtype: QuestionType::parse(&qtype).map_err(AppError::from)?,
        response: row.get("response"),
        score,
        graded_at: row.get("graded_at"),
    })
}

fn event_from_row(row: &PgRow) -> Result<AttemptEventRecord, AppError> {
    Ok(AttemptEventRecord {
        id: row.get("id"),
        org_id: OrgId::new(row.get::<i64, _>("org_id")),
        attempt_id: row.get("attempt_id"),
        user_id: UserId::new(row.get::<i64, _>("user_id")),
        event_type: row.get("event_type"),
        payload: row.get("payload"),
        created_at: row.get("created_at"),
    })
}

// ===========================================================================
// Helpers nội bộ
// ===========================================================================

#[derive(Clone, Debug)]
struct ActivityInfo {
    course_id: CourseId,
    kind: String,
    status: String,
    visible: bool,
}

async fn load_activity_info(
    conn: &mut PgConnection,
    org_id: OrgId,
    activity_id: ActivityId,
) -> Result<Option<ActivityInfo>, AppError> {
    let row = sqlx::query(
        "select course_id, kind, status, visible from roodle_activity \
         where org_id = $1 and id = $2 and deleted_at is null",
    )
    .bind(org_id.get())
    .bind(activity_id.get())
    .fetch_optional(&mut *conn)
    .await
    .map_err(|error| map_db_error("quiz.load_activity", error))?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(ActivityInfo {
        course_id: CourseId::new(row.get::<i64, _>("course_id")),
        kind: row.get("kind"),
        status: row.get("status"),
        visible: row.get("visible"),
    }))
}

fn ensure_quiz_activity(activity: &ActivityInfo) -> Result<(), DomainError> {
    if activity.kind != "quiz" {
        return Err(DomainError::invalid_value(
            "activity.kind",
            tr_fmt(
                Lang::En,
                "assessment.arg0_must_be_a_quiz",
                &[("arg0", (activity.kind).to_string())],
            ),
        ));
    }
    Ok(())
}

fn ensure_activity_published(activity: &ActivityInfo) -> Result<(), DomainError> {
    if activity.status != "published" || !activity.visible {
        return Err(DomainError::rule_violation(
            "activity.status",
            tr(Lang::En, "assessment.activity_is_unpublished_or_hidden"),
        ));
    }
    Ok(())
}

async fn load_quiz(
    conn: &mut PgConnection,
    org_id: OrgId,
    activity_id: ActivityId,
) -> Result<Option<QuizRecord>, AppError> {
    let sql = format!(
        "select {QUIZ_COLUMNS} from roodle_quiz q \
         join roodle_activity a on a.org_id = q.org_id and a.id = q.activity_id \
         where q.org_id = $1 and q.activity_id = $2 and a.deleted_at is null"
    );
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(activity_id.get())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| map_db_error("quiz.load_quiz", error))?;
    row.as_ref().map(quiz_from_row).transpose()
}

async fn load_attempt(
    conn: &mut PgConnection,
    org_id: OrgId,
    attempt_id: i64,
) -> Result<Option<AttemptRecord>, AppError> {
    let sql = format!(
        "select {ATTEMPT_COLUMNS} from roodle_quiz_attempt a \
         where a.org_id = $1 and a.id = $2"
    );
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(attempt_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| map_db_error("quiz.load_attempt", error))?;
    row.as_ref().map(attempt_from_row).transpose()
}

async fn lock_attempt(
    conn: &mut PgConnection,
    org_id: OrgId,
    attempt_id: i64,
) -> Result<Option<AttemptRecord>, AppError> {
    let sql = format!(
        "select {ATTEMPT_COLUMNS} from roodle_quiz_attempt a \
         where a.org_id = $1 and a.id = $2 for update of a"
    );
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(attempt_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| map_db_error("quiz.lock_attempt", error))?;
    row.as_ref().map(attempt_from_row).transpose()
}

async fn load_attempt_questions(
    conn: &mut PgConnection,
    org_id: OrgId,
    attempt_id: i64,
) -> Result<Vec<AttemptQuestionRecord>, AppError> {
    let sql = format!(
        "select {ATTEMPT_QUESTION_COLUMNS} from roodle_quiz_attempt_question aq \
         join roodle_question q on q.org_id = aq.org_id and q.id = aq.question_id \
         where aq.org_id = $1 and aq.attempt_id = $2 \
         order by aq.slot"
    );
    let rows = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(attempt_id)
        .fetch_all(&mut *conn)
        .await
        .map_err(|error| map_db_error("quiz.load_attempt_questions", error))?;
    rows.iter().map(attempt_question_from_row).collect()
}

async fn list_attempt_events(
    conn: &mut PgConnection,
    org_id: OrgId,
    attempt_id: i64,
) -> Result<Vec<AttemptEventRecord>, AppError> {
    let sql = format!(
        "select {EVENT_COLUMNS} from roodle_quiz_attempt_event \
         where org_id = $1 and attempt_id = $2 order by id"
    );
    let rows = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(attempt_id)
        .fetch_all(&mut *conn)
        .await
        .map_err(|error| map_db_error("quiz.list_attempt_events", error))?;
    rows.iter().map(event_from_row).collect()
}

async fn insert_event(
    conn: &mut PgConnection,
    org_id: OrgId,
    attempt_id: i64,
    user_id: UserId,
    event_type: &str,
    payload: Value,
    at: DateTime<Utc>,
) -> Result<(), AppError> {
    debug_assert!(event_type.len() <= MAX_EVENT_TYPE_LEN);
    sqlx::query(
        "insert into roodle_quiz_attempt_event \
           (org_id, attempt_id, user_id, event_type, payload, created_at) \
         values ($1, $2, $3, $4, $5, $6)",
    )
    .bind(org_id.get())
    .bind(attempt_id)
    .bind(user_id.get())
    .bind(event_type)
    .bind(payload)
    .bind(at)
    .execute(&mut *conn)
    .await
    .map_err(|error| map_db_error("insert roodle_quiz_attempt_event", error))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn insert_audit(
    conn: &mut PgConnection,
    ctx: &RequestContext,
    actor: UserId,
    action: &str,
    entity_type: &str,
    entity_id: i64,
    before: Option<Value>,
    after: Option<Value>,
    at: DateTime<Utc>,
) -> Result<(), AppError> {
    sqlx::query(
        "insert into roodle_audit_log \
           (org_id, actor_id, action, entity_type, entity_id, before, after, \
            request_id, created_at) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(ctx.org_id.get())
    .bind(actor.get())
    .bind(action)
    .bind(entity_type)
    .bind(entity_id)
    .bind(before)
    .bind(after)
    .bind(ctx.request_id)
    .bind(at)
    .execute(&mut *conn)
    .await
    .map_err(|error| infra_err("quiz.audit.insert", error))?;
    Ok(())
}

fn attempt_snapshot(attempt: &AttemptRecord) -> Value {
    json!({
        "quiz_id": attempt.quiz_id.get(),
        "user_id": attempt.user_id.get(),
        "attempt_no": attempt.attempt_no,
        "status": attempt.status.as_str(),
        "version": attempt.version,
    })
}

/// Chấm điểm tất cả câu của attempt trong transaction, cập nhật
/// `roodle_quiz_attempt_question.score` và chuyển attempt sang `graded`.
#[allow(clippy::too_many_arguments)]
async fn grade_attempt_in_tx(
    conn: &mut PgConnection,
    ctx: &RequestContext,
    actor: UserId,
    org_id: OrgId,
    attempt: &AttemptRecord,
    now: DateTime<Utc>,
    auto: bool,
) -> Result<(), AppError> {
    ensure_attempt_transition(attempt.status, AttemptStatus::Graded).map_err(AppError::from)?;

    let sql = "select aq.slot, aq.question_id, aq.response, q.qtype, q.payload, \
                      q.schema_version, coalesce(qq.max_marks, 1)::text as max_marks \
               from roodle_quiz_attempt_question aq \
               join roodle_question q on q.org_id = aq.org_id and q.id = aq.question_id \
               left join roodle_quiz_question qq on qq.org_id = aq.org_id \
                    and qq.quiz_id = $3 and qq.question_id = aq.question_id \
               where aq.org_id = $1 and aq.attempt_id = $2 \
               order by aq.slot";
    let rows = sqlx::query(sql)
        .bind(org_id.get())
        .bind(attempt.id)
        .bind(attempt.quiz_id.get())
        .fetch_all(&mut *conn)
        .await
        .map_err(|error| map_db_error("quiz.grade.load_questions", error))?;

    let mut total_score = Decimal::ZERO;
    let mut max_score = Decimal::ZERO;
    let mut question_count = 0usize;
    let mut slots: Vec<i32> = Vec::with_capacity(rows.len());
    let mut scores: Vec<String> = Vec::with_capacity(rows.len());
    for row in &rows {
        let slot: i32 = row.get("slot");
        let qtype: String = row.get("qtype");
        let payload: Value = row.get("payload");
        let schema_version: i32 = row.get("schema_version");
        let response: Option<Value> = row.get("response");
        let max_marks_text: String = row.get("max_marks");
        let max_marks = parse_db_decimal(&max_marks_text, "quiz_question.max_marks")?.normalize();
        let parsed =
            QuestionPayload::parse(&qtype, schema_version, &payload).map_err(AppError::from)?;
        let score = grade_question(&parsed, response.as_ref(), max_marks).normalize();
        total_score += score;
        max_score += max_marks;
        question_count += 1;
        slots.push(slot);
        scores.push(score.to_string());
    }
    // Ghi điểm mọi câu hỏi của attempt trong một câu lệnh (tránh N+1 khi chấm
    // quiz nhiều câu): ghép mảng slot/score qua unnest.
    if !slots.is_empty() {
        sqlx::query(
            "update roodle_quiz_attempt_question aq \
             set score = v.score::numeric, graded_at = $4 \
             from unnest($1::int[], $2::text[]) as v(slot, score) \
             where aq.org_id = $3 and aq.attempt_id = $5 and aq.slot = v.slot",
        )
        .bind(&slots)
        .bind(&scores)
        .bind(org_id.get())
        .bind(now)
        .bind(attempt.id)
        .execute(&mut *conn)
        .await
        .map_err(|error| map_db_error("quiz.grade.update_questions", error))?;
    }

    sqlx::query(
        "update roodle_quiz_attempt \
         set status = 'graded', graded_at = $3, version = version + 1 \
         where org_id = $1 and id = $2",
    )
    .bind(org_id.get())
    .bind(attempt.id)
    .bind(now)
    .execute(&mut *conn)
    .await
    .map_err(|error| map_db_error("quiz.grade.update_attempt", error))?;

    insert_event(
        conn,
        org_id,
        attempt.id,
        attempt.user_id,
        "attempt.graded",
        json!({
            "attempt_no": attempt.attempt_no,
            "quiz_id": attempt.quiz_id.get(),
            "total_score": total_score.to_string(),
            "max_score": max_score.to_string(),
            "question_count": question_count,
            "auto": auto,
        }),
        now,
    )
    .await?;

    insert_audit(
        conn,
        ctx,
        actor,
        "quiz_attempt.grade",
        "quiz_attempt",
        attempt.id,
        Some(attempt_snapshot(attempt)),
        Some(json!({
            "status": "graded",
            "total_score": total_score.to_string(),
            "max_score": max_score.to_string(),
        })),
        now,
    )
    .await?;

    Ok(())
}

/// `deadline` của attempt nếu quiz có giới hạn thời gian.
fn attempt_deadline(
    started_at: DateTime<Utc>,
    time_limit_secs: Option<i32>,
) -> Option<DateTime<Utc>> {
    time_limit_secs.map(|secs| started_at + Duration::seconds(i64::from(secs)))
}

/// Kiểm tra người dùng đã ghi danh active khóa học.
async fn ensure_enrolled_active(
    conn: &mut PgConnection,
    org_id: OrgId,
    course_id: CourseId,
    user_id: UserId,
) -> Result<(), AppError> {
    let status: Option<String> = sqlx::query_scalar(
        "select status from roodle_enrollment \
         where org_id = $1 and course_id = $2 and user_id = $3",
    )
    .bind(org_id.get())
    .bind(course_id.get())
    .bind(user_id.get())
    .fetch_optional(&mut *conn)
    .await
    .map_err(|error| infra_err("quiz.enrollment", error))?;
    match status.as_deref() {
        Some("active") => Ok(()),
        Some(_) => Err(AppError::forbidden(tr(
            Lang::En,
            "assessment.course_enrollment_is_not_active",
        ))),
        None => Err(AppError::forbidden(tr(
            Lang::En,
            "assessment.user_is_not_enrolled_in_the_course",
        ))),
    }
}

// ===========================================================================
// Service
// ===========================================================================

struct QuizServiceInner {
    pool: PgPool,
    clock: Arc<dyn Clock>,
}

/// Service quiz/attempt/chấm điểm.
#[derive(Clone)]
pub struct QuizService {
    inner: Arc<QuizServiceInner>,
}

impl QuizService {
    /// Service với đồng hồ hệ thống.
    pub fn new(pool: PgPool) -> Self {
        Self::with_clock(pool, Arc::new(SystemClock))
    }

    /// Service với `Clock` tùy chọn (test tất định).
    pub fn with_clock(pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        Self {
            inner: Arc::new(QuizServiceInner { pool, clock }),
        }
    }

    /// Pool nội bộ.
    pub fn pool(&self) -> &PgPool {
        &self.inner.pool
    }

    fn now(&self) -> DateTime<Utc> {
        self.inner.clock.now()
    }

    // -----------------------------------------------------------------------
    // Quiz
    // -----------------------------------------------------------------------

    /// Tạo quiz cho activity kind `quiz`. Cần `assessment.manage` trên khóa học.
    pub async fn create_quiz(
        &self,
        ctx: &RequestContext,
        input: CreateQuizInput,
    ) -> Result<QuizRecord, AppError> {
        let config = validate_quiz_config(&input).map_err(AppError::from)?;
        let now = self.now();

        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("quiz.create.acquire", error))?;
        let activity = load_activity_info(&mut conn, ctx.org_id, input.activity_id)
            .await?
            .ok_or(AppError::NotFound)?;
        drop(conn);
        ensure_quiz_activity(&activity).map_err(AppError::from)?;
        let actor = authorize_course_capability(
            &self.inner.pool,
            now,
            ctx,
            Capability::AssessmentManage,
            activity.course_id,
        )
        .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("quiz.create.begin", error))?;
        sqlx::query(
            "insert into roodle_quiz \
               (activity_id, org_id, time_limit_secs, max_attempts, grading_method, \
                shuffle_answers, shuffle_questions, grade_item_id, settings, \
                created_at, updated_at) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $10)",
        )
        .bind(input.activity_id.get())
        .bind(ctx.org_id.get())
        .bind(config.time_limit_secs)
        .bind(config.max_attempts)
        .bind(config.grading_method.as_str())
        .bind(config.shuffle_answers)
        .bind(config.shuffle_questions)
        .bind(config.grade_item_id)
        .bind(&config.settings)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|error| map_db_error("insert roodle_quiz", error))?;

        let record = load_quiz(&mut *tx, ctx.org_id, input.activity_id)
            .await?
            .ok_or_else(|| {
                AppError::internal(tr(
                    Lang::En,
                    "assessment.created_quiz_could_not_be_read_back",
                ))
            })?;
        insert_audit(
            &mut tx,
            ctx,
            actor,
            "quiz.create",
            "quiz",
            record.activity_id.get(),
            None,
            Some(json!({
                "time_limit_secs": record.time_limit_secs,
                "max_attempts": record.max_attempts,
                "grading_method": record.grading_method.as_str(),
            })),
            now,
        )
        .await?;
        tx.commit()
            .await
            .map_err(|error| infra_err("quiz.create.commit", error))?;
        Ok(record)
    }

    /// Đọc quiz theo activity id. Cần `assessment.read` trên khóa học.
    pub async fn get_quiz(
        &self,
        ctx: &RequestContext,
        activity_id: ActivityId,
    ) -> Result<QuizRecord, AppError> {
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("quiz.get.acquire", error))?;
        let quiz = load_quiz(&mut conn, ctx.org_id, activity_id)
            .await?
            .ok_or(AppError::NotFound)?;
        drop(conn);
        authorize_course_capability(
            &self.inner.pool,
            self.now(),
            ctx,
            Capability::AssessmentRead,
            quiz.course_id,
        )
        .await?;
        Ok(quiz)
    }

    /// Gán danh sách câu hỏi cho quiz (thay thế toàn bộ). Cần `assessment.manage`.
    ///
    /// Trả danh sách câu hỏi theo `(position, question_id)` sau khi ghi.
    pub async fn set_quiz_questions(
        &self,
        ctx: &RequestContext,
        activity_id: ActivityId,
        questions: &[QuizQuestionInput],
    ) -> Result<Vec<QuizQuestionRecord>, AppError> {
        let valid = validate_quiz_questions(questions).map_err(AppError::from)?;
        let now = self.now();
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("quiz.questions.acquire", error))?;
        let activity = load_activity_info(&mut conn, ctx.org_id, activity_id)
            .await?
            .ok_or(AppError::NotFound)?;
        drop(conn);
        ensure_quiz_activity(&activity).map_err(AppError::from)?;
        let actor = authorize_course_capability(
            &self.inner.pool,
            now,
            ctx,
            Capability::AssessmentManage,
            activity.course_id,
        )
        .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("quiz.questions.begin", error))?;
        let exists: bool = sqlx::query_scalar(
            "select exists(select 1 from roodle_quiz where org_id = $1 and activity_id = $2)",
        )
        .bind(ctx.org_id.get())
        .bind(activity_id.get())
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| map_db_error("quiz.questions.exists", error))?;
        if !exists {
            return Err(AppError::NotFound);
        }
        let question_ids: Vec<i64> = valid.iter().map(|input| input.question_id).collect();
        let positions: Vec<i32> = valid.iter().map(|input| input.position).collect();
        let marks: Vec<String> = valid
            .iter()
            .map(|input| input.max_marks.to_string())
            .collect();
        // Kiểm tra mọi câu hỏi tồn tại trong tổ chức bằng một câu lệnh; báo lỗi
        // id đầu tiên thiếu theo đúng thứ tự đầu vào.
        let missing: Option<i64> = sqlx::query_scalar(
            "select t.qid from unnest($2::bigint[]) with ordinality as t(qid, ord) \
             left join roodle_question q \
               on q.org_id = $1 and q.id = t.qid and q.deleted_at is null \
             where q.id is null order by t.ord limit 1",
        )
        .bind(ctx.org_id.get())
        .bind(&question_ids)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| map_db_error("quiz.questions.find_question", error))?;
        if let Some(missing_id) = missing {
            return Err(AppError::from(DomainError::invalid_value(
                "question_id",
                tr_fmt(
                    Lang::En,
                    "assessment.question_missing_id_does_not_exist_in_the_organization",
                    &[("missing_id", (missing_id).to_string())],
                ),
            )));
        }
        sqlx::query("delete from roodle_quiz_question where org_id = $1 and quiz_id = $2")
            .bind(ctx.org_id.get())
            .bind(activity_id.get())
            .execute(&mut *tx)
            .await
            .map_err(|error| map_db_error("quiz.questions.clear", error))?;
        sqlx::query(
            "insert into roodle_quiz_question \
               (quiz_id, question_id, org_id, position, max_marks) \
             select $1, t.qid, $2, t.pos, t.marks::numeric \
             from unnest($3::bigint[], $4::int[], $5::text[]) as t(qid, pos, marks)",
        )
        .bind(activity_id.get())
        .bind(ctx.org_id.get())
        .bind(&question_ids)
        .bind(&positions)
        .bind(&marks)
        .execute(&mut *tx)
        .await
        .map_err(|error| map_db_error("insert roodle_quiz_question", error))?;
        let records = load_quiz_questions(&mut *tx, ctx.org_id, activity_id).await?;
        insert_audit(
            &mut tx,
            ctx,
            actor,
            "quiz.questions.set",
            "quiz",
            activity_id.get(),
            None,
            Some(json!({
                "count": records.len(),
                "question_ids": records.iter().map(|q| q.question_id).collect::<Vec<_>>(),
            })),
            now,
        )
        .await?;
        tx.commit()
            .await
            .map_err(|error| infra_err("quiz.questions.commit", error))?;
        Ok(records)
    }

    /// Liệt kê câu hỏi của quiz. Cần `assessment.read`.
    pub async fn list_quiz_questions(
        &self,
        ctx: &RequestContext,
        activity_id: ActivityId,
    ) -> Result<Vec<QuizQuestionRecord>, AppError> {
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("quiz.questions.list.acquire", error))?;
        let quiz = load_quiz(&mut conn, ctx.org_id, activity_id)
            .await?
            .ok_or(AppError::NotFound)?;
        let records = load_quiz_questions(&mut conn, ctx.org_id, activity_id).await?;
        drop(conn);
        authorize_course_capability(
            &self.inner.pool,
            self.now(),
            ctx,
            Capability::AssessmentRead,
            quiz.course_id,
        )
        .await?;
        Ok(records)
    }

    // -----------------------------------------------------------------------
    // Attempt
    // -----------------------------------------------------------------------

    /// Bắt đầu một attempt mới (`in_progress`), chép câu hỏi thành các slot.
    ///
    /// Chỉ người đã ghi danh active khóa học được làm bài; tôn trọng
    /// `max_attempts` (0 = không giới hạn). Unique `(quiz_id, user_id,
    /// attempt_no)` ở DB đảm bảo hai request đồng thời không tạo trùng.
    pub async fn start_attempt(
        &self,
        ctx: &RequestContext,
        activity_id: ActivityId,
    ) -> Result<AttemptRecord, AppError> {
        let actor = ctx.require_actor().map_err(AppError::from)?;
        let now = self.now();

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("quiz.attempt.start.begin", error))?;
        let activity = load_activity_info(&mut *tx, ctx.org_id, activity_id)
            .await?
            .ok_or(AppError::NotFound)?;
        ensure_quiz_activity(&activity).map_err(AppError::from)?;
        ensure_activity_published(&activity).map_err(AppError::from)?;
        let quiz = load_quiz(&mut *tx, ctx.org_id, activity_id)
            .await?
            .ok_or(AppError::NotFound)?;
        ensure_enrolled_active(&mut *tx, ctx.org_id, quiz.course_id, actor).await?;

        let total: i64 = sqlx::query_scalar(
            "select count(*) from roodle_quiz_attempt \
             where org_id = $1 and quiz_id = $2 and user_id = $3",
        )
        .bind(ctx.org_id.get())
        .bind(activity_id.get())
        .bind(actor.get())
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| map_db_error("quiz.attempt.count", error))?;
        if quiz.max_attempts > 0 && total >= i64::from(quiz.max_attempts) {
            return Err(AppError::from(DomainError::rule_violation(
                "quiz.max_attempts",
                tr(Lang::En, "assessment.no_quiz_attempts_left"),
            )));
        }
        let max_no: Option<i32> = sqlx::query_scalar(
            "select max(attempt_no) from roodle_quiz_attempt \
             where org_id = $1 and quiz_id = $2 and user_id = $3",
        )
        .bind(ctx.org_id.get())
        .bind(activity_id.get())
        .bind(actor.get())
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| map_db_error("quiz.attempt.max_no", error))?;
        let attempt_no = max_no.unwrap_or(0) + 1;

        let question_ids: Vec<i64> = sqlx::query_scalar(
            "select question_id from roodle_quiz_question \
             where org_id = $1 and quiz_id = $2 \
             order by position, question_id",
        )
        .bind(ctx.org_id.get())
        .bind(activity_id.get())
        .fetch_all(&mut *tx)
        .await
        .map_err(|error| map_db_error("quiz.attempt.load_questions", error))?;
        if question_ids.is_empty() {
            return Err(AppError::from(DomainError::rule_violation(
                "quiz.questions",
                tr(Lang::En, "assessment.quiz_has_no_questions"),
            )));
        }

        let attempt_id: i64 = sqlx::query_scalar(
            "insert into roodle_quiz_attempt \
               (org_id, quiz_id, user_id, attempt_no, status, started_at, version) \
             values ($1, $2, $3, $4, 'in_progress', $5, 1) returning id",
        )
        .bind(ctx.org_id.get())
        .bind(activity_id.get())
        .bind(actor.get())
        .bind(attempt_no)
        .bind(now)
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| map_db_error("insert roodle_quiz_attempt", error))?;

        // Chép toàn bộ câu hỏi vào slot bằng một câu lệnh (tránh N+1 khi quiz
        // có nhiều câu hỏi): slot = thứ tự 1..=n theo (position, question_id).
        sqlx::query(
            "insert into roodle_quiz_attempt_question \
               (attempt_id, slot, org_id, question_id) \
             select $1, ord::int, $2, qid \
             from unnest($3::bigint[]) with ordinality as t(qid, ord)",
        )
        .bind(attempt_id)
        .bind(ctx.org_id.get())
        .bind(&question_ids)
        .execute(&mut *tx)
        .await
        .map_err(|error| map_db_error("insert roodle_quiz_attempt_question", error))?;

        insert_event(
            &mut *tx,
            ctx.org_id,
            attempt_id,
            actor,
            "attempt.started",
            json!({
                "attempt_no": attempt_no,
                "quiz_id": activity_id.get(),
                "question_count": question_ids.len(),
            }),
            now,
        )
        .await?;
        insert_audit(
            &mut *tx,
            ctx,
            actor,
            "quiz_attempt.start",
            "quiz_attempt",
            attempt_id,
            None,
            Some(json!({
                "quiz_id": activity_id.get(),
                "attempt_no": attempt_no,
                "status": "in_progress",
            })),
            now,
        )
        .await?;
        let record = load_attempt(&mut *tx, ctx.org_id, attempt_id)
            .await?
            .ok_or_else(|| {
                AppError::internal(tr(
                    Lang::En,
                    "assessment.created_attempt_could_not_be_read_back",
                ))
            })?;
        tx.commit()
            .await
            .map_err(|error| infra_err("quiz.attempt.start.commit", error))?;
        Ok(record)
    }

    /// Lưu câu trả lời cho một slot khi attempt còn `in_progress` và chưa hết giờ.
    ///
    /// `response` phải là JSON object (hoặc `None` để xóa câu trả lời).
    pub async fn save_response(
        &self,
        ctx: &RequestContext,
        attempt_id: i64,
        slot: i32,
        response: Option<Value>,
    ) -> Result<AttemptQuestionRecord, AppError> {
        let actor = ctx.require_actor().map_err(AppError::from)?;
        let now = self.now();
        if let Some(value) = &response {
            if !value.is_object() {
                return Err(AppError::from(DomainError::invalid_value(
                    "response",
                    tr(Lang::En, "common.must_be_a_json_object"),
                )));
            }
        }
        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("quiz.attempt.save.begin", error))?;
        let attempt = lock_attempt(&mut *tx, ctx.org_id, attempt_id)
            .await?
            .ok_or(AppError::NotFound)?;
        if attempt.user_id != actor {
            return Err(AppError::forbidden(tr(
                Lang::En,
                "assessment.only_the_attempt_owner_may_save_answers",
            )));
        }
        if attempt.status != AttemptStatus::InProgress {
            return Err(AppError::from(DomainError::invalid_transition(
                "quiz_attempt",
                attempt.status.as_str(),
                AttemptStatus::InProgress.as_str(),
            )));
        }
        let quiz = load_quiz(&mut *tx, ctx.org_id, attempt.quiz_id)
            .await?
            .ok_or(AppError::NotFound)?;
        if let Some(deadline) = attempt_deadline(attempt.started_at, quiz.time_limit_secs) {
            if now > deadline {
                return Err(AppError::from(DomainError::rule_violation(
                    "quiz.time_limit",
                    tr(Lang::En, "assessment.quiz_time_has_expired"),
                )));
            }
        }
        let updated = sqlx::query(
            "update roodle_quiz_attempt_question set response = $4 \
             where org_id = $1 and attempt_id = $2 and slot = $3",
        )
        .bind(ctx.org_id.get())
        .bind(attempt_id)
        .bind(slot)
        .bind(&response)
        .execute(&mut *tx)
        .await
        .map_err(|error| map_db_error("quiz.attempt.save_response", error))?;
        if updated.rows_affected() == 0 {
            return Err(AppError::NotFound);
        }
        sqlx::query(
            "update roodle_quiz_attempt set version = version + 1 \
             where org_id = $1 and id = $2",
        )
        .bind(ctx.org_id.get())
        .bind(attempt_id)
        .execute(&mut *tx)
        .await
        .map_err(|error| map_db_error("quiz.attempt.save_touch", error))?;
        let sql = format!(
            "select {ATTEMPT_QUESTION_COLUMNS} from roodle_quiz_attempt_question aq \
             join roodle_question q on q.org_id = aq.org_id and q.id = aq.question_id \
             where aq.org_id = $1 and aq.attempt_id = $2 and aq.slot = $3"
        );
        let row = sqlx::query(&sql)
            .bind(ctx.org_id.get())
            .bind(attempt_id)
            .bind(slot)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_error("quiz.attempt.reload_question", error))?
            .ok_or(AppError::NotFound)?;
        let record = attempt_question_from_row(&row)?;
        tx.commit()
            .await
            .map_err(|error| infra_err("quiz.attempt.save.commit", error))?;
        Ok(record)
    }

    /// Nộp bài: `in_progress -> submitted`, khóa attempt bằng `FOR UPDATE` để
    /// chỉ một request nộp thành công.
    ///
    /// Nếu đã quá deadline, `submitted_at` được ghi bằng deadline và event là
    /// `attempt.timeout_submitted` (auto).
    pub async fn submit_attempt(
        &self,
        ctx: &RequestContext,
        attempt_id: i64,
    ) -> Result<AttemptRecord, AppError> {
        let actor = ctx.require_actor().map_err(AppError::from)?;
        let now = self.now();
        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("quiz.attempt.submit.begin", error))?;
        let attempt = lock_attempt(&mut *tx, ctx.org_id, attempt_id)
            .await?
            .ok_or(AppError::NotFound)?;
        if attempt.user_id != actor {
            return Err(AppError::forbidden(tr(
                Lang::En,
                "assessment.only_the_attempt_owner_may_submit",
            )));
        }
        ensure_attempt_transition(attempt.status, AttemptStatus::Submitted)
            .map_err(AppError::from)?;
        let quiz = load_quiz(&mut *tx, ctx.org_id, attempt.quiz_id)
            .await?
            .ok_or(AppError::NotFound)?;
        let deadline = attempt_deadline(attempt.started_at, quiz.time_limit_secs);
        let overdue = deadline.is_some_and(|deadline| now > deadline);
        let submitted_at = match deadline {
            Some(deadline) if now > deadline => deadline,
            _ => now,
        };
        sqlx::query(
            "update roodle_quiz_attempt \
             set status = 'submitted', submitted_at = $3, version = version + 1 \
             where org_id = $1 and id = $2",
        )
        .bind(ctx.org_id.get())
        .bind(attempt_id)
        .bind(submitted_at)
        .execute(&mut *tx)
        .await
        .map_err(|error| map_db_error("quiz.attempt.submit.update", error))?;

        let event_type = if overdue {
            "attempt.timeout_submitted"
        } else {
            "attempt.submitted"
        };
        insert_event(
            &mut *tx,
            ctx.org_id,
            attempt_id,
            actor,
            event_type,
            json!({
                "attempt_no": attempt.attempt_no,
                "quiz_id": attempt.quiz_id.get(),
                "auto": overdue,
                "deadline": deadline.map(|d| d.to_rfc3339()),
            }),
            now,
        )
        .await?;
        insert_audit(
            &mut *tx,
            ctx,
            actor,
            "quiz_attempt.submit",
            "quiz_attempt",
            attempt_id,
            Some(attempt_snapshot(&attempt)),
            Some(json!({
                "status": "submitted",
                "overdue": overdue,
            })),
            now,
        )
        .await?;
        let record = load_attempt(&mut *tx, ctx.org_id, attempt_id)
            .await?
            .ok_or_else(|| {
                AppError::internal(tr(
                    Lang::En,
                    "assessment.submitted_attempt_could_not_be_read_back",
                ))
            })?;
        tx.commit()
            .await
            .map_err(|error| infra_err("quiz.attempt.submit.commit", error))?;
        Ok(record)
    }

    /// Chấm điểm: `submitted -> graded`, deterministic theo từng qtype.
    ///
    /// Người làm bài hoặc người có `grade.manage` trên khóa học được chấm.
    pub async fn grade_attempt(
        &self,
        ctx: &RequestContext,
        attempt_id: i64,
    ) -> Result<AttemptRecord, AppError> {
        let actor = ctx.require_actor().map_err(AppError::from)?;
        let now = self.now();
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("quiz.attempt.grade.acquire", error))?;
        let attempt = load_attempt(&mut conn, ctx.org_id, attempt_id)
            .await?
            .ok_or(AppError::NotFound)?;
        let quiz = load_quiz(&mut conn, ctx.org_id, attempt.quiz_id)
            .await?
            .ok_or(AppError::NotFound)?;
        drop(conn);
        if attempt.user_id != actor {
            authorize_course_capability(
                &self.inner.pool,
                now,
                ctx,
                Capability::GradeManage,
                quiz.course_id,
            )
            .await?;
        }

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("quiz.attempt.grade.begin", error))?;
        let locked = lock_attempt(&mut *tx, ctx.org_id, attempt_id)
            .await?
            .ok_or(AppError::NotFound)?;
        grade_attempt_in_tx(&mut *tx, ctx, actor, ctx.org_id, &locked, now, false).await?;
        let record = load_attempt(&mut *tx, ctx.org_id, attempt_id)
            .await?
            .ok_or_else(|| {
                AppError::internal(tr(
                    Lang::En,
                    "assessment.graded_attempt_could_not_be_read_back",
                ))
            })?;
        tx.commit()
            .await
            .map_err(|error| infra_err("quiz.attempt.grade.commit", error))?;
        Ok(record)
    }

    /// Bỏ ngang attempt (`in_progress -> abandoned`). Chỉ người làm bài.
    pub async fn abandon_attempt(
        &self,
        ctx: &RequestContext,
        attempt_id: i64,
    ) -> Result<AttemptRecord, AppError> {
        let actor = ctx.require_actor().map_err(AppError::from)?;
        let now = self.now();
        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("quiz.attempt.abandon.begin", error))?;
        let attempt = lock_attempt(&mut *tx, ctx.org_id, attempt_id)
            .await?
            .ok_or(AppError::NotFound)?;
        if attempt.user_id != actor {
            return Err(AppError::forbidden(tr(
                Lang::En,
                "assessment.only_the_attempt_owner_may_abandon",
            )));
        }
        ensure_attempt_transition(attempt.status, AttemptStatus::Abandoned)
            .map_err(AppError::from)?;
        sqlx::query(
            "update roodle_quiz_attempt \
             set status = 'abandoned', submitted_at = $3, version = version + 1 \
             where org_id = $1 and id = $2",
        )
        .bind(ctx.org_id.get())
        .bind(attempt_id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|error| map_db_error("quiz.attempt.abandon.update", error))?;
        insert_event(
            &mut *tx,
            ctx.org_id,
            attempt_id,
            actor,
            "attempt.abandoned",
            json!({
                "attempt_no": attempt.attempt_no,
                "quiz_id": attempt.quiz_id.get(),
            }),
            now,
        )
        .await?;
        insert_audit(
            &mut *tx,
            ctx,
            actor,
            "quiz_attempt.abandon",
            "quiz_attempt",
            attempt_id,
            Some(attempt_snapshot(&attempt)),
            Some(json!({ "status": "abandoned" })),
            now,
        )
        .await?;
        let record = load_attempt(&mut *tx, ctx.org_id, attempt_id)
            .await?
            .ok_or_else(|| {
                AppError::internal(tr(
                    Lang::En,
                    "assessment.abandoned_attempt_could_not_be_read_back",
                ))
            })?;
        tx.commit()
            .await
            .map_err(|error| infra_err("quiz.attempt.abandon.commit", error))?;
        Ok(record)
    }

    /// Đọc attempt: người làm bài hoặc người có `assessment.read` trên khóa học.
    pub async fn get_attempt(
        &self,
        ctx: &RequestContext,
        attempt_id: i64,
    ) -> Result<AttemptRecord, AppError> {
        let actor = ctx.require_actor().map_err(AppError::from)?;
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("quiz.attempt.get.acquire", error))?;
        let attempt = load_attempt(&mut conn, ctx.org_id, attempt_id)
            .await?
            .ok_or(AppError::NotFound)?;
        let quiz = load_quiz(&mut conn, ctx.org_id, attempt.quiz_id)
            .await?
            .ok_or(AppError::NotFound)?;
        drop(conn);
        if attempt.user_id != actor {
            authorize_course_capability(
                &self.inner.pool,
                self.now(),
                ctx,
                Capability::AssessmentRead,
                quiz.course_id,
            )
            .await?;
        }
        Ok(attempt)
    }

    /// Danh sách câu hỏi/slot của attempt: người làm hoặc `assessment.read`.
    pub async fn list_attempt_questions(
        &self,
        ctx: &RequestContext,
        attempt_id: i64,
    ) -> Result<Vec<AttemptQuestionRecord>, AppError> {
        let actor = ctx.require_actor().map_err(AppError::from)?;
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("quiz.attempt.questions.acquire", error))?;
        let attempt = load_attempt(&mut conn, ctx.org_id, attempt_id)
            .await?
            .ok_or(AppError::NotFound)?;
        let quiz = load_quiz(&mut conn, ctx.org_id, attempt.quiz_id)
            .await?
            .ok_or(AppError::NotFound)?;
        let records = load_attempt_questions(&mut conn, ctx.org_id, attempt_id).await?;
        drop(conn);
        if attempt.user_id != actor {
            authorize_course_capability(
                &self.inner.pool,
                self.now(),
                ctx,
                Capability::AssessmentRead,
                quiz.course_id,
            )
            .await?;
        }
        Ok(records)
    }

    /// Lịch sử event append-only của attempt: người làm hoặc `assessment.read`.
    pub async fn list_attempt_events(
        &self,
        ctx: &RequestContext,
        attempt_id: i64,
    ) -> Result<Vec<AttemptEventRecord>, AppError> {
        let actor = ctx.require_actor().map_err(AppError::from)?;
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("quiz.attempt.events.acquire", error))?;
        let attempt = load_attempt(&mut conn, ctx.org_id, attempt_id)
            .await?
            .ok_or(AppError::NotFound)?;
        let quiz = load_quiz(&mut conn, ctx.org_id, attempt.quiz_id)
            .await?
            .ok_or(AppError::NotFound)?;
        let events = list_attempt_events(&mut conn, ctx.org_id, attempt_id).await?;
        drop(conn);
        if attempt.user_id != actor {
            authorize_course_capability(
                &self.inner.pool,
                self.now(),
                ctx,
                Capability::AssessmentRead,
                quiz.course_id,
            )
            .await?;
        }
        Ok(events)
    }

    // -----------------------------------------------------------------------
    // Worker hết giờ
    // -----------------------------------------------------------------------

    /// Quét attempt `in_progress` đã quá `started_at + time_limit_secs` của
    /// quiz, chuyển sang `submitted` (tại deadline) rồi chấm `graded`.
    ///
    /// Mỗi attempt xử lý trong transaction riêng, khóa `FOR UPDATE SKIP
    /// LOCKED` để nhiều worker chạy song song không xử lý trùng. Trả các
    /// attempt đã chấm trong lượt này.
    pub async fn sweep_expired_attempts(
        &self,
        org_id: OrgId,
        limit: i64,
    ) -> Result<Vec<AttemptRecord>, AppError> {
        let now = self.now();
        let limit = if limit <= 0 {
            DEFAULT_SWEEP_LIMIT
        } else {
            limit
        };
        let candidate_ids: Vec<i64> = sqlx::query_scalar(
            "select a.id from roodle_quiz_attempt a \
             join roodle_quiz q on q.org_id = a.org_id and q.activity_id = a.quiz_id \
             where a.org_id = $1 and a.status = 'in_progress' \
               and q.time_limit_secs is not null \
               and a.started_at + make_interval(secs => q.time_limit_secs) <= $2 \
             order by a.started_at, a.id \
             limit $3",
        )
        .bind(org_id.get())
        .bind(now)
        .bind(limit)
        .fetch_all(&self.inner.pool)
        .await
        .map_err(|error| map_db_error("quiz.sweep.candidates", error))?;

        let mut graded = Vec::new();
        for attempt_id in candidate_ids {
            let mut tx = self
                .inner
                .pool
                .begin()
                .await
                .map_err(|error| infra_err("quiz.sweep.begin", error))?;
            let sql = format!(
                "select {ATTEMPT_COLUMNS} from roodle_quiz_attempt a \
                 where a.org_id = $1 and a.id = $2 for update of a skip locked"
            );
            let row = sqlx::query(&sql)
                .bind(org_id.get())
                .bind(attempt_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|error| map_db_error("quiz.sweep.lock", error))?;
            let Some(row) = row else {
                tx.rollback()
                    .await
                    .map_err(|error| infra_err("quiz.sweep.rollback", error))?;
                continue;
            };
            let attempt = attempt_from_row(&row)?;
            if attempt.status != AttemptStatus::InProgress {
                tx.rollback()
                    .await
                    .map_err(|error| infra_err("quiz.sweep.rollback", error))?;
                continue;
            }
            let quiz = load_quiz(&mut *tx, org_id, attempt.quiz_id)
                .await?
                .ok_or(AppError::NotFound)?;
            let Some(deadline) = attempt_deadline(attempt.started_at, quiz.time_limit_secs) else {
                tx.rollback()
                    .await
                    .map_err(|error| infra_err("quiz.sweep.rollback", error))?;
                continue;
            };
            if now < deadline {
                tx.rollback()
                    .await
                    .map_err(|error| infra_err("quiz.sweep.rollback", error))?;
                continue;
            }
            let system_ctx = RequestContext::new(
                ctx_request_id_like(attempt.id, now),
                org_id,
                Some(attempt.user_id),
                now,
            );
            sqlx::query(
                "update roodle_quiz_attempt \
                 set status = 'submitted', submitted_at = $3, version = version + 1 \
                 where org_id = $1 and id = $2",
            )
            .bind(org_id.get())
            .bind(attempt.id)
            .bind(deadline)
            .execute(&mut *tx)
            .await
            .map_err(|error| map_db_error("quiz.sweep.submit", error))?;
            insert_event(
                &mut *tx,
                org_id,
                attempt.id,
                attempt.user_id,
                "attempt.timeout_submitted",
                json!({
                    "attempt_no": attempt.attempt_no,
                    "quiz_id": attempt.quiz_id.get(),
                    "auto": true,
                    "deadline": deadline.to_rfc3339(),
                }),
                now,
            )
            .await?;
            insert_audit(
                &mut *tx,
                &system_ctx,
                attempt.user_id,
                "quiz_attempt.timeout_submit",
                "quiz_attempt",
                attempt.id,
                Some(attempt_snapshot(&attempt)),
                Some(json!({
                    "status": "submitted",
                    "auto": true,
                    "deadline": deadline.to_rfc3339(),
                })),
                now,
            )
            .await?;
            let submitted = load_attempt(&mut *tx, org_id, attempt.id)
                .await?
                .ok_or_else(|| {
                    AppError::internal(tr(
                        Lang::En,
                        "assessment.swept_attempt_could_not_be_read_back",
                    ))
                })?;
            grade_attempt_in_tx(
                &mut *tx,
                &system_ctx,
                attempt.user_id,
                org_id,
                &submitted,
                now,
                true,
            )
            .await?;
            let record = load_attempt(&mut *tx, org_id, attempt.id)
                .await?
                .ok_or_else(|| {
                    AppError::internal(tr(
                        Lang::En,
                        "assessment.swept_graded_attempt_could_not_be_read_back",
                    ))
                })?;
            tx.commit()
                .await
                .map_err(|error| infra_err("quiz.sweep.commit", error))?;
            graded.push(record);
        }
        Ok(graded)
    }
}

/// Sinh UUID tất định không cần thêm phụ thuộc: dùng `Uuid::from_u128` với
/// `attempt_id`/timestamp để audit worker có `request_id` ổn định.
fn ctx_request_id_like(attempt_id: i64, now: DateTime<Utc>) -> uuid::Uuid {
    let nanos =
        (now.timestamp() as u128) * 1_000_000_000 + u128::from(now.timestamp_subsec_nanos());
    uuid::Uuid::from_u128(((attempt_id as u128) << 64) ^ nanos)
}

async fn load_quiz_questions(
    conn: &mut PgConnection,
    org_id: OrgId,
    activity_id: ActivityId,
) -> Result<Vec<QuizQuestionRecord>, AppError> {
    let rows = sqlx::query(
        "select quiz_id, question_id, org_id, position, max_marks::text as max_marks \
         from roodle_quiz_question \
         where org_id = $1 and quiz_id = $2 \
         order by position, question_id",
    )
    .bind(org_id.get())
    .bind(activity_id.get())
    .fetch_all(&mut *conn)
    .await
    .map_err(|error| map_db_error("quiz.questions.load", error))?;
    rows.iter().map(quiz_question_from_row).collect()
}
