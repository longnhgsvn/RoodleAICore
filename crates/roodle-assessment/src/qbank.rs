//! Question bank + question CRUD, payload enum và validate thuần
//! (roadmap `quiz-qbank-domain`, P4 order 39).
//!
//! Phạm vi:
//! - Bảng `roodle_question_bank`, `roodle_question` đã có từ
//!   `migrations_core/0001_init.sql`; lịch sử phiên bản câu hỏi dùng bảng
//!   append-only `roodle_question_version` thêm bằng migration additive
//!   `migrations_core/0008_question_version_history.sql`.
//! - Enum [`QuestionPayload`] cho 4 loại câu hỏi core: `multichoice`,
//!   `truefalse`, `shortanswer`, `numerical` (khớp cột `qtype`) với
//!   `schema_version` hỗ trợ hiện tại là [`SUPPORTED_PAYLOAD_SCHEMA_VERSION`] = 1.
//! - Hàm validate thuần [`validate_question_payload`] và
//!   [`validate_create_question`]: payload sai schema (thiếu/sai field, sai
//!   kiểu, field lạ) hoặc sai `schema_version` bị từ chối với
//!   `DomainError::InvalidValue` nêu rõ field (`payload` / `schema_version` /
//!   `qtype`).
//! - [`QuestionBankService`]: CRUD bank (tạo/sửa/xóa mềm/đọc/liệt kê) và CRUD
//!   câu hỏi (tạo/đọc/sửa có optimistic lock `version`/xóa mềm/liệt kê) kèm
//!   ghi lịch sử `roodle_question_version` và audit `roodle_audit_log` trong
//!   cùng transaction.
//!
//! Quy ước ADR 0001: service sở hữu transaction, repo nhận
//! `&mut PgConnection`, không có trait `Repository<T>`.

#![allow(clippy::explicit_auto_deref)]

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use roodle_core::{
    AppError, Capability, Clock, CourseId, DomainError, OrgId, RequestContext, SystemClock, UserId,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{json, Value};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Row};

use crate::authz::authorize_course_capability;
use crate::rubric::{infra_err, map_db_error};
use roodle_core::i18n::{tr, tr_fmt, Lang};

/// `schema_version` payload hiện được hỗ trợ.
pub const SUPPORTED_PAYLOAD_SCHEMA_VERSION: i32 = 1;

/// Độ dài tối đa tên bank / câu hỏi.
pub const MAX_NAME_LEN: usize = 200;

/// Độ dài tối đa nội dung đề (`prompt`).
pub const MAX_PROMPT_LEN: usize = 5000;

/// Số lựa chọn tối đa của câu hỏi trắc nghiệm.
pub const MAX_CHOICES: usize = 20;

/// Số đáp án chấp nhận tối đa của câu hỏi trả lời ngắn.
pub const MAX_ACCEPTED_ANSWERS: usize = 20;

/// Độ dài tối đa lý do sửa câu hỏi.
pub const MAX_REASON_LEN: usize = 500;

const BANK_COLUMNS: &str = "id, org_id, course_id, name, visibility, created_by, \
                            created_at, updated_at, deleted_at";

const QUESTION_COLUMNS: &str = "id, org_id, bank_id, qtype, name, payload, schema_version, \
                                status, created_by, created_at, updated_at, deleted_at, version";

const VERSION_COLUMNS: &str = "id, org_id, question_id, version, qtype, name, payload, \
                               schema_version, status, changed_by, change_reason, created_at";

// ===========================================================================
// Enum miền
// ===========================================================================

/// `qtype` câu hỏi core.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum QuestionType {
    /// Trắc nghiệm nhiều lựa chọn (một hoặc nhiều đáp án đúng).
    Multichoice,
    /// Đúng / sai.
    TrueFalse,
    /// Trả lời ngắn.
    ShortAnswer,
    /// Trả lời bằng số với sai số cho phép.
    Numerical,
}

impl QuestionType {
    /// Tất cả loại câu hỏi hợp lệ.
    pub const ALL: &'static [Self] = &[
        Self::Multichoice,
        Self::TrueFalse,
        Self::ShortAnswer,
        Self::Numerical,
    ];

    /// Mã ổn định lưu trong cột `roodle_question.qtype`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Multichoice => "multichoice",
            Self::TrueFalse => "truefalse",
            Self::ShortAnswer => "shortanswer",
            Self::Numerical => "numerical",
        }
    }

    /// Parse mã `qtype`; giá trị lạ là `DomainError::InvalidValue`.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        match value.trim() {
            "multichoice" => Ok(Self::Multichoice),
            "truefalse" => Ok(Self::TrueFalse),
            "shortanswer" => Ok(Self::ShortAnswer),
            "numerical" => Ok(Self::Numerical),
            other => Err(DomainError::invalid_value(
                "qtype",
                tr_fmt(
                    Lang::En,
                    "assessment.other_must_be_multichoice_truefalse_shortanswer_numerical",
                    &[("other", (other).to_string())],
                ),
            )),
        }
    }
}

impl fmt::Display for QuestionType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for QuestionType {
    type Err = DomainError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Trạng thái câu hỏi, khớp CHECK constraint `roodle_question_status_check`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum QuestionStatus {
    /// Đang soạn.
    Draft,
    /// Đang dùng.
    Active,
    /// Ngừng dùng.
    Retired,
    /// Lưu trữ.
    Archived,
}

impl QuestionStatus {
    /// Tất cả trạng thái hợp lệ.
    pub const ALL: &'static [Self] = &[Self::Draft, Self::Active, Self::Retired, Self::Archived];

    /// Mã ổn định trong DB/JSON.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Active => "active",
            Self::Retired => "retired",
            Self::Archived => "archived",
        }
    }

    /// Parse mã trạng thái; sai mã là `DomainError::InvalidValue`.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        match value.trim() {
            "draft" => Ok(Self::Draft),
            "active" => Ok(Self::Active),
            "retired" => Ok(Self::Retired),
            "archived" => Ok(Self::Archived),
            other => Err(DomainError::invalid_value(
                "status",
                tr_fmt(
                    Lang::En,
                    "assessment.other_must_be_draft_active_retired_archived",
                    &[("other", (other).to_string())],
                ),
            )),
        }
    }
}

/// Phạm vi hiển thị của ngân hàng câu hỏi, khớp CHECK `roodle_question_bank_visibility_check`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum BankVisibility {
    /// Chỉ người tạo/quản lý.
    Private,
    /// Trong khóa học.
    Course,
    /// Trong tổ chức.
    Org,
    /// Công khai.
    Public,
}

impl BankVisibility {
    /// Tất cả giá trị hợp lệ.
    pub const ALL: &'static [Self] = &[Self::Private, Self::Course, Self::Org, Self::Public];

    /// Mã ổn định trong DB.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Course => "course",
            Self::Org => "org",
            Self::Public => "public",
        }
    }

    /// Parse mã visibility; sai mã là `DomainError::InvalidValue`.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        match value.trim() {
            "private" => Ok(Self::Private),
            "course" => Ok(Self::Course),
            "org" => Ok(Self::Org),
            "public" => Ok(Self::Public),
            other => Err(DomainError::invalid_value(
                "visibility",
                tr_fmt(
                    Lang::En,
                    "assessment.other_must_be_private_course_org_public",
                    &[("other", (other).to_string())],
                ),
            )),
        }
    }
}

// ===========================================================================
// Payload enum + struct con
// ===========================================================================

/// Serialize/deserialize `Decimal` trong payload JSON: nhận cả số JSON và
/// chuỗi số; luôn ghi ra chuỗi số để giữ chính xác, không dùng float.
mod decimal_value {
    use super::*;

    pub fn serialize<S: Serializer>(value: &Decimal, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Decimal, D::Error> {
        let raw = Value::deserialize(deserializer)?;
        let text =
            match raw {
                Value::String(text) => text,
                Value::Number(number) => number.to_string(),
                _ => return Err(serde::de::Error::custom(tr(
                    Lang::En,
                    "assessment.must_be_a_number_or_numeric_string_null_bool_object_not_accepted",
                ))),
            };
        let decimal = Decimal::from_str(text.trim()).map_err(|error| {
            serde::de::Error::custom(tr_fmt(
                Lang::En,
                "assessment.invalid_number_error",
                &[("error", (error).to_string())],
            ))
        })?;
        if decimal.to_string().bytes().any(|b| b.is_ascii_alphabetic()) {
            return Err(serde::de::Error::custom(tr(
                Lang::En,
                "assessment.number_must_be_finite_no_nan_inf",
            )));
        }
        Ok(decimal)
    }
}

fn default_true() -> bool {
    true
}

/// Một lựa chọn trong câu hỏi `multichoice`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MultichoiceOption {
    /// Mã lựa chọn duy nhất trong câu (ví dụ `a`, `b`).
    pub id: String,
    /// Nội dung lựa chọn.
    pub text: String,
    /// Có phải đáp án đúng hay không.
    pub correct: bool,
}

/// Payload câu hỏi trắc nghiệm nhiều lựa chọn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MultichoicePayload {
    /// Đề bài.
    pub prompt: String,
    /// Danh sách lựa chọn (2..=20).
    pub choices: Vec<MultichoiceOption>,
    /// Chỉ cho phép đúng 1 đáp án (mặc định true).
    #[serde(default = "default_true")]
    pub single: bool,
}

/// Payload câu hỏi đúng/sai.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrueFalsePayload {
    /// Đề bài.
    pub prompt: String,
    /// Đáp án đúng (`true` = Đúng, `false` = Sai).
    pub correct: bool,
}

/// Payload câu hỏi trả lời ngắn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShortAnswerPayload {
    /// Đề bài.
    pub prompt: String,
    /// Các đáp án chấp nhận (1..=20, không rỗng).
    pub accepted_answers: Vec<String>,
    /// Phân biệt hoa/thường (mặc định false).
    #[serde(default)]
    pub case_sensitive: bool,
}

/// Payload câu hỏi trả lời bằng số.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NumericalPayload {
    /// Đề bài.
    pub prompt: String,
    /// Đáp án đúng (lưu chính xác bằng `Decimal`).
    #[serde(with = "decimal_value")]
    pub answer: Decimal,
    /// Sai số cho phép (>= 0, mặc định 0).
    #[serde(default, with = "decimal_value")]
    pub tolerance: Decimal,
    /// Đơn vị (tùy chọn).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

/// Payload câu hỏi đã parse và validate theo loại.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum QuestionPayload {
    /// Trắc nghiệm nhiều lựa chọn.
    Multichoice(MultichoicePayload),
    /// Đúng/sai.
    TrueFalse(TrueFalsePayload),
    /// Trả lời ngắn.
    ShortAnswer(ShortAnswerPayload),
    /// Trả lời bằng số.
    Numerical(NumericalPayload),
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

fn validate_multichoice(payload: &MultichoicePayload) -> Result<MultichoicePayload, DomainError> {
    let prompt = normalize_text(&payload.prompt, "prompt", MAX_PROMPT_LEN)?;
    if payload.choices.len() < 2 {
        return Err(DomainError::invalid_value(
            "choices",
            tr(Lang::En, "assessment.at_least_2_choices_are_required"),
        ));
    }
    if payload.choices.len() > MAX_CHOICES {
        return Err(DomainError::invalid_value(
            "choices",
            tr_fmt(
                Lang::En,
                "assessment.at_most_max_choices_choices",
                &[("MAX_CHOICES", (MAX_CHOICES).to_string())],
            ),
        ));
    }
    let mut ids: HashSet<String> = HashSet::new();
    let mut choices = Vec::with_capacity(payload.choices.len());
    let mut correct_count = 0usize;
    for choice in &payload.choices {
        let id = normalize_text(&choice.id, "choices.id", 64)?;
        if !ids.insert(id.clone()) {
            return Err(DomainError::invalid_value(
                "choices.id",
                tr_fmt(
                    Lang::En,
                    "assessment.duplicate_choice_key_id",
                    &[("id", (id).to_string())],
                ),
            ));
        }
        let text = normalize_text(&choice.text, "choices.text", MAX_PROMPT_LEN)?;
        if choice.correct {
            correct_count += 1;
        }
        choices.push(MultichoiceOption {
            id,
            text,
            correct: choice.correct,
        });
    }
    if payload.single {
        if correct_count != 1 {
            return Err(DomainError::invalid_value(
                "choices",
                tr_fmt(Lang::En, "assessment.single_answer_question_must_have_exactly_1_choice_with_correct_true_cu", &[("correct_count", (correct_count).to_string())]),
            ));
        }
    } else if correct_count == 0 {
        return Err(DomainError::invalid_value(
            "choices",
            tr(
                Lang::En,
                "assessment.at_least_1_choice_with_correct_true_is_required",
            ),
        ));
    }
    Ok(MultichoicePayload {
        prompt,
        choices,
        single: payload.single,
    })
}

fn validate_truefalse(payload: &TrueFalsePayload) -> Result<TrueFalsePayload, DomainError> {
    Ok(TrueFalsePayload {
        prompt: normalize_text(&payload.prompt, "prompt", MAX_PROMPT_LEN)?,
        correct: payload.correct,
    })
}

fn validate_short_answer(payload: &ShortAnswerPayload) -> Result<ShortAnswerPayload, DomainError> {
    let prompt = normalize_text(&payload.prompt, "prompt", MAX_PROMPT_LEN)?;
    if payload.accepted_answers.is_empty() {
        return Err(DomainError::invalid_value(
            "accepted_answers",
            tr(
                Lang::En,
                "assessment.at_least_1_accepted_answer_is_required",
            ),
        ));
    }
    if payload.accepted_answers.len() > MAX_ACCEPTED_ANSWERS {
        return Err(DomainError::invalid_value(
            "accepted_answers",
            tr_fmt(
                Lang::En,
                "assessment.at_most_max_accepted_answers_accepted_answers",
                &[("MAX_ACCEPTED_ANSWERS", (MAX_ACCEPTED_ANSWERS).to_string())],
            ),
        ));
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut answers = Vec::with_capacity(payload.accepted_answers.len());
    for answer in &payload.accepted_answers {
        let answer = normalize_text(answer, "accepted_answers", MAX_NAME_LEN)?;
        let key = if payload.case_sensitive {
            answer.clone()
        } else {
            answer.to_lowercase()
        };
        if !seen.insert(key) {
            return Err(DomainError::invalid_value(
                "accepted_answers",
                tr_fmt(
                    Lang::En,
                    "assessment.duplicate_answer_answer",
                    &[("answer", (answer).to_string())],
                ),
            ));
        }
        answers.push(answer);
    }
    Ok(ShortAnswerPayload {
        prompt,
        accepted_answers: answers,
        case_sensitive: payload.case_sensitive,
    })
}

fn validate_numerical(payload: &NumericalPayload) -> Result<NumericalPayload, DomainError> {
    let prompt = normalize_text(&payload.prompt, "prompt", MAX_PROMPT_LEN)?;
    if payload.tolerance < Decimal::ZERO {
        return Err(DomainError::invalid_value(
            "tolerance",
            tr(Lang::En, "assessment.must_be_0"),
        ));
    }
    let unit = match &payload.unit {
        Some(unit) => Some(normalize_text(unit, "unit", 64)?),
        None => None,
    };
    Ok(NumericalPayload {
        prompt,
        answer: payload.answer,
        tolerance: payload.tolerance,
        unit,
    })
}

impl QuestionPayload {
    /// `qtype` tương ứng của payload.
    pub const fn qtype(&self) -> QuestionType {
        match self {
            Self::Multichoice(_) => QuestionType::Multichoice,
            Self::TrueFalse(_) => QuestionType::TrueFalse,
            Self::ShortAnswer(_) => QuestionType::ShortAnswer,
            Self::Numerical(_) => QuestionType::Numerical,
        }
    }

    /// Parse + validate payload JSON theo `qtype` và `schema_version`.
    ///
    /// Từ chối rõ ràng:
    /// - `schema_version` khác [`SUPPORTED_PAYLOAD_SCHEMA_VERSION`] →
    ///   `InvalidValue { field: "schema_version" }`;
    /// - `qtype` lạ → `InvalidValue { field: "qtype" }`;
    /// - payload không phải JSON object / thiếu field / field lạ / sai kiểu /
    ///   vi phạm ràng buộc nghiệp vụ → `InvalidValue { field: "payload" |
    ///   "choices" | ... }`.
    pub fn parse(qtype: &str, schema_version: i32, payload: &Value) -> Result<Self, DomainError> {
        if schema_version != SUPPORTED_PAYLOAD_SCHEMA_VERSION {
            return Err(DomainError::invalid_value(
                "schema_version",
                format!(
                    "không hỗ trợ schema_version {schema_version} \
                     (chỉ hỗ trợ {SUPPORTED_PAYLOAD_SCHEMA_VERSION})"
                ),
            ));
        }
        let qtype = QuestionType::parse(qtype)?;
        if !payload.is_object() {
            return Err(DomainError::invalid_value(
                "payload",
                tr(Lang::En, "common.must_be_a_json_object"),
            ));
        }
        let parse_err = |error: serde_json::Error| {
            DomainError::invalid_value(
                "payload",
                tr_fmt(
                    Lang::En,
                    "assessment.invalid_schema_error",
                    &[("error", (error).to_string())],
                ),
            )
        };
        match qtype {
            QuestionType::Multichoice => {
                let parsed: MultichoicePayload =
                    serde_json::from_value(payload.clone()).map_err(parse_err)?;
                Ok(Self::Multichoice(validate_multichoice(&parsed)?))
            }
            QuestionType::TrueFalse => {
                let parsed: TrueFalsePayload =
                    serde_json::from_value(payload.clone()).map_err(parse_err)?;
                Ok(Self::TrueFalse(validate_truefalse(&parsed)?))
            }
            QuestionType::ShortAnswer => {
                let parsed: ShortAnswerPayload =
                    serde_json::from_value(payload.clone()).map_err(parse_err)?;
                Ok(Self::ShortAnswer(validate_short_answer(&parsed)?))
            }
            QuestionType::Numerical => {
                let parsed: NumericalPayload =
                    serde_json::from_value(payload.clone()).map_err(parse_err)?;
                Ok(Self::Numerical(validate_numerical(&parsed)?))
            }
        }
    }

    /// Chuyển payload đã validate về JSON object chuẩn để lưu `payload JSONB`.
    pub fn to_json(&self) -> Value {
        match self {
            Self::Multichoice(payload) => serde_json::to_value(payload),
            Self::TrueFalse(payload) => serde_json::to_value(payload),
            Self::ShortAnswer(payload) => serde_json::to_value(payload),
            Self::Numerical(payload) => serde_json::to_value(payload),
        }
        .expect(&tr(
            Lang::En,
            "assessment.questionpayload_always_serializes",
        ))
    }
}

/// Validate thuần payload câu hỏi theo `qtype` và `schema_version`.
pub fn validate_question_payload(
    qtype: &str,
    schema_version: i32,
    payload: &Value,
) -> Result<QuestionPayload, DomainError> {
    QuestionPayload::parse(qtype, schema_version, payload)
}

// ===========================================================================
// Validate input service
// ===========================================================================

/// Input tạo ngân hàng câu hỏi.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateBankInput {
    /// Khóa học gắn bank (None = bank cấp tổ chức).
    pub course_id: Option<CourseId>,
    /// Tên bank.
    pub name: String,
    /// Phạm vi hiển thị.
    pub visibility: BankVisibility,
}

/// Input sửa ngân hàng câu hỏi.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateBankInput {
    /// Tên bank mới.
    pub name: String,
    /// Phạm vi hiển thị mới.
    pub visibility: BankVisibility,
}

/// Input tạo câu hỏi.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateQuestionInput {
    /// Bank chứa câu hỏi.
    pub bank_id: i64,
    /// Loại câu hỏi (`multichoice|truefalse|shortanswer|numerical`).
    pub qtype: String,
    /// Tên câu hỏi.
    pub name: String,
    /// Payload JSON thô cần validate.
    pub payload: Value,
    /// Schema version của payload (mặc định 1 nếu None).
    pub schema_version: Option<i32>,
    /// Trạng thái (mặc định `active` nếu None).
    pub status: Option<QuestionStatus>,
}

/// Input sửa câu hỏi (optimistic lock `expected_version`).
#[derive(Clone, Debug, PartialEq)]
pub struct UpdateQuestionInput {
    /// Id câu hỏi.
    pub question_id: i64,
    /// Loại câu hỏi (có thể đổi nhưng payload phải hợp lệ theo loại mới).
    pub qtype: String,
    /// Tên mới.
    pub name: String,
    /// Payload JSON mới.
    pub payload: Value,
    /// Schema version mới (mặc định 1 nếu None).
    pub schema_version: Option<i32>,
    /// Trạng thái mới.
    pub status: QuestionStatus,
    /// Version hiện tại client đọc được.
    pub expected_version: i32,
    /// Lý do sửa (tùy chọn, ghi vào lịch sử version).
    pub change_reason: Option<String>,
}

/// Input đã validate để ghi câu hỏi.
#[derive(Clone, Debug, PartialEq)]
pub struct ValidatedQuestionInput {
    /// Loại câu hỏi đã parse.
    pub qtype: QuestionType,
    /// Tên đã trim.
    pub name: String,
    /// Payload đã validate.
    pub payload: QuestionPayload,
    /// JSON chuẩn để lưu DB.
    pub payload_json: Value,
    /// Schema version hợp lệ.
    pub schema_version: i32,
    /// Trạng thái đã chọn.
    pub status: QuestionStatus,
}

/// Validate thuần tạo câu hỏi.
pub fn validate_create_question(
    input: &CreateQuestionInput,
) -> Result<ValidatedQuestionInput, DomainError> {
    let name = normalize_text(&input.name, "name", MAX_NAME_LEN)?;
    let schema_version = input
        .schema_version
        .unwrap_or(SUPPORTED_PAYLOAD_SCHEMA_VERSION);
    let payload = validate_question_payload(&input.qtype, schema_version, &input.payload)?;
    let qtype = QuestionType::parse(&input.qtype)?;
    Ok(ValidatedQuestionInput {
        qtype,
        name,
        payload_json: payload.to_json(),
        payload,
        schema_version,
        status: input.status.unwrap_or(QuestionStatus::Active),
    })
}

/// Validate thuần cập nhật câu hỏi.
pub fn validate_update_question(
    input: &UpdateQuestionInput,
) -> Result<(ValidatedQuestionInput, Option<String>), DomainError> {
    let name = normalize_text(&input.name, "name", MAX_NAME_LEN)?;
    let schema_version = input
        .schema_version
        .unwrap_or(SUPPORTED_PAYLOAD_SCHEMA_VERSION);
    let payload = validate_question_payload(&input.qtype, schema_version, &input.payload)?;
    let qtype = QuestionType::parse(&input.qtype)?;
    if input.expected_version < 1 {
        return Err(DomainError::invalid_value(
            "expected_version",
            tr(Lang::En, "assessment.must_be_1"),
        ));
    }
    let reason = match &input.change_reason {
        Some(raw) => Some(normalize_text(raw, "change_reason", MAX_REASON_LEN)?),
        None => None,
    };
    Ok((
        ValidatedQuestionInput {
            qtype,
            name,
            payload_json: payload.to_json(),
            payload,
            schema_version,
            status: input.status,
        },
        reason,
    ))
}

fn validate_bank_name(raw: &str) -> Result<String, DomainError> {
    normalize_text(raw, "name", MAX_NAME_LEN)
}

// ===========================================================================
// Record
// ===========================================================================

/// Ngân hàng câu hỏi (`roodle_question_bank`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionBankRecord {
    /// Id bank.
    pub id: i64,
    /// Tổ chức sở hữu.
    pub org_id: OrgId,
    /// Khóa học gắn bank (nếu có).
    pub course_id: Option<CourseId>,
    /// Tên bank.
    pub name: String,
    /// Phạm vi hiển thị.
    pub visibility: BankVisibility,
    /// Người tạo.
    pub created_by: Option<UserId>,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm cập nhật.
    pub updated_at: DateTime<Utc>,
    /// Thời điểm xóa mềm.
    pub deleted_at: Option<DateTime<Utc>>,
}

/// Câu hỏi (`roodle_question`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuestionRecord {
    /// Id câu hỏi.
    pub id: i64,
    /// Tổ chức sở hữu.
    pub org_id: OrgId,
    /// Bank chứa câu hỏi.
    pub bank_id: i64,
    /// Loại câu hỏi.
    pub qtype: QuestionType,
    /// Tên câu hỏi.
    pub name: String,
    /// Payload JSON đã lưu.
    pub payload: Value,
    /// Schema version payload.
    pub schema_version: i32,
    /// Trạng thái.
    pub status: QuestionStatus,
    /// Người tạo.
    pub created_by: Option<UserId>,
    /// Thời điểm tạo.
    pub created_at: DateTime<Utc>,
    /// Thời điểm cập nhật.
    pub updated_at: DateTime<Utc>,
    /// Thời điểm xóa mềm.
    pub deleted_at: Option<DateTime<Utc>>,
    /// Version hiện tại (optimistic lock).
    pub version: i32,
}

/// Snapshot một phiên bản câu hỏi (`roodle_question_version`, append-only).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuestionVersionRecord {
    /// Id bản ghi lịch sử.
    pub id: i64,
    /// Tổ chức sở hữu.
    pub org_id: OrgId,
    /// Câu hỏi tương ứng.
    pub question_id: i64,
    /// Số version.
    pub version: i32,
    /// Loại câu hỏi tại version này.
    pub qtype: QuestionType,
    /// Tên tại version này.
    pub name: String,
    /// Payload tại version này.
    pub payload: Value,
    /// Schema version payload.
    pub schema_version: i32,
    /// Trạng thái.
    pub status: QuestionStatus,
    /// Người tạo/sửa phiên bản.
    pub changed_by: Option<UserId>,
    /// Lý do sửa.
    pub change_reason: Option<String>,
    /// Thời điểm ghi phiên bản.
    pub created_at: DateTime<Utc>,
}

fn bank_from_row(row: &PgRow) -> Result<QuestionBankRecord, AppError> {
    let visibility: String = row.get("visibility");
    Ok(QuestionBankRecord {
        id: row.get("id"),
        org_id: OrgId::new(row.get("org_id")),
        course_id: row.get::<Option<i64>, _>("course_id").map(CourseId::new),
        name: row.get("name"),
        visibility: BankVisibility::parse(&visibility).map_err(AppError::from)?,
        created_by: row.get::<Option<i64>, _>("created_by").map(UserId::new),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        deleted_at: row.get("deleted_at"),
    })
}

fn question_from_row(row: &PgRow) -> Result<QuestionRecord, AppError> {
    let qtype: String = row.get("qtype");
    let status: String = row.get("status");
    Ok(QuestionRecord {
        id: row.get("id"),
        org_id: OrgId::new(row.get("org_id")),
        bank_id: row.get("bank_id"),
        qtype: QuestionType::parse(&qtype).map_err(AppError::from)?,
        name: row.get("name"),
        payload: row.get("payload"),
        schema_version: row.get("schema_version"),
        status: QuestionStatus::parse(&status).map_err(AppError::from)?,
        created_by: row.get::<Option<i64>, _>("created_by").map(UserId::new),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        deleted_at: row.get("deleted_at"),
        version: row.get("version"),
    })
}

fn version_from_row(row: &PgRow) -> Result<QuestionVersionRecord, AppError> {
    let qtype: String = row.get("qtype");
    let status: String = row.get("status");
    Ok(QuestionVersionRecord {
        id: row.get("id"),
        org_id: OrgId::new(row.get("org_id")),
        question_id: row.get("question_id"),
        version: row.get("version"),
        qtype: QuestionType::parse(&qtype).map_err(AppError::from)?,
        name: row.get("name"),
        payload: row.get("payload"),
        schema_version: row.get("schema_version"),
        status: QuestionStatus::parse(&status).map_err(AppError::from)?,
        changed_by: row.get::<Option<i64>, _>("changed_by").map(UserId::new),
        change_reason: row.get("change_reason"),
        created_at: row.get("created_at"),
    })
}

fn question_snapshot(question: &QuestionRecord) -> Value {
    json!({
        "bank_id": question.bank_id,
        "qtype": question.qtype.as_str(),
        "name": question.name,
        "payload": question.payload,
        "schema_version": question.schema_version,
        "status": question.status.as_str(),
        "version": question.version,
    })
}

fn bank_snapshot(bank: &QuestionBankRecord) -> Value {
    json!({
        "course_id": bank.course_id.map(CourseId::get),
        "name": bank.name,
        "visibility": bank.visibility.as_str(),
    })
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
    .map_err(|error| infra_err("qbank.audit.insert", error))?;
    Ok(())
}

async fn insert_question_version(
    conn: &mut PgConnection,
    org_id: OrgId,
    question: &QuestionRecord,
    changed_by: UserId,
    change_reason: Option<&str>,
    at: DateTime<Utc>,
) -> Result<QuestionVersionRecord, AppError> {
    let sql = format!(
        "insert into roodle_question_version \
           (org_id, question_id, version, qtype, name, payload, schema_version, \
            status, changed_by, change_reason, created_at) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) \
         returning {VERSION_COLUMNS}"
    );
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(question.id)
        .bind(question.version)
        .bind(question.qtype.as_str())
        .bind(&question.name)
        .bind(&question.payload)
        .bind(question.schema_version)
        .bind(question.status.as_str())
        .bind(changed_by.get())
        .bind(change_reason)
        .bind(at)
        .fetch_one(&mut *conn)
        .await
        .map_err(|error| map_db_error("insert roodle_question_version", error))?;
    version_from_row(&row)
}

/// Cấp capability cấp tổ chức (bank không gắn khóa học): cần token cho phép
/// capability và role `scope_type = 'site'` đang hiệu lực.
async fn authorize_org_capability(
    pool: &PgPool,
    now: DateTime<Utc>,
    ctx: &RequestContext,
    capability: Capability,
) -> Result<UserId, AppError> {
    let actor = crate::authz::ensure_token_capability(ctx, capability).map_err(AppError::from)?;
    let found: Option<i32> = sqlx::query_scalar(
        "select 1 \
         from roodle_user_role ur \
         join roodle_role r on r.org_id = ur.org_id and r.id = ur.role_id \
         join roodle_role_capability rc on rc.role_id = r.id \
         join roodle_user u on u.org_id = ur.org_id and u.id = ur.user_id \
         where ur.org_id = $1 and ur.user_id = $2 and rc.capability = $3 \
           and u.deleted_at is null and u.status = 'active' \
           and (ur.expires_at is null or ur.expires_at > $4) \
           and ur.scope_type = 'site' \
         limit 1",
    )
    .bind(ctx.org_id.get())
    .bind(actor.get())
    .bind(capability.as_str())
    .bind(now)
    .fetch_optional(pool)
    .await
    .map_err(|error| map_db_error("qbank.authz.org", error))?;
    if found.is_some() {
        Ok(actor)
    } else {
        Err(AppError::forbidden(tr_fmt(
            Lang::En,
            "assessment.missing_organization_level_permission_arg0",
            &[("arg0", (capability.as_str()).to_string())],
        )))
    }
}

async fn authorize_bank(
    pool: &PgPool,
    now: DateTime<Utc>,
    ctx: &RequestContext,
    course_id: Option<CourseId>,
    capability: Capability,
) -> Result<UserId, AppError> {
    match course_id {
        Some(course_id) => authorize_course_capability(pool, now, ctx, capability, course_id).await,
        None => authorize_org_capability(pool, now, ctx, capability).await,
    }
}

async fn load_bank(
    conn: &mut PgConnection,
    org_id: OrgId,
    bank_id: i64,
) -> Result<Option<QuestionBankRecord>, AppError> {
    let sql = format!(
        "select {BANK_COLUMNS} from roodle_question_bank \
         where org_id = $1 and id = $2 and deleted_at is null"
    );
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(bank_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| map_db_error("qbank.bank.load", error))?;
    row.as_ref().map(bank_from_row).transpose()
}

async fn load_question(
    conn: &mut PgConnection,
    org_id: OrgId,
    question_id: i64,
) -> Result<Option<QuestionRecord>, AppError> {
    let sql = format!(
        "select {QUESTION_COLUMNS} from roodle_question \
         where org_id = $1 and id = $2 and deleted_at is null"
    );
    let row = sqlx::query(&sql)
        .bind(org_id.get())
        .bind(question_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| map_db_error("qbank.question.load", error))?;
    row.as_ref().map(question_from_row).transpose()
}

// ===========================================================================
// Service
// ===========================================================================

struct QuestionBankServiceInner {
    pool: PgPool,
    clock: Arc<dyn Clock>,
}

/// Service question bank + câu hỏi + lịch sử version.
#[derive(Clone)]
pub struct QuestionBankService {
    inner: Arc<QuestionBankServiceInner>,
}

impl QuestionBankService {
    /// Service với đồng hồ hệ thống.
    pub fn new(pool: PgPool) -> Self {
        Self::with_clock(pool, Arc::new(SystemClock))
    }

    /// Service với `Clock` tùy chọn (test tất định).
    pub fn with_clock(pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        Self {
            inner: Arc::new(QuestionBankServiceInner { pool, clock }),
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
    // Bank CRUD
    // -----------------------------------------------------------------------

    /// Tạo ngân hàng câu hỏi. Cần `assessment.manage` (course hoặc site).
    pub async fn create_bank(
        &self,
        ctx: &RequestContext,
        input: CreateBankInput,
    ) -> Result<QuestionBankRecord, AppError> {
        let name = validate_bank_name(&input.name).map_err(AppError::from)?;
        let now = self.now();
        let actor = authorize_bank(
            &self.inner.pool,
            now,
            ctx,
            input.course_id,
            Capability::AssessmentManage,
        )
        .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("qbank.bank.create.begin", error))?;
        let sql = format!(
            "insert into roodle_question_bank \
               (org_id, course_id, name, visibility, created_by, created_at, updated_at) \
             values ($1, $2, $3, $4, $5, $6, $6) \
             returning {BANK_COLUMNS}"
        );
        let row = sqlx::query(&sql)
            .bind(ctx.org_id.get())
            .bind(input.course_id.map(CourseId::get))
            .bind(&name)
            .bind(input.visibility.as_str())
            .bind(actor.get())
            .bind(now)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| map_db_error("insert roodle_question_bank", error))?;
        let bank = bank_from_row(&row)?;
        insert_audit(
            &mut tx,
            ctx,
            actor,
            "question_bank.create",
            "question_bank",
            bank.id,
            None,
            Some(bank_snapshot(&bank)),
            now,
        )
        .await?;
        tx.commit()
            .await
            .map_err(|error| infra_err("qbank.bank.create.commit", error))?;
        Ok(bank)
    }

    /// Đọc bank theo id. Cần `assessment.read`.
    pub async fn get_bank(
        &self,
        ctx: &RequestContext,
        bank_id: i64,
    ) -> Result<QuestionBankRecord, AppError> {
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("qbank.bank.get.acquire", error))?;
        let Some(bank) = load_bank(&mut conn, ctx.org_id, bank_id).await? else {
            return Err(AppError::NotFound);
        };
        drop(conn);
        authorize_bank(
            &self.inner.pool,
            self.now(),
            ctx,
            bank.course_id,
            Capability::AssessmentRead,
        )
        .await?;
        Ok(bank)
    }

    /// Liệt kê bank trong tổ chức (lọc theo khóa học nếu truyền vào).
    pub async fn list_banks(
        &self,
        ctx: &RequestContext,
        course_id: Option<CourseId>,
    ) -> Result<Vec<QuestionBankRecord>, AppError> {
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("qbank.bank.list.acquire", error))?;
        let rows = if let Some(course_id) = course_id {
            let sql = format!(
                "select {BANK_COLUMNS} from roodle_question_bank \
                 where org_id = $1 and course_id = $2 and deleted_at is null \
                 order by name, id"
            );
            sqlx::query(&sql)
                .bind(ctx.org_id.get())
                .bind(course_id.get())
                .fetch_all(&mut *conn)
                .await
        } else {
            let sql = format!(
                "select {BANK_COLUMNS} from roodle_question_bank \
                 where org_id = $1 and deleted_at is null \
                 order by name, id"
            );
            sqlx::query(&sql)
                .bind(ctx.org_id.get())
                .fetch_all(&mut *conn)
                .await
        }
        .map_err(|error| map_db_error("qbank.bank.list", error))?;
        drop(conn);
        authorize_bank(
            &self.inner.pool,
            self.now(),
            ctx,
            course_id,
            Capability::AssessmentRead,
        )
        .await?;
        rows.iter().map(bank_from_row).collect()
    }

    /// Sửa tên/visibility của bank. Cần `assessment.manage`.
    pub async fn update_bank(
        &self,
        ctx: &RequestContext,
        bank_id: i64,
        input: UpdateBankInput,
    ) -> Result<QuestionBankRecord, AppError> {
        let name = validate_bank_name(&input.name).map_err(AppError::from)?;
        let now = self.now();
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("qbank.bank.update.acquire", error))?;
        let Some(before) = load_bank(&mut conn, ctx.org_id, bank_id).await? else {
            return Err(AppError::NotFound);
        };
        drop(conn);
        let actor = authorize_bank(
            &self.inner.pool,
            now,
            ctx,
            before.course_id,
            Capability::AssessmentManage,
        )
        .await?;
        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("qbank.bank.update.begin", error))?;
        let sql = format!(
            "update roodle_question_bank \
             set name = $3, visibility = $4, updated_at = $5 \
             where org_id = $1 and id = $2 and deleted_at is null \
             returning {BANK_COLUMNS}"
        );
        let row = sqlx::query(&sql)
            .bind(ctx.org_id.get())
            .bind(bank_id)
            .bind(&name)
            .bind(input.visibility.as_str())
            .bind(now)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_error("update roodle_question_bank", error))?;
        let Some(row) = row else {
            return Err(AppError::NotFound);
        };
        let after = bank_from_row(&row)?;
        insert_audit(
            &mut tx,
            ctx,
            actor,
            "question_bank.update",
            "question_bank",
            bank_id,
            Some(bank_snapshot(&before)),
            Some(bank_snapshot(&after)),
            now,
        )
        .await?;
        tx.commit()
            .await
            .map_err(|error| infra_err("qbank.bank.update.commit", error))?;
        Ok(after)
    }

    /// Xóa mềm bank (giữ câu hỏi để không mất lịch sử). Cần `assessment.manage`.
    pub async fn delete_bank(&self, ctx: &RequestContext, bank_id: i64) -> Result<(), AppError> {
        let now = self.now();
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("qbank.bank.delete.acquire", error))?;
        let Some(before) = load_bank(&mut conn, ctx.org_id, bank_id).await? else {
            return Err(AppError::NotFound);
        };
        drop(conn);
        let actor = authorize_bank(
            &self.inner.pool,
            now,
            ctx,
            before.course_id,
            Capability::AssessmentManage,
        )
        .await?;
        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("qbank.bank.delete.begin", error))?;
        let result = sqlx::query(
            "update roodle_question_bank set deleted_at = $3, updated_at = $3 \
             where org_id = $1 and id = $2 and deleted_at is null",
        )
        .bind(ctx.org_id.get())
        .bind(bank_id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|error| map_db_error("delete roodle_question_bank", error))?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound);
        }
        insert_audit(
            &mut tx,
            ctx,
            actor,
            "question_bank.delete",
            "question_bank",
            bank_id,
            Some(bank_snapshot(&before)),
            None,
            now,
        )
        .await?;
        tx.commit()
            .await
            .map_err(|error| infra_err("qbank.bank.delete.commit", error))?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Question CRUD + version history
    // -----------------------------------------------------------------------

    /// Tạo câu hỏi: validate payload, ghi `roodle_question` version 1 và
    /// snapshot `roodle_question_version` version 1 + audit trong cùng transaction.
    pub async fn create_question(
        &self,
        ctx: &RequestContext,
        input: CreateQuestionInput,
    ) -> Result<QuestionRecord, AppError> {
        let valid = validate_create_question(&input).map_err(AppError::from)?;
        let now = self.now();

        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("qbank.question.create.acquire", error))?;
        let Some(bank) = load_bank(&mut conn, ctx.org_id, input.bank_id).await? else {
            return Err(AppError::NotFound);
        };
        drop(conn);
        let actor = authorize_bank(
            &self.inner.pool,
            now,
            ctx,
            bank.course_id,
            Capability::AssessmentManage,
        )
        .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("qbank.question.create.begin", error))?;
        let sql = format!(
            "insert into roodle_question \
               (org_id, bank_id, qtype, name, payload, schema_version, status, \
                created_by, created_at, updated_at, version) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9, 1) \
             returning {QUESTION_COLUMNS}"
        );
        let row = sqlx::query(&sql)
            .bind(ctx.org_id.get())
            .bind(input.bank_id)
            .bind(valid.qtype.as_str())
            .bind(&valid.name)
            .bind(&valid.payload_json)
            .bind(valid.schema_version)
            .bind(valid.status.as_str())
            .bind(actor.get())
            .bind(now)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| map_db_error("insert roodle_question", error))?;
        let question = question_from_row(&row)?;
        insert_question_version(&mut tx, ctx.org_id, &question, actor, Some("create"), now).await?;
        insert_audit(
            &mut tx,
            ctx,
            actor,
            "question.create",
            "question",
            question.id,
            None,
            Some(question_snapshot(&question)),
            now,
        )
        .await?;
        tx.commit()
            .await
            .map_err(|error| infra_err("qbank.question.create.commit", error))?;
        Ok(question)
    }

    /// Đọc câu hỏi theo id. Cần `assessment.read` trên bank.
    pub async fn get_question(
        &self,
        ctx: &RequestContext,
        question_id: i64,
    ) -> Result<QuestionRecord, AppError> {
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("qbank.question.get.acquire", error))?;
        let Some(question) = load_question(&mut conn, ctx.org_id, question_id).await? else {
            return Err(AppError::NotFound);
        };
        let Some(bank) = load_bank(&mut conn, ctx.org_id, question.bank_id).await? else {
            return Err(AppError::NotFound);
        };
        drop(conn);
        authorize_bank(
            &self.inner.pool,
            self.now(),
            ctx,
            bank.course_id,
            Capability::AssessmentRead,
        )
        .await?;
        Ok(question)
    }

    /// Đọc nhiều câu hỏi theo id trong một lượt truy vấn (tránh N+1 khi trang
    /// quiz/attempt hiển thị nhiều câu hỏi).
    ///
    /// Cùng điều kiện với [`Self::get_question`]: câu hỏi phải chưa xóa, thuộc
    /// `ctx.org_id`, bank còn hiệu lực và người gọi có `assessment.read` trên
    /// khóa học của bank (hoặc cấp tổ chức nếu bank không gắn khóa học). Câu
    /// hỏi không tồn tại/không đủ quyền bị bỏ khỏi map — tương đương việc trang
    /// bắt lỗi của từng lần gọi `get_question`; lỗi hạ tầng trả về nguyên vẹn.
    ///
    /// Số truy vấn: 1 lần đọc câu hỏi + 1 lần đọc bank + 1 lần kiểm quyền cho
    /// mỗi khóa học khác nhau (thường là 1), thay vì 3-5 truy vấn mỗi câu hỏi.
    pub async fn get_questions(
        &self,
        ctx: &RequestContext,
        question_ids: &[i64],
    ) -> Result<HashMap<i64, QuestionRecord>, AppError> {
        if question_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("qbank.questions.acquire", error))?;
        let sql = format!(
            "select {QUESTION_COLUMNS} from roodle_question \
             where org_id = $1 and id = any($2) and deleted_at is null"
        );
        let rows = sqlx::query(&sql)
            .bind(ctx.org_id.get())
            .bind(question_ids)
            .fetch_all(&mut *conn)
            .await
            .map_err(|error| map_db_error("qbank.questions.load_many", error))?;
        let questions = rows
            .iter()
            .map(question_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        if questions.is_empty() {
            return Ok(HashMap::new());
        }
        let mut bank_ids: Vec<i64> = questions.iter().map(|question| question.bank_id).collect();
        bank_ids.sort_unstable();
        bank_ids.dedup();
        let bank_rows = sqlx::query(
            "select id, course_id from roodle_question_bank \
             where org_id = $1 and id = any($2) and deleted_at is null",
        )
        .bind(ctx.org_id.get())
        .bind(&bank_ids)
        .fetch_all(&mut *conn)
        .await
        .map_err(|error| map_db_error("qbank.questions.banks", error))?;
        drop(conn);
        let mut bank_course: HashMap<i64, Option<i64>> = HashMap::new();
        for row in &bank_rows {
            bank_course.insert(row.get("id"), row.get::<Option<i64>, _>("course_id"));
        }
        let now = self.now();
        let mut allowed: HashMap<Option<i64>, bool> = HashMap::new();
        let mut out: HashMap<i64, QuestionRecord> = HashMap::new();
        for question in questions {
            let Some(course_id) = bank_course.get(&question.bank_id) else {
                continue;
            };
            let ok = match allowed.get(course_id) {
                Some(value) => *value,
                None => {
                    let result = match course_id {
                        Some(course) => {
                            authorize_course_capability(
                                &self.inner.pool,
                                now,
                                ctx,
                                Capability::AssessmentRead,
                                CourseId::new(*course),
                            )
                            .await
                        }
                        None => {
                            authorize_org_capability(
                                &self.inner.pool,
                                now,
                                ctx,
                                Capability::AssessmentRead,
                            )
                            .await
                        }
                    };
                    let ok = match result {
                        Ok(_) => true,
                        Err(AppError::Forbidden { .. }) | Err(AppError::NotFound) => false,
                        Err(error) => return Err(error),
                    };
                    allowed.insert(*course_id, ok);
                    ok
                }
            };
            if ok {
                out.insert(question.id, question);
            }
        }
        Ok(out)
    }

    /// Liệt kê câu hỏi chưa xóa của một bank, lọc theo `qtype` nếu truyền vào.
    pub async fn list_questions(
        &self,
        ctx: &RequestContext,
        bank_id: i64,
        qtype: Option<QuestionType>,
    ) -> Result<Vec<QuestionRecord>, AppError> {
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("qbank.question.list.acquire", error))?;
        let Some(bank) = load_bank(&mut conn, ctx.org_id, bank_id).await? else {
            return Err(AppError::NotFound);
        };
        drop(conn);
        authorize_bank(
            &self.inner.pool,
            self.now(),
            ctx,
            bank.course_id,
            Capability::AssessmentRead,
        )
        .await?;

        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("qbank.question.list.acquire", error))?;
        let sql = format!(
            "select {QUESTION_COLUMNS} from roodle_question \
             where org_id = $1 and bank_id = $2 and deleted_at is null \
               and ($3::text is null or qtype = $3) \
             order by id"
        );
        let rows = sqlx::query(&sql)
            .bind(ctx.org_id.get())
            .bind(bank_id)
            .bind(qtype.map(QuestionType::as_str))
            .fetch_all(&mut *conn)
            .await
            .map_err(|error| map_db_error("qbank.question.list", error))?;
        rows.iter().map(question_from_row).collect()
    }

    /// Sửa câu hỏi: validate lại payload/qtype, tăng `version` theo optimistic
    /// lock `expected_version`, ghi snapshot phiên bản mới và audit.
    pub async fn update_question(
        &self,
        ctx: &RequestContext,
        input: UpdateQuestionInput,
    ) -> Result<QuestionRecord, AppError> {
        let (valid, reason) = validate_update_question(&input).map_err(AppError::from)?;
        let now = self.now();
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("qbank.question.update.acquire", error))?;
        let Some(before) = load_question(&mut conn, ctx.org_id, input.question_id).await? else {
            return Err(AppError::NotFound);
        };
        let Some(bank) = load_bank(&mut conn, ctx.org_id, before.bank_id).await? else {
            return Err(AppError::NotFound);
        };
        drop(conn);
        let actor = authorize_bank(
            &self.inner.pool,
            now,
            ctx,
            bank.course_id,
            Capability::AssessmentManage,
        )
        .await?;

        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("qbank.question.update.begin", error))?;
        let sql = format!(
            "update roodle_question \
             set qtype = $3, name = $4, payload = $5, schema_version = $6, \
                 status = $7, updated_at = $8, version = version + 1 \
             where org_id = $1 and id = $2 and version = $9 and deleted_at is null \
             returning {QUESTION_COLUMNS}"
        );
        let row = sqlx::query(&sql)
            .bind(ctx.org_id.get())
            .bind(input.question_id)
            .bind(valid.qtype.as_str())
            .bind(&valid.name)
            .bind(&valid.payload_json)
            .bind(valid.schema_version)
            .bind(valid.status.as_str())
            .bind(now)
            .bind(input.expected_version)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_error("update roodle_question", error))?;
        let Some(row) = row else {
            let current: Option<i32> = sqlx::query_scalar(
                "select version from roodle_question \
                 where org_id = $1 and id = $2 and deleted_at is null",
            )
            .bind(ctx.org_id.get())
            .bind(input.question_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_db_error("qbank.question.update.version", error))?;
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
        let after = question_from_row(&row)?;
        insert_question_version(&mut tx, ctx.org_id, &after, actor, reason.as_deref(), now).await?;
        insert_audit(
            &mut tx,
            ctx,
            actor,
            "question.update",
            "question",
            after.id,
            Some(question_snapshot(&before)),
            Some(question_snapshot(&after)),
            now,
        )
        .await?;
        tx.commit()
            .await
            .map_err(|error| infra_err("qbank.question.update.commit", error))?;
        Ok(after)
    }

    /// Xóa mềm câu hỏi (giữ lịch sử version). Cần `assessment.manage`.
    pub async fn delete_question(
        &self,
        ctx: &RequestContext,
        question_id: i64,
    ) -> Result<(), AppError> {
        let now = self.now();
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("qbank.question.delete.acquire", error))?;
        let Some(before) = load_question(&mut conn, ctx.org_id, question_id).await? else {
            return Err(AppError::NotFound);
        };
        let Some(bank) = load_bank(&mut conn, ctx.org_id, before.bank_id).await? else {
            return Err(AppError::NotFound);
        };
        drop(conn);
        let actor = authorize_bank(
            &self.inner.pool,
            now,
            ctx,
            bank.course_id,
            Capability::AssessmentManage,
        )
        .await?;
        let mut tx = self
            .inner
            .pool
            .begin()
            .await
            .map_err(|error| infra_err("qbank.question.delete.begin", error))?;
        let result = sqlx::query(
            "update roodle_question set deleted_at = $3, updated_at = $3 \
             where org_id = $1 and id = $2 and deleted_at is null",
        )
        .bind(ctx.org_id.get())
        .bind(question_id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|error| map_db_error("delete roodle_question", error))?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound);
        }
        insert_audit(
            &mut tx,
            ctx,
            actor,
            "question.delete",
            "question",
            question_id,
            Some(question_snapshot(&before)),
            None,
            now,
        )
        .await?;
        tx.commit()
            .await
            .map_err(|error| infra_err("qbank.question.delete.commit", error))?;
        Ok(())
    }

    /// Lịch sử phiên bản của câu hỏi, tăng dần theo `version`.
    pub async fn question_versions(
        &self,
        ctx: &RequestContext,
        question_id: i64,
    ) -> Result<Vec<QuestionVersionRecord>, AppError> {
        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("qbank.version.list.acquire", error))?;
        // Câu hỏi đã xóa mềm vẫn xem được lịch sử: lấy bank_id không lọc deleted_at.
        let bank_id: Option<i64> =
            sqlx::query_scalar("select bank_id from roodle_question where org_id = $1 and id = $2")
                .bind(ctx.org_id.get())
                .bind(question_id)
                .fetch_optional(&mut *conn)
                .await
                .map_err(|error| map_db_error("qbank.version.bank", error))?;
        let Some(bank_id) = bank_id else {
            return Err(AppError::NotFound);
        };
        // Bank có thể đã xóa mềm; vẫn cho đọc lịch sử nếu actor có quyền.
        let bank_course: Option<Option<i64>> = sqlx::query_scalar(
            "select course_id from roodle_question_bank where org_id = $1 and id = $2",
        )
        .bind(ctx.org_id.get())
        .bind(bank_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| map_db_error("qbank.version.bank.course", error))?;
        let Some(bank_course) = bank_course else {
            return Err(AppError::NotFound);
        };
        drop(conn);
        authorize_bank(
            &self.inner.pool,
            self.now(),
            ctx,
            bank_course.map(CourseId::new),
            Capability::AssessmentRead,
        )
        .await?;

        let mut conn = self
            .inner
            .pool
            .acquire()
            .await
            .map_err(|error| infra_err("qbank.version.list.acquire", error))?;
        let sql = format!(
            "select {VERSION_COLUMNS} from roodle_question_version \
             where org_id = $1 and question_id = $2 \
             order by version asc"
        );
        let rows = sqlx::query(&sql)
            .bind(ctx.org_id.get())
            .bind(question_id)
            .fetch_all(&mut *conn)
            .await
            .map_err(|error| map_db_error("qbank.version.list", error))?;
        rows.iter().map(version_from_row).collect()
    }
}
