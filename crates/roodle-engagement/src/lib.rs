//! `roodle-engagement` — miền tương tác của core LMS (schema `roodle_*`).
//!
//! Bước roadmap `notification-calendar` (P5, order 45):
//! - [`notification`]: thông báo in-app (`roodle_notification`) có `kind`,
//!   `payload`, `read_at`; liệt kê theo `(org_id, user_id)` và đánh dấu đã đọc.
//!   Người dùng chỉ đọc/đánh dấu được thông báo của chính mình trong org.
//! - [`calendar`]: sự kiện lịch (`roodle_calendar_event`) với `visibility`
//!   private/course/org/public; liệt kê đã lọc quyền (chủ sự kiện, thành viên
//!   khoá học, toàn org, quản trị org xem hết).
//! - [`mail`]: cổng [`mail::Mailer`] + implementation log/test [`mail::LogMailer`],
//!   hàng đợi `roodle_mail_message` (claim `FOR UPDATE SKIP LOCKED`, retry,
//!   dead-letter) và nhật ký `roodle_mail_log` **không chứa secret/body**.
//!
//! Quy tắc ADR 0001 (R4): crate miền chỉ phụ thuộc nội bộ `roodle-core`.
//! Worker (`roodle-worker`) tiêm `Mailer` và gọi [`mail::deliver_mail_by_id`] /
//! [`mail::process_queue_batch`]; HTTP handler không gửi mail trực tiếp.

pub mod calendar;
pub mod mail;
pub mod notification;

pub use calendar::{
    CalendarEvent, CalendarService, CalendarVisibility, CreateCalendarEventInput, ListEventsInput,
    MAX_DESCRIPTION_LEN, MAX_TITLE_LEN,
};
pub use mail::{
    backoff_seconds, deliver_mail_by_id, enqueue_mail, enqueue_mail_tx, list_mail_log,
    process_queue_batch, redact_email, redact_sensitive, sanitize_error, LogMailer, LoggedMail,
    MailBatchReport, MailError, MailLogEntry, MailMessage, MailReceipt, MailStatus, Mailer,
    NewMail, OutboundMail, MAIL_PROVIDER_LOG,
};
pub use notification::{
    NewNotification, Notification, NotificationFilter, NotificationService, MAX_KIND_LEN,
    MAX_NOTIFICATION_LIMIT,
};
