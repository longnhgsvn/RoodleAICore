# Minimal Administration Scope

`roodle-route-admin-min` provides a deliberately small administration surface.
It covers only the core entities needed to operate a new installation:
organizations, users, roles, categories, courses, and basic settings.

## Authorization

Every admin API request and `/manage/*` page requires the site-level
`org.manage@site` capability at the route gate. Individual services still apply
their own capability and organization checks.

## REST API

Routes are grouped under `/api/v1/admin/*`:

- `/api/v1/admin/org` - organization profile
- `/api/v1/admin/users`, `/api/v1/admin/users/{user_id}`,
  `/api/v1/admin/users/{user_id}/disable`
- `/api/v1/admin/roles`, `/api/v1/admin/roles/{role_id}`
- `/api/v1/admin/categories`
- `/api/v1/admin/courses`,
  `/api/v1/admin/courses/{course_id}/publish`
- `/api/v1/admin/settings`, `/api/v1/admin/settings/{scope}/{key}`

## Server-rendered UI

The `/manage/*` pages provide a minimal Askama interface over the same service
layer, with CSRF-protected forms:

- `/manage` - overview
- `/manage/org`
- `/manage/users`
- `/manage/roles`
- `/manage/courses`
- `/manage/settings`

## Boundaries

- Handlers call domain services; they do not execute SQL directly.
- Mutations are recorded through the audit recorder.
- This crate is not a replacement for a full administration product. Larger
  management workflows belong in separate HTTP services or future admin
  modules built on the same service layer.
