# Security Policy

## Supported versions

| Version | Supported |
|---|---|
| 1.0.x | Yes |

## Reporting a vulnerability

Please report security issues privately to the project maintainers rather than
opening a public issue with exploit details. Include:

- a short description and affected version or commit;
- the affected route, handler, or file;
- reproduction steps on a local test database;
- impact and any suggested fix.

Do not include real credentials, session cookies, API tokens, personal data, or
production database dumps in a report. Refer to secrets by environment variable
name only.

## Security design

- Passwords are hashed; session cookies are `HttpOnly` and can be marked
  `Secure` when served over HTTPS (`COOKIE_SECURE=1`).
- Cookie-authenticated mutations require a CSRF token; Bearer API tokens are
  supported for API clients.
- Authorization is capability-based and every service applies organization
  isolation checks.
- SQL queries use SQLx bind parameters; user HTML is sanitized before storage
  and output is escaped by Askama templates.
- HTTP responses receive security headers (CSP, frame, content-type,
  referrer, and permissions policies; HSTS when secure transport is enabled).
- Logs and error responses redact sensitive values. Server errors return a
  generic detail instead of internal error text.

## Dependency hygiene

Before changing `Cargo.toml` or `Cargo.lock`, run:

```bash
cargo audit
cargo deny check licenses
```

Keep `THIRD_PARTY.md` and `NOTICE` up to date when adding a dependency.
