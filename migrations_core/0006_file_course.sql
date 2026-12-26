-- Roodle Core LMS - migration 0006 (additive): gan file voi khoa hoc
-- (roadmap `content-files`, P3 order 31).
--
-- `roodle_file` (0001) da co storage_key, sha256, size_bytes, mime,
-- original_name, scan_status, uploaded_by, deleted_at. File rieng tu can biet
-- thuoc khoa hoc nao de kiem quyen course/file khi tai xuong, nen them cot
-- `course_id` nullable (file cap org / chua gan khoa hoc van hop le).
--
-- Quy uoc:
--   * Additive: khong sua 0001..0005; cot nullable nen du lieu cu hop le.
--   * FK ghep `(org_id, course_id)` toi `roodle_course (org_id, id)` chan
--     tham chieu cheo org; `ON DELETE SET NULL (course_id)` giu file khi xoa
--     khoa hoc (PG >= 15).
--   * Khong co BEGIN/COMMIT (runner sqlx boc transaction).

ALTER TABLE roodle_file
    ADD COLUMN course_id BIGINT;

ALTER TABLE roodle_file
    ADD CONSTRAINT roodle_file_course_fk
    FOREIGN KEY (org_id, course_id)
    REFERENCES roodle_course (org_id, id)
    ON DELETE SET NULL (course_id);

CREATE INDEX roodle_file_course_idx
    ON roodle_file (org_id, course_id)
    WHERE deleted_at IS NULL;
