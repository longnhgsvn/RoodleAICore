-- Roodle Core LMS - migration 0012 (additive): audit append-only +
-- worker heartbeat (roadmap `audit-observability`, P5 order 47).
--
-- Quy uoc:
--   * Additive: KHONG sua 0001..0011 (da phat hanh, sqlx giu checksum).
--   * `roodle_audit_log` tro thanh append-only o tang DB: chan UPDATE, DELETE
--     va TRUNCATE bang trigger. Chi INSERT duoc phep; khong co API sua/xoa.
--     Nho vay du service hay SQL tay cung khong sua lich su duoc.
--     Cac dang nhap/quiz cu chi INSERT nen khong anh huong.
--   * `roodle_worker_heartbeat` la bang he thong toan cuc (khong thuoc org nao):
--     `roodle-worker` upsert `heartbeat_at` dinh ky theo `worker_id`; endpoint
--     `/readyz` doc `max(heartbeat_at)` de biet worker con song hay da chet
--     (ttl cau hinh `ROODLE_WORKER_HEARTBEAT_TTL_SECONDS`, mac dinh 60s).
--   * Khong co BEGIN/COMMIT (runner sqlx boc transaction).

CREATE FUNCTION roodle_audit_log_append_only() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'roodle_audit_log là append-only, chặn % thao tác %', TG_OP, TG_TABLE_NAME
        USING ERRCODE = '23000';
END;
$$;

CREATE TRIGGER roodle_audit_log_no_update_delete
    BEFORE UPDATE OR DELETE ON roodle_audit_log
    FOR EACH ROW EXECUTE FUNCTION roodle_audit_log_append_only();

CREATE TRIGGER roodle_audit_log_no_truncate
    BEFORE TRUNCATE ON roodle_audit_log
    FOR EACH STATEMENT EXECUTE FUNCTION roodle_audit_log_append_only();

CREATE TABLE roodle_worker_heartbeat (
    worker_id    TEXT PRIMARY KEY,
    concurrency  INTEGER NOT NULL DEFAULT 1,
    metadata     JSONB NOT NULL DEFAULT '{}'::jsonb,
    started_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    heartbeat_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT roodle_worker_heartbeat_worker_id_check
        CHECK (worker_id ~ '^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$'),
    CONSTRAINT roodle_worker_heartbeat_concurrency_check CHECK (concurrency >= 1),
    CONSTRAINT roodle_worker_heartbeat_metadata_object
        CHECK (jsonb_typeof(metadata) = 'object')
);

CREATE INDEX roodle_worker_heartbeat_at_idx
    ON roodle_worker_heartbeat (heartbeat_at DESC);
