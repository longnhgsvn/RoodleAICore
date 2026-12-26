# Database Constraints and Indexes

Roodle Core LMS relies on PostgreSQL constraints for tenant safety and state
integrity, while services also validate input for clear error responses.

## Constraints

- **Tenant ownership**: tables with organization-scoped rows include `org_id`
  and composite foreign keys `(org_id, ...)` so a row cannot reference a parent
  from another organization.
- **Unique business keys**: organization slugs, user usernames/emails within an
  organization, course codes, enrollment `(course_id, user_id)`, and similar
  keys are enforced by unique constraints.
- **Enum-like checks**: status, source, kind, role archetype, and visibility
  columns use text plus `CHECK` constraints matching the Rust enums.
- **Numeric checks**: scores and weights are `NUMERIC(10,4)` with range checks;
  timestamps are `TIMESTAMPTZ`.
- **Append-only audit**: `roodle_audit_log` is protected by triggers that block
  update, delete, and truncate operations.
- **Verified state transitions**: enrollment, quiz attempts, and submissions are
  validated by domain rules and mirrored by database checks where practical.

## Indexes

Indexes are added in additive migrations after the initial schema. They are
tenant-first and cover the common access paths:

- course and activity listings by organization/category/course;
- enrollment rosters by course;
- grade and quiz lookups by course/activity;
- background job claiming by status and due time;
- outbox dispatch by due time and status;
- foreign-key columns used by composite constraints.

Use `EXPLAIN` on production-like data before adding a new index, and always add
it through a new numbered migration.
