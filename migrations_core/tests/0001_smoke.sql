-- Smoke test nghiem thu schema core 0001 (chay trong 1 transaction, ROLLBACK cuoi).
-- Kiem tra: duong di hop le day du + cac rang buoc bat buoc phai chan du lieu sai
-- (unique, check trang thai, FK cheo org, trigger updated_at).
-- Chay: psql -X -v ON_ERROR_STOP=1 -f migrations_core/tests/0001_smoke.sql <dsn>

BEGIN;

DO $$
DECLARE
    v_org_a   BIGINT;
    v_org_b   BIGINT;
    v_u1      BIGINT;
    v_u2      BIGINT;
    v_u3      BIGINT;
    v_role_a  BIGINT;
    v_role_b  BIGINT;
    v_cat_a   BIGINT;
    v_cat_b   BIGINT;
    v_course  BIGINT;
    v_course_b BIGINT;
    v_section BIGINT;
    v_section_b BIGINT;
    v_act_asg BIGINT;
    v_act_quiz BIGINT;
    v_grade_item BIGINT;
    v_qbank   BIGINT;
    v_question BIGINT;
    v_attempt BIGINT;
    v_att_sess BIGINT;
    v_file    BIGINT;
    v_sub     BIGINT;
BEGIN
    -- ---------------------------------------------------------------
    -- Duong di hop le: tao du lieu mau day du trong 2 org
    -- ---------------------------------------------------------------
    INSERT INTO roodle_org (slug, name) VALUES ('org-a', 'Org A') RETURNING id INTO v_org_a;
    INSERT INTO roodle_org (slug, name) VALUES ('org-b', 'Org B') RETURNING id INTO v_org_b;

    INSERT INTO roodle_user (org_id, username, email, display_name)
        VALUES (v_org_a, 'u1', 'u1@example.test', 'User One') RETURNING id INTO v_u1;
    INSERT INTO roodle_user (org_id, username, email, display_name)
        VALUES (v_org_a, 'u2', 'u2@example.test', 'User Two') RETURNING id INTO v_u2;
    INSERT INTO roodle_user (org_id, username, email, display_name)
        VALUES (v_org_b, 'u3', 'u3@example.test', 'User Three') RETURNING id INTO v_u3;

    INSERT INTO roodle_session (sid_hash, user_id, org_id, expires_at)
        VALUES (repeat('a', 64), v_u1, v_org_a, now() + interval '1 day');
    INSERT INTO roodle_api_token (org_id, user_id, token_hash, name, scopes)
        VALUES (v_org_a, v_u1, repeat('b', 64), 'ci token', ARRAY['course.read']);

    INSERT INTO roodle_role (org_id, shortname, name, archetype)
        VALUES (v_org_a, 'teacher', 'Teacher', 'teacher') RETURNING id INTO v_role_a;
    INSERT INTO roodle_role (org_id, shortname, name, archetype)
        VALUES (v_org_b, 'teacher', 'Teacher', 'teacher') RETURNING id INTO v_role_b;
    INSERT INTO roodle_role_capability (role_id, capability) VALUES (v_role_a, 'course.read');
    INSERT INTO roodle_user_role (org_id, user_id, role_id, scope_type, scope_id, granted_by)
        VALUES (v_org_a, v_u1, v_role_a, 'site', 0, v_u1);

    INSERT INTO roodle_category (org_id, name, slug) VALUES (v_org_a, 'Root A', 'root-a') RETURNING id INTO v_cat_a;
    INSERT INTO roodle_category (org_id, parent_id, name, slug)
        VALUES (v_org_a, v_cat_a, 'Child A', 'child-a');
    INSERT INTO roodle_category (org_id, name, slug) VALUES (v_org_b, 'Root B', 'root-b') RETURNING id INTO v_cat_b;

    INSERT INTO roodle_course (org_id, category_id, code, title, status, created_by)
        VALUES (v_org_a, v_cat_a, 'CS101', 'Intro CS', 'published', v_u1) RETURNING id INTO v_course;
    INSERT INTO roodle_course (org_id, category_id, code, title)
        VALUES (v_org_b, v_cat_b, 'CS101', 'Intro CS B') RETURNING id INTO v_course_b;

    INSERT INTO roodle_course_section (org_id, course_id, title, position)
        VALUES (v_org_a, v_course, 'Week 1', 0) RETURNING id INTO v_section;
    INSERT INTO roodle_course_section (org_id, course_id, title, position)
        VALUES (v_org_b, v_course_b, 'Week 1', 0) RETURNING id INTO v_section_b;

    INSERT INTO roodle_enrollment (org_id, course_id, user_id, status, source)
        VALUES (v_org_a, v_course, v_u2, 'active', 'manual');

    INSERT INTO roodle_activity (org_id, course_id, section_id, kind, title, status)
        VALUES (v_org_a, v_course, v_section, 'assignment', 'Essay 1', 'published')
        RETURNING id INTO v_act_asg;
    INSERT INTO roodle_activity (org_id, course_id, section_id, kind, title, status)
        VALUES (v_org_a, v_course, v_section, 'quiz', 'Quiz 1', 'published')
        RETURNING id INTO v_act_quiz;

    INSERT INTO roodle_file (org_id, storage_key, sha256, size_bytes, mime, original_name, uploaded_by)
        VALUES (v_org_a, 'org-a/2026/essay.pdf', repeat('c', 64), 1234, 'application/pdf', 'essay.pdf', v_u1)
        RETURNING id INTO v_file;

    INSERT INTO roodle_assignment (activity_id, org_id, due_at, cutoff_at, max_attempts)
        VALUES (v_act_asg, v_org_a, now() + interval '7 day', now() + interval '10 day', 2);

    INSERT INTO roodle_submission (org_id, assignment_id, user_id, attempt_no, status, submitted_at)
        VALUES (v_org_a, v_act_asg, v_u2, 1, 'submitted', now()) RETURNING id INTO v_sub;
    INSERT INTO roodle_submission_file (submission_id, file_id, org_id, position)
        VALUES (v_sub, v_file, v_org_a, 0);

    INSERT INTO roodle_grade_category (org_id, course_id, name, weight)
        VALUES (v_org_a, v_course, 'Assignments', 1.0);
    INSERT INTO roodle_grade_item (org_id, course_id, activity_id, name, max_points, weight)
        VALUES (v_org_a, v_course, v_act_asg, 'Essay 1', 10, 1)
        RETURNING id INTO v_grade_item;
    INSERT INTO roodle_grade (org_id, grade_item_id, user_id, raw_score, final_score, graded_by, graded_at)
        VALUES (v_org_a, v_grade_item, v_u2, 8.5, 8.5, v_u1, now());
    INSERT INTO roodle_grade_history (org_id, grade_id, new_raw_score, new_final_score, changed_by, reason)
        SELECT v_org_a, id, 8.5, 8.5, v_u1, 'initial grade' FROM roodle_grade
        WHERE org_id = v_org_a AND grade_item_id = v_grade_item;

    INSERT INTO roodle_completion (user_id, activity_id, org_id, state, completed_at)
        VALUES (v_u2, v_act_asg, v_org_a, 'complete', now());

    INSERT INTO roodle_attendance_session (org_id, course_id, section_id, title, starts_at, ends_at, created_by)
        VALUES (v_org_a, v_course, v_section, 'Session 1', now(), now() + interval '90 min', v_u1)
        RETURNING id INTO v_att_sess;
    INSERT INTO roodle_attendance_record (session_id, user_id, org_id, status, recorded_by)
        VALUES (v_att_sess, v_u2, v_org_a, 'present', v_u1);

    INSERT INTO roodle_question_bank (org_id, course_id, name, created_by)
        VALUES (v_org_a, v_course, 'Bank 1', v_u1) RETURNING id INTO v_qbank;
    INSERT INTO roodle_question (org_id, bank_id, qtype, name, payload, created_by)
        VALUES (v_org_a, v_qbank, 'multichoice', 'Q1', '{"choices":[]}'::jsonb, v_u1)
        RETURNING id INTO v_question;
    INSERT INTO roodle_quiz (activity_id, org_id, time_limit_secs, max_attempts, grading_method)
        VALUES (v_act_quiz, v_org_a, 1800, 2, 'highest');
    INSERT INTO roodle_quiz_question (quiz_id, question_id, org_id, position, max_marks)
        VALUES (v_act_quiz, v_question, v_org_a, 0, 1);
    INSERT INTO roodle_quiz_attempt (org_id, quiz_id, user_id, attempt_no, status, submitted_at)
        VALUES (v_org_a, v_act_quiz, v_u2, 1, 'submitted', now()) RETURNING id INTO v_attempt;
    INSERT INTO roodle_quiz_attempt_question (attempt_id, slot, org_id, question_id, response, score)
        VALUES (v_attempt, 1, v_org_a, v_question, '{"answer":0}'::jsonb, 1);
    INSERT INTO roodle_quiz_attempt_event (org_id, attempt_id, user_id, event_type)
        VALUES (v_org_a, v_attempt, v_u2, 'started');

    INSERT INTO roodle_notification (org_id, user_id, kind, payload)
        VALUES (v_org_a, v_u2, 'assignment.graded', '{"grade":8.5}'::jsonb);
    INSERT INTO roodle_calendar_event (org_id, course_id, title, starts_at, ends_at, kind, created_by)
        VALUES (v_org_a, v_course, 'Essay due', now(), now() + interval '1 hour', 'deadline', v_u1);
    INSERT INTO roodle_audit_log (org_id, actor_id, action, entity_type, entity_id, request_id)
        VALUES (v_org_a, v_u1, 'course.published', 'course', v_course, gen_random_uuid());
    INSERT INTO roodle_outbox (org_id, event_id, event_type, aggregate_type, aggregate_id)
        VALUES (v_org_a, gen_random_uuid(), 'course.published', 'course', v_course);
    INSERT INTO roodle_job (org_id, kind, idempotency_key)
        VALUES (v_org_a, 'mail.digest', 'digest-2026-12-25');
    INSERT INTO roodle_setting (org_id, scope, key, value, updated_by)
        VALUES (v_org_a, 'site', 'timezone', '"UTC"'::jsonb, v_u1);

    -- ---------------------------------------------------------------
    -- Du lieu sai phai bi chan (moi case trong subtransaction)
    -- ---------------------------------------------------------------
    -- 1. username trung trong cung org
    BEGIN
        INSERT INTO roodle_user (org_id, username, email, display_name)
            VALUES (v_org_a, 'U1', 'other@example.test', 'Dup');
        RAISE EXCEPTION 'EXPECTED_FAIL: username trung (case-insensitive) khong bi chan';
    EXCEPTION WHEN unique_violation THEN NULL;
    END;

    -- 2. email trung (khac hoa thuong) trong cung org
    BEGIN
        INSERT INTO roodle_user (org_id, username, email, display_name)
            VALUES (v_org_a, 'u4', 'U1@EXAMPLE.TEST', 'Dup Email');
        RAISE EXCEPTION 'EXPECTED_FAIL: email trung khong bi chan';
    EXCEPTION WHEN unique_violation THEN NULL;
    END;

    -- 3. FK cheo org: course org B dung category org A
    BEGIN
        INSERT INTO roodle_course (org_id, category_id, code, title)
            VALUES (v_org_b, v_cat_a, 'X1', 'Cross org category');
        RAISE EXCEPTION 'EXPECTED_FAIL: FK cheo org category khong bi chan';
    EXCEPTION WHEN foreign_key_violation THEN NULL;
    END;

    -- 4. FK cheo org: enrollment org A voi user org B
    BEGIN
        INSERT INTO roodle_enrollment (org_id, course_id, user_id)
            VALUES (v_org_a, v_course, v_u3);
        RAISE EXCEPTION 'EXPECTED_FAIL: FK cheo org user khong bi chan';
    EXCEPTION WHEN foreign_key_violation THEN NULL;
    END;

    -- 5. FK cheo org: activity course A dung section course B
    BEGIN
        INSERT INTO roodle_activity (org_id, course_id, section_id, kind, title)
            VALUES (v_org_a, v_course, v_section_b, 'page', 'Cross section');
        RAISE EXCEPTION 'EXPECTED_FAIL: section khac course khong bi chan';
    EXCEPTION WHEN foreign_key_violation THEN NULL;
    END;

    -- 6. Tran thai khong hop le
    BEGIN
        INSERT INTO roodle_activity (org_id, course_id, kind, title, status)
            VALUES (v_org_a, v_course, 'page', 'Bad status', 'bogus');
        RAISE EXCEPTION 'EXPECTED_FAIL: activity status sai khong bi chan';
    EXCEPTION WHEN check_violation THEN NULL;
    END;

    -- 7. Ghi danh trung (course, user)
    BEGIN
        INSERT INTO roodle_enrollment (org_id, course_id, user_id)
            VALUES (v_org_a, v_course, v_u2);
        RAISE EXCEPTION 'EXPECTED_FAIL: enrollment trung khong bi chan';
    EXCEPTION WHEN unique_violation THEN NULL;
    END;

    -- 8. user_role scope site nhung scope_id khac 0
    BEGIN
        INSERT INTO roodle_user_role (org_id, user_id, role_id, scope_type, scope_id)
            VALUES (v_org_a, v_u2, v_role_a, 'site', 7);
        RAISE EXCEPTION 'EXPECTED_FAIL: scope site voi scope_id 7 khong bi chan';
    EXCEPTION WHEN check_violation THEN NULL;
    END;

    -- 9. user_role dung role org B cho user org A
    BEGIN
        INSERT INTO roodle_user_role (org_id, user_id, role_id, scope_type, scope_id)
            VALUES (v_org_a, v_u2, v_role_b, 'site', 0);
        RAISE EXCEPTION 'EXPECTED_FAIL: role cheo org khong bi chan';
    EXCEPTION WHEN foreign_key_violation THEN NULL;
    END;

    -- 10. submission graded thieu graded_at
    BEGIN
        INSERT INTO roodle_submission (org_id, assignment_id, user_id, attempt_no, status, submitted_at)
            VALUES (v_org_a, v_act_asg, v_u2, 2, 'graded', now());
        RAISE EXCEPTION 'EXPECTED_FAIL: submission graded thieu graded_at khong bi chan';
    EXCEPTION WHEN check_violation THEN NULL;
    END;

    -- 11. quiz attempt trung (quiz, user, attempt_no)
    BEGIN
        INSERT INTO roodle_quiz_attempt (org_id, quiz_id, user_id, attempt_no, status, submitted_at)
            VALUES (v_org_a, v_act_quiz, v_u2, 1, 'submitted', now());
        RAISE EXCEPTION 'EXPECTED_FAIL: quiz attempt trung khong bi chan';
    EXCEPTION WHEN unique_violation THEN NULL;
    END;

    -- 12. job running thieu lock
    BEGIN
        INSERT INTO roodle_job (org_id, kind, status)
            VALUES (v_org_a, 'mail.digest', 'running');
        RAISE EXCEPTION 'EXPECTED_FAIL: job running thieu lock khong bi chan';
    EXCEPTION WHEN check_violation THEN NULL;
    END;

    -- 13. job idempotency_key trung trong cung org
    BEGIN
        INSERT INTO roodle_job (org_id, kind, idempotency_key)
            VALUES (v_org_a, 'mail.digest', 'digest-2026-12-25');
        RAISE EXCEPTION 'EXPECTED_FAIL: job idempotency_key trung khong bi chan';
    EXCEPTION WHEN unique_violation THEN NULL;
    END;

    -- 14. grade trung (grade_item, user)
    BEGIN
        INSERT INTO roodle_grade (org_id, grade_item_id, user_id, final_score)
            VALUES (v_org_a, v_grade_item, v_u2, 9);
        RAISE EXCEPTION 'EXPECTED_FAIL: grade trung khong bi chan';
    EXCEPTION WHEN unique_violation THEN NULL;
    END;

    -- 15. completion complete thieu completed_at
    BEGIN
        INSERT INTO roodle_completion (user_id, activity_id, org_id, state)
            VALUES (v_u1, v_act_asg, v_org_a, 'complete');
        RAISE EXCEPTION 'EXPECTED_FAIL: completion complete thieu completed_at khong bi chan';
    EXCEPTION WHEN check_violation THEN NULL;
    END;

    -- 16. org slug sai dinh dang
    BEGIN
        INSERT INTO roodle_org (slug, name) VALUES ('Bad Slug!', 'Bad');
        RAISE EXCEPTION 'EXPECTED_FAIL: org slug sai khong bi chan';
    EXCEPTION WHEN check_violation THEN NULL;
    END;

    -- 17. trigger updated_at: dat updated_at cu roi update cot khac, trigger phai dat lai
    UPDATE roodle_course SET updated_at = '2000-01-01T00:00:00Z' WHERE id = v_course;
    UPDATE roodle_course SET title = 'Intro CS (updated)' WHERE id = v_course;
    IF (SELECT updated_at FROM roodle_course WHERE id = v_course) <= '2000-01-01T00:00:00Z'::timestamptz THEN
        RAISE EXCEPTION 'EXPECTED_FAIL: trigger updated_at khong chay';
    END IF;

    RAISE NOTICE 'SMOKE_OK: du lieu hop le day du + 17 rang buoc/trigger da kiem chung';
END;
$$;

ROLLBACK;
