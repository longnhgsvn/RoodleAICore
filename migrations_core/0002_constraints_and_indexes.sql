-- Roodle Core LMS - migration 0002 (additive): index con thieu cho truy van
-- list course/activity/grade/quiz, roster, job claim va FK trong yeu.
--
-- Quy uoc: KHONG sua 0001_init.sql (da phat hanh, sqlx giu checksum). File nay
-- chi them index, khong doi cot/constraint -> an toan khi nang cap DB da co 0001.
-- Moi index deu bat dau bang org_id / course_id / quiz_id de phuc vu truy van
-- tenant-first va FK (org_id, ...). Xem docs/14-db-constraints.md muc 4.

-- Danh sach cau hoi cua quiz theo position: PK (quiz_id, question_id) loc theo
-- quiz_id nhung khong sap xep duoc theo position -> them index gop ca thu tu.
CREATE INDEX roodle_quiz_question_quiz_pos_idx
    ON roodle_quiz_question (quiz_id, "position", question_id);

-- Assignment/quiz tro toi grade_item: lookup nguoc + ho tro FK ON DELETE SET NULL
-- (khi xoa grade_item, PostgreSQL quet bang con theo (org_id, grade_item_id)).
CREATE INDEX roodle_assignment_org_grade_item_idx
    ON roodle_assignment (org_id, grade_item_id)
    WHERE grade_item_id IS NOT NULL;
CREATE INDEX roodle_quiz_org_grade_item_idx
    ON roodle_quiz (org_id, grade_item_id)
    WHERE grade_item_id IS NOT NULL;

-- Roster lop hoc (enrollment active) sap theo thoi gian ghi danh: index partial
-- de khong phai sort sau khi loc (org_id, course_id, status).
CREATE INDEX roodle_enrollment_course_enrolled_idx
    ON roodle_enrollment (org_id, course_id, enrolled_at)
    WHERE status = 'active';

-- Quiz attempt dang lam do / qua han: loc theo status + thoi gian bat dau.
CREATE INDEX roodle_quiz_attempt_org_status_started_idx
    ON roodle_quiz_attempt (org_id, status, started_at DESC);

-- Calendar event sap theo thoi gian bat dau trong org (list "sap toi").
CREATE INDEX roodle_calendar_event_org_start_kind_idx
    ON roodle_calendar_event (org_id, kind, starts_at);

-- Quiz attempt event: FK (org_id, user_id) chua co index bat dau bang user_id.
CREATE INDEX roodle_quiz_attempt_event_org_user_idx
    ON roodle_quiz_attempt_event (org_id, user_id, created_at DESC);

-- Grade history: truy van lich su doi diem theo org + thoi gian (hien chi co
-- index (grade_id, changed_at), chua co index bat dau bang org_id).
CREATE INDEX roodle_grade_history_org_changed_idx
    ON roodle_grade_history (org_id, changed_at DESC);
