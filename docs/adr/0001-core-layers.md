# ADR 0001: Crate Layers, Boundaries, and Extension Model

- Status: accepted
- Date: 2026-12-25

## Context

Roodle Core LMS is a modular monolith. Without explicit layer boundaries, route
handlers tend to accumulate SQL, domain crates become coupled to HTTP/template
frameworks, and optional integrations reach into internal tables. The workspace
needs a small set of enforceable rules that keep domain logic testable and core
crates reusable.

## Decision

1. **Modular monolith, compile-time composition.** The HTTP server and worker
   are compiled from workspace crates. Dynamic `.so` plugins and `dlopen` based
   extension mechanisms are not used.
2. **21 core crates.** Crates are grouped into kernel, domain, infrastructure,
   HTTP route, and views layers (see [architecture.md](../architecture.md)).
3. **Kernel purity.** `roodle-core` has no workspace dependencies and does not
   depend on Axum, SQLx, Askama, or Tower HTTP.
4. **Domain purity.** Domain crates depend on `roodle-core` and do not depend on
   web frameworks or template engines.
5. **Services own business logic.** Service modules may use SQLx, but not Axum,
   Askama, or Tower HTTP. Transactions and authorization live in services.
6. **Thin route crates.** Route crates contain no direct SQL; handlers call
   services and map DTOs. Route crates do not depend on one another.
7. **View purity.** Views crates contain Askama structs and templates and do
   not access SQLx, Axum, or route/server crates.
8. **One HTTP composition root.** `roodle-core-server` is the only crate that
   merges all routers. `roodle-worker` executes background work without opening
   an HTTP listener.
9. **Extension surfaces.** Optional functionality is added as separate crates
   that depend on public core types, or as external services integrating over
   REST `/api/v1`, outbox events, and webhooks. Separate integrations keep their
   own schema and migrations.

## Consequences

- Domain and kernel crates can be unit-tested without a database or web server.
- Dependency cycles are avoided and review is simpler.
- Changing the crate list or boundary rules requires a new ADR that supersedes
  this one.
- Cross-domain workflows are coordinated in services or the composition root,
  not by importing another route crate.
