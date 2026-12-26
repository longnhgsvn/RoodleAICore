//! `roodle-assessment` — miền đánh giá của core LMS (schema `roodle_*`).
//!
//! Bước roadmap `assignment-domain` (P4, order 35) bắt đầu với assignment và
//! submission state machine. Bố cục theo ADR 0001:
//! - [`assignment`]: domain thuần (validate, state machine, event typed) +
//!   repo nhận `&mut PgConnection` + service sở hữu transaction/outbox.
//!
//! - [`rubric`]: rubric/criterion/level, chấm điểm bằng `Decimal` (không float),
//!   optimistic lock qua `roodle_grade.version`, feedback và lịch sử điểm.
//!
//! - [`gradebook`]: category/item, trọng số + aggregation, hàm thuần
//!   `calculate_final_grade` / `calculate_course_grade`, nhập/sửa điểm có lịch
//!   sử và API xem gradebook cho teacher/student.
//!
//! - [`attendance`]: buổi điểm danh, bản ghi điểm danh có audit, kiểm tra ghi
//!   danh, API liệt kê và báo cáo tỉ lệ cơ bản cho teacher/student.
//!
//! - [`qbank`]: ngân hàng câu hỏi + câu hỏi CRUD, enum payload
//!   (`multichoice|truefalse|shortanswer|numerical`), validate thuần theo
//!   `schema_version` và lịch sử phiên bản (`roodle_question_version`).
//!
//! - [`quiz`]: quiz, attempt state machine (`in_progress -> submitted ->
//!   graded`, `in_progress -> abandoned`), chấm điểm deterministic cho từng
//!   qtype, event audit append-only và worker quét hết giờ.
//!
//! Các phần API/views assessment sẽ bổ sung ở bước sau trong cùng crate này.

pub mod assignment;
pub mod attendance;
pub mod authz;
pub mod gradebook;
pub mod qbank;
pub mod quiz;
pub mod rubric;

pub use attendance::{
    attendance_rate, ensure_session_transition, validate_create_session, AttendanceAudience,
    AttendanceRecord, AttendanceRecordView, AttendanceReport, AttendanceService,
    AttendanceSessionRecord, AttendanceSessionStatus, AttendanceStatus, CreateSessionInput,
    ListSessionsInput, MarkAttendanceInput, SessionAttendanceView, StudentAttendanceSummary,
    UpdateAttendanceInput, ValidatedSessionInput, DEFAULT_SESSION_LIMIT, MAX_NOTE_LEN,
    MAX_SESSION_LIMIT, MAX_TITLE_LEN,
};

pub use assignment::{
    ensure_submission_transition, validate_assignment, validate_grade, validate_submission_content,
    AssignmentGradedEvent, AssignmentRecord, AssignmentService, AssignmentSubmittedEvent,
    CreateAssignmentInput, DraftInput, GradeInput, SubmissionRecord, SubmissionType, SubmitInput,
    ValidatedAssignmentConfig, ValidatedSubmissionContent, MAX_SUBMISSION_FILES,
};
pub use gradebook::{
    calculate_course_grade, calculate_final_grade, final_grade_percent, validate_category_input,
    validate_category_weights, validate_grade_item, validate_weight_total, CategoryGradeInput,
    CategoryGradeResult, CategoryGradeSummary, CourseGradeResult, CreateGradeCategoryInput,
    CreateGradeItemInput, FinalGrade, GradeAggregation, GradeCategoryRecord, GradeItemRecord,
    GradeScoreInput, GradeType, GradebookAudience, GradebookRow, GradebookService, GradebookView,
    SetGradeInput, UpdateGradeItemInput, ValidatedCategoryInput, ValidatedGradeItemInput,
};
pub use qbank::{
    validate_create_question, validate_question_payload, validate_update_question, BankVisibility,
    CreateBankInput, CreateQuestionInput, MultichoiceOption, MultichoicePayload, NumericalPayload,
    QuestionBankRecord, QuestionBankService, QuestionPayload, QuestionRecord, QuestionStatus,
    QuestionType, QuestionVersionRecord, ShortAnswerPayload, TrueFalsePayload, UpdateBankInput,
    UpdateQuestionInput, ValidatedQuestionInput, MAX_ACCEPTED_ANSWERS, MAX_CHOICES, MAX_NAME_LEN,
    MAX_PROMPT_LEN, MAX_REASON_LEN, SUPPORTED_PAYLOAD_SCHEMA_VERSION,
};
pub use quiz::{
    correct_response, ensure_attempt_transition, grade_question, validate_quiz_config,
    validate_quiz_questions, AttemptEventRecord, AttemptQuestionRecord, AttemptRecord,
    AttemptStatus, CreateQuizInput, QuizGradingMethod, QuizQuestionInput, QuizQuestionRecord,
    QuizRecord, QuizService, ValidatedQuizConfig, DEFAULT_SWEEP_LIMIT, MAX_EVENT_TYPE_LEN,
};
pub use rubric::{
    compute_rubric_grade, max_grade_value, round_grade, validate_create_rubric,
    CreateCriterionInput, CreateLevelInput, CreateRubricInput, CriterionRecord,
    CriterionScoreInput, FeedbackRecord, GradeHistoryRecord, GradeRecord, LevelRecord,
    RubricGradeInput, RubricGradeResult, RubricGradeRow, RubricRecord, RubricService, RubricTree,
};
