//! Ngữ cảnh request: ai làm gì, trong tổ chức nào, lúc nào, với mã request nào.
//!
//! `RequestContext` là dữ liệu thuần: service/domain nhận nó thay vì đọc
//! header/cookie/DB thời gian. Adapter HTTP (`roodle-http-common`) dựng nó từ
//! phiên đăng nhập và middleware.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::capability::Capability;
use crate::error::DomainError;
use crate::i18n::Lang;
use crate::id::{OrgId, UserId};

/// Ngữ cảnh một request/lệnh nghiệp vụ.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestContext {
    /// Mã request để tương quan log, problem+json và audit.
    pub request_id: Uuid,
    /// Tổ chức/tenant đang thao tác.
    pub org_id: OrgId,
    /// Người thực hiện; `None` với request ẩn danh/hệ thống.
    pub actor_id: Option<UserId>,
    /// Thời điểm xử lý theo UTC (lấy từ `Clock`).
    pub now: DateTime<Utc>,
    /// Giới hạn capability của API token; `None` nghĩa là không giới hạn thêm
    /// ngoài RBAC (session đăng nhập). Khi có, service chỉ cho phép capability
    /// nằm trong danh sách này (giao với quyền role trong DB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_capabilities: Option<Vec<Capability>>,
    /// Ngôn ngữ của request (mặc định tiếng Anh; `resolve_lang` chọn `vi`
    /// khi query `?lang=vi` hoặc cookie `roodle_lang=vi`).
    #[serde(default)]
    pub lang: Lang,
}

impl RequestContext {
    /// Dựng ngữ cảnh với thời điểm cho trước (thường từ `Clock`).
    pub const fn new(
        request_id: Uuid,
        org_id: OrgId,
        actor_id: Option<UserId>,
        now: DateTime<Utc>,
    ) -> Self {
        Self {
            request_id,
            org_id,
            actor_id,
            now,
            allowed_capabilities: None,
            lang: Lang::En,
        }
    }

    /// Giới hạn capability theo scope của API token (giao với quyền RBAC).
    pub fn with_allowed_capabilities(mut self, capabilities: Vec<Capability>) -> Self {
        self.allowed_capabilities = Some(capabilities);
        self
    }

    /// Gắn ngôn ngữ cho ngữ cảnh request (mặc định `Lang::En`).
    pub fn with_lang(mut self, lang: Lang) -> Self {
        self.lang = lang;
        self
    }

    /// Ngôn ngữ hiện hành của ngữ cảnh.
    pub const fn lang(&self) -> Lang {
        self.lang
    }

    /// Kiểm capability có nằm trong giới hạn của API token hay không.
    /// `None` (session) luôn trả `true`; có giới hạn thì phải chứa đúng mã.
    pub fn allows_capability(&self, capability: Capability) -> bool {
        match &self.allowed_capabilities {
            None => true,
            Some(allowed) => allowed.contains(&capability),
        }
    }

    /// Dựng ngữ cảnh cho một người dùng, tự sinh `request_id` và lấy giờ hiện tại.
    pub fn for_actor(org_id: OrgId, actor_id: UserId) -> Self {
        Self {
            request_id: Uuid::new_v4(),
            org_id,
            actor_id: Some(actor_id),
            now: Utc::now(),
            allowed_capabilities: None,
            lang: Lang::En,
        }
    }

    /// Dựng ngữ cảnh hệ thống (job, migration, seed): không có actor.
    pub fn system(org_id: OrgId) -> Self {
        Self {
            request_id: Uuid::new_v4(),
            org_id,
            actor_id: None,
            now: Utc::now(),
            allowed_capabilities: None,
            lang: Lang::En,
        }
    }

    /// Dựng ngữ cảnh khách chưa đăng nhập.
    pub fn anonymous(org_id: OrgId) -> Self {
        Self::system(org_id)
    }

    /// Người thực hiện, hoặc lỗi `Unauthenticated` nếu là ẩn danh.
    pub fn require_actor(&self) -> Result<UserId, DomainError> {
        self.actor_id.ok_or(DomainError::Unauthenticated)
    }

    /// Có người thực hiện cụ thể hay không.
    pub fn is_authenticated(&self) -> bool {
        self.actor_id.is_some()
    }

    /// Tạo bản sao với `request_id` khác (dùng khi fan-out sang job con).
    pub fn with_request_id(mut self, request_id: Uuid) -> Self {
        self.request_id = request_id;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{Clock, FixedClock};
    use chrono::TimeZone;

    #[test]
    fn context_round_trip_serde() {
        let at = Utc.with_ymd_and_hms(2026, 12, 25, 12, 30, 0).unwrap();
        let request_id = Uuid::nil();
        let ctx = RequestContext::new(request_id, OrgId::new(1), Some(UserId::new(9)), at);
        let json = serde_json::to_value(&ctx).unwrap();
        assert_eq!(json["org_id"], 1);
        assert_eq!(json["actor_id"], 9);
        assert_eq!(json["request_id"], "00000000-0000-0000-0000-000000000000");
        let back: RequestContext = serde_json::from_value(json).unwrap();
        assert_eq!(back, ctx);
    }

    #[test]
    fn actor_checks() {
        let ctx = RequestContext::for_actor(OrgId::new(2), UserId::new(5));
        assert!(ctx.is_authenticated());
        assert_eq!(ctx.require_actor().unwrap(), UserId::new(5));

        let anon = RequestContext::anonymous(OrgId::new(2));
        assert!(!anon.is_authenticated());
        assert_eq!(anon.require_actor(), Err(DomainError::Unauthenticated));
    }

    #[test]
    fn context_uses_clock_instant() {
        let at = Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap();
        let clock = FixedClock::new(at);
        let ctx = RequestContext::new(Uuid::nil(), OrgId::new(1), None, clock.now());
        assert_eq!(ctx.now, at);
    }

    #[test]
    fn with_request_id_keeps_other_fields() {
        let ctx = RequestContext::system(OrgId::new(3));
        let new_id = Uuid::new_v4();
        let changed = ctx.clone().with_request_id(new_id);
        assert_eq!(changed.request_id, new_id);
        assert_eq!(changed.org_id, ctx.org_id);
        assert_eq!(changed.now, ctx.now);
        assert_eq!(changed.actor_id, ctx.actor_id);
        assert!(changed.allows_capability(crate::Capability::CourseRead));
    }

    #[test]
    fn api_token_scope_restricts_capabilities() {
        let ctx = RequestContext::for_actor(OrgId::new(1), UserId::new(2))
            .with_allowed_capabilities(vec![crate::Capability::CourseRead]);
        assert!(ctx.allows_capability(crate::Capability::CourseRead));
        assert!(!ctx.allows_capability(crate::Capability::CourseCreate));
        // RequestContext ẩn danh/session không giới hạn thêm.
        assert!(RequestContext::anonymous(OrgId::new(1))
            .allows_capability(crate::Capability::CourseRead));
    }
}
