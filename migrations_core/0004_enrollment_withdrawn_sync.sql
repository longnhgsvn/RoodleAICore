-- Roodle Core LMS - migration 0004 (additive-compatible): mo rong CHECK
-- cho enrollment status/source theo roadmap `enrollment-service-api` (P3 order 29).
--
-- Buoc 29 chot state machine ghi danh: active/suspended/completed/withdrawn va
-- nguon manual/import/sync (adapter sau nay). 0001 da phat hanh nen khong sua
-- truc tiep; file nay chi thay CHECK bang tap gia tri MO RONG (giu nguyen moi
-- gia tri cu de du lieu import cu van hop le).
--
-- Quy uoc: khong co BEGIN/COMMIT (runner boc transaction).

ALTER TABLE roodle_enrollment
    DROP CONSTRAINT roodle_enrollment_status_check;
ALTER TABLE roodle_enrollment
    ADD CONSTRAINT roodle_enrollment_status_check
    CHECK (status IN ('pending', 'active', 'suspended', 'completed', 'withdrawn', 'cancelled'));

ALTER TABLE roodle_enrollment
    DROP CONSTRAINT roodle_enrollment_source_check;
ALTER TABLE roodle_enrollment
    ADD CONSTRAINT roodle_enrollment_source_check
    CHECK (source IN ('manual', 'self', 'import', 'api', 'cohort', 'sync', 'moodle'));
