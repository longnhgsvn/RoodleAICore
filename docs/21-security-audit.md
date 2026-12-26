# Security Controls

This document summarizes security behavior implemented by the core workspace.

## Authentication and sessions

- Passwords are stored as password hashes and never logged.
- Login creates a server-side session referenced by an `HttpOnly`,
  `SameSite=Lax` cookie. Set `COOKIE_SECURE=1` when serving over HTTPS.
- Session/CSRF secrets are derived from `JWT_SECRET`; the secret must be at
  least 16 characters and should be generated with `openssl rand -hex 32`.
- Browser mutations authenticated by cookie require the CSRF token in
  `X-CSRF-Token`.
- API clients may use Bearer tokens; Bearer requests are exempt from CSRF.

## Authorization and tenant isolation

- Capabilities and scopes are checked in domain services, not only in route
  handlers.
- Organization-owned rows carry `org_id`; composite foreign keys prevent
  cross-organization references.
- Lookups return 404 or 403 without leaking data from another organization.

## Input, output, and storage

- SQLx bind parameters are used for all queries.
- Askama provides HTML escaping by default.
- Untrusted HTML is sanitized with `ammonia` before storage where rich content
  is supported.
- File handling validates ownership, type, size, and storage keys.
- Webhook URLs and redirects are constrained to HTTP/HTTPS with timeouts; the
  production webhook transport does not follow redirects.

## HTTP headers

`roodle-core-server` adds security headers when a response does not already
set a stricter value:

- Content-Security-Policy
- X-Frame-Options: `SAMEORIGIN`
- X-Content-Type-Options: `nosniff`
- Referrer-Policy: `strict-origin-when-cross-origin`
- Permissions-Policy disabling camera, microphone, and geolocation
- Strict-Transport-Security when `COOKIE_SECURE=1`

## Error handling and redaction

- API errors use `problem+json` with stable status codes.
- Server errors return a generic detail; internal error text is not exposed.
- Logs, query strings, headers, and JSON payloads pass through redaction helpers
  that mask passwords, tokens, cookies, and connection-string credentials.
- Panics are avoided on user-controlled input in request handlers.

## Secrets

- Never commit `.env` files, private keys, API tokens, session cookies, or
  database dumps.
- Reference secrets through environment variables such as `DATABASE_URL`,
  `JWT_SECRET`, and `SEED_*_PASSWORD`.
- Rotate any credential that was accidentally exposed and remove it from
  history before publishing.

## Reporting

See [SECURITY.md](../SECURITY.md) for the vulnerability reporting process.
