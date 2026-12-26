-- Roodle Core LMS - migration 0010 (additive): job worker
-- (roadmap `job-worker-binary`, P5 order 44).
--
-- Quy uoc:
--   * Additive: KHONG sua 0001..0009 (da phat hanh, sqlx giu checksum).
--   * `roodle_job` da co attempts, max_attempts, locked_at, locked_by,
--     idempotency_key, error tu 0001. Bo sung `next_attempt_at` de worker hen
--     lai job retry theo backoff (doc lap voi `run_at` la thoi diem tao job).
--     Mac dinh `now()` cho du lieu da co -> job cu duoc claim ngay.
--   * Index claim `(next_attempt_at, id) WHERE status IN ('queued','failed')`
--     khop truy van `FOR UPDATE SKIP LOCKED` cua `roodle-worker`.
--   * Index lease `(locked_at) WHERE status = 'running'` cho viec thu hoi job
--     co lease het han (worker chet khong heartbeat).
--   * Khong co BEGIN/COMMIT (runner sqlx boc transaction).

ALTER TABLE roodle_job
    ADD COLUMN next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now();

CREATE INDEX roodle_job_claim_next_idx
    ON roodle_job (next_attempt_at, id)
    WHERE status IN ('queued', 'failed');

CREATE INDEX roodle_job_running_lease_idx
    ON roodle_job (locked_at)
    WHERE status = 'running';
