# HTTP API

## Conventions

- Base path: `/api/v1`
- JSON request and response bodies unless noted.
- Errors use `application/problem+json` with `type`, `title`, `status`,
  `detail`, and optional field errors.
- OpenAPI 3.1 description: `GET /api/v1/openapi.json`.
  Add `?lang=vi` for Vietnamese summaries/descriptions; English is default.
- Language selection also accepts the `roodle_lang` cookie and `?lang=en|vi`.

## Authentication

### Browser session

`POST /api/v1/auth/login` accepts a username or email and password. A successful
login sets the `roodle_session` cookie (HTTP-only; Secure when configured) and
returns the CSRF token and user information.

Cookie-authenticated mutations must send the CSRF token in `X-CSRF-Token`.
`POST /api/v1/auth/logout` clears the session.

### Bearer token

API clients can authenticate with `Authorization: Bearer <token>`. Bearer
requests do not require the CSRF header.

## Error codes

| Status | Typical meaning |
|---|---|
| 400 | Invalid request syntax or parameter |
| 401 | Missing or invalid authentication |
| 403 | Authenticated but not permitted |
| 404 | Resource not found in the caller's organization |
| 409 | Conflict or invalid state transition |
| 422 | Validation failure |
| 429 | Login attempt limit exceeded |

## Route groups

### Identity and RBAC

- `POST /api/v1/auth/login`, `POST /api/v1/auth/logout`
- `/api/v1/orgs`, `/api/v1/orgs/{org_id}`
- `/api/v1/users`, `/api/v1/users/{user_id}`,
  `/api/v1/users/{user_id}/disable`
- `/api/v1/roles`, `/api/v1/roles/{role_id}`
- `/api/v1/cohorts`, `/api/v1/cohorts/{cohort_id}` and cohort members

### Courses and enrollment

- `/api/v1/categories`, `/api/v1/categories/{category_id}`
- `/api/v1/courses`, `/api/v1/courses/{course_id}`,
  `/api/v1/courses/{course_id}/publish`,
  `/api/v1/courses/{course_id}/archive`
- `/api/v1/courses/{course_id}/sections`
- `/api/v1/courses/{course_id}/enrollments` and transitions (`suspend`,
  `resume`, `complete`, `withdraw`)

### Assessment

- `/api/v1/assignments`, `/api/v1/assignments/{activity_id}`,
  `/api/v1/assignments/{activity_id}/draft`,
  `/api/v1/assignments/{activity_id}/submit`
- `/api/v1/assignments/submissions/{submission_id}` with `grade` and `return`
- `/api/v1/gradebook/courses/{course_id}` with categories, items, grades, and
  history
- `/api/v1/attendance/courses/{course_id}/sessions` and attendance records
- `/api/v1/quizzes`, quiz questions, attempts, events, submit, grade, abandon

### Engagement and reporting

- `/api/v1/notifications`, unread count, mark-read, read-all
- `/api/v1/calendar/events`
- `GET /api/v1/audit-logs`

### Minimal administration

Admin routes require the site admin capability and cover organizations, users,
roles, categories, courses, and settings:

- `/api/v1/admin/org`, `/api/v1/admin/users`,
  `/api/v1/admin/users/{user_id}`, `/api/v1/admin/users/{user_id}/disable`
- `/api/v1/admin/roles`, `/api/v1/admin/roles/{role_id}`
- `/api/v1/admin/categories`, `/api/v1/admin/courses`,
  `/api/v1/admin/courses/{course_id}/publish`
- `/api/v1/admin/settings`, `/api/v1/admin/settings/{scope}/{key}`

See [19-admin-scope.md](19-admin-scope.md).

## Server-rendered UI and operations

| Path | Purpose |
|---|---|
| `/login` | Sign-in form |
| `/courses`, `/course/{id}`, `/course/{id}/content/...` | Reference course UI |
| `/manage/*` | Minimal admin UI |
| `/notifications`, `/calendar` | Engagement UI |
| `/healthz` | Process liveness |
| `/readyz` | Database and worker heartbeat readiness |
| `/metrics` | Operational metrics endpoint |
| `/api/v1/openapi.json` | OpenAPI document |

Language can be switched on UI pages with `?lang=en` or `?lang=vi`.
