# sqlite_rest_rs — agent plan

Drop-in Rust rewrite of Go [sqlite-rest](https://github.com/b4fun/sqlite-rest).

- **This repo:** `/home/artlu/my_repos/sqlite_rest_rs`
- **Reference (read-only):** `/home/artlu/others_repos/sqlite-rest`
- **Binary:** `sqlite-rest serve`
- **Do not** change the Go repo unless explicitly asked.

Mark items `[x]` when done. Keep this file updated as work lands.

---

## Goal

Serve a PostgREST-shaped HTTP API over SQLite with Go CLI/HTTP parity for table CRUD, plus Prefer features the Go server still stubs (`return=representation`).

### In scope

- `GET|POST|PATCH|PUT|DELETE /{tableOrView}`
- Allowlist: `--security-allow-table`
- Auth: Bearer JWT HS256/384/512 from `--auth-token-file`
- Nested filters: `and` / `or` / `not`
- Upsert: `Prefer: resolution=merge-duplicates|ignore-duplicates` + `on_conflict`
- Prefer: `count=exact`, `return=minimal|representation`
- Error JSON: `{message, code?, hint?}` with Go status codes

### Out of scope (unless asked)

- Migrate subcommand
- Prometheus metrics / pprof
- RSA JWT (`--auth-rsa-public-key`)
- Fine-grained RBAC
- CORS CLI config
- Basic Auth alternate mode

---

## Status legend

- `[x]` done in scaffold
- `[ ]` remaining work
- Paths are relative to this repo unless noted

---

## 0. Scaffold (done)

- [x] Create crate at `/home/artlu/my_repos/sqlite_rest_rs`
- [x] Lib + bin: [`src/lib.rs`](src/lib.rs), [`src/main.rs`](src/main.rs) → binary name `sqlite-rest`
- [x] CLI flags in [`src/config.rs`](src/config.rs): `--http-addr`, `--db-dsn`, `--auth-token-file`, `--security-allow-table`
- [x] Module layout: `auth`, `allowlist`, `db`, `error`, `prefer`, `query/*`, `routes`, `state`
- [x] Smoke tests green: `cargo test`

---

## 1. Auth + allowlist hardening

Reference: `/home/artlu/others_repos/sqlite-rest/server_auth.go`, `server_security.go`

- [x] JWT Bearer middleware ([`src/auth.rs`](src/auth.rs)); reject missing/invalid → `401`
- [x] Allowlist middleware ([`src/allowlist.rs`](src/allowlist.rs)); unknown table → `403 Access Restricted`
- [x] Stat-cache / reload token file on mtime change ([`src/token_cache.rs`](src/token_cache.rs); Go `readFileWithStatCache`)
- [ ] Optional `--auth-disabled` (or equivalent) for local tests only — never default on
- [x] Integration test: missing Authorization → `401` with `{message,hint}` ([`tests/auth.rs`](tests/auth.rs))
- [x] Integration test: wrong signature → `401`
- [x] Integration test: empty allowlist denies all tables
- [x] Integration test: token file reload after mtime change

---

## 2. Error + response parity

Reference: `/home/artlu/others_repos/sqlite-rest/server_errors.go`, `server.go`

- [x] `ServerError` JSON shape ([`src/error.rs`](src/error.rs))
- [x] Status mapping: 400 / 401 / 403 / 415 / 500
- [x] Set `Server` response header
- [ ] Map rusqlite “no such table” / constraint errors to stable client-facing messages (match Go/`postgrest-go` expectations where practical)
- [x] Bad `limit`/`offset`/`Range` values → `500` with Go strconv error text (plain-error mapping parity, [`src/query/select.rs`](src/query/select.rs))
- [x] Malformed JSON payload on write routes → `415` (Go `getInputPayload` swallows decode errors and falls through to `ErrUnsupportedMediaType` — verified against the live Go server)
- [x] Empty select result must be `[]` not `null` ([`tests/select.rs`](tests/select.rs))
- [x] Unsupported media type when `Content-Type` is not JSON on write routes

---

## 3. Query compiler — filters

Reference: `/home/artlu/others_repos/sqlite-rest/query.go` (`parseQueryClauses`, operators)

File: [`src/query/filter.rs`](src/query/filter.rs)

- [x] Column filters `col=op.value`
- [x] Nested `and(...)` / `or(...)` / `not.`
- [x] Ops: `eq|neq|gt|ge|gte|lt|le|lte|like|ilike|in|is`
- [x] Quote identifiers; reject unsafe names ([`src/query/ident.rs`](src/query/ident.rs))
- [x] Unit/integration tests: `and` / `or` / `not` nesting ([`src/query/filter.rs`](src/query/filter.rs), [`tests/select.rs`](tests/select.rs))
- [x] Unit tests: `in.(1,2,3)`, `is.null`, `col.not.eq.x`
- [x] URL-decoding of query values (basic `%` / `+` decoder in filter module; now also applied to `select`/`order`/`limit`/`offset`/`on_conflict`). Go `net/url` ParseQuery semantics matched: pairs with `;` in the segment or invalid percent escapes are dropped; param names match exactly (case-sensitive `Get`/`Has`)
- [ ] Confirm `ilike` lower() emulation matches intended SQLite behavior; document deviation from Postgres
- [x] Unbalanced parens → `400` (unit test); fuzz/property still optional

---

## 4. Query compiler — select

Reference: Go `CompileAsSelect`, `CompileAsExactCount`, `CompileContentRangeHeader`

File: [`src/query/select.rs`](src/query/select.rs)

- [x] `select`, `order`, `limit`, `offset`, `Range` header
- [x] `Prefer: count=exact` → second count query + `206` + `Content-Range` / `Range-Unit` (Content-Range/Range arithmetic wraps like Go's int64; empty `Range:` header falls through to query params; empty select/order/on_conflict parts pass through verbatim so SQLite surfaces its syntax error as `500`)
- [ ] Vertical filter rename/cast: `new:col` and `col::type` (Go `getSelectResultColumn`) — port or explicitly defer in README
- [x] `order` with `asc|desc` + `nullsfirst|nullslast` parity tests (direction slots are whitelisted → `400`; Go passes raw text and lets SQLite fail with `500` — intentional strictness, identifiers never interpolate into ORDER BY)
- [x] Integration tests ported from Go `integration_select_test.go` (core subset in [`tests/select.rs`](tests/select.rs); expand remaining edge cases)

---

## 5. Query compiler — mutate

Reference: Go `CompileAsInsert` / `Update` / `UpdateSingleEntry` / `Delete`

File: [`src/query/mutate.rs`](src/query/mutate.rs)

- [x] Insert object or array; sorted column union
- [x] Upsert: `resolution=merge-duplicates|ignore-duplicates` + `on_conflict`
- [x] PATCH update (filters optional)
- [x] PUT single-entity update (filters required)
- [x] DELETE with filters
- [x] `Prefer: return=representation` → `RETURNING *` (ahead of Go)
- [x] Upsert tests: merge + ignore + `on_conflict` ([`tests/insert.rs`](tests/insert.rs))
- [x] Insert without Prefer returns empty `201` body
- [x] Insert with `return=representation` returns JSON array of rows + `201`
- [ ] PATCH/DELETE with `return=representation` return bodies
- [ ] PUT without filter → `400` hint `expect to specifiy primary key query` (keep Go typo for drop-in? document choice)
- [x] Multi-row PATCH payload → `400 too many data to update` ([`tests/insert.rs`](tests/insert.rs); empty payloads `[]` / `[{}]` → `400` hint `no columns to insert`, matching Go's check order)

---

## 6. HTTP routes / server

File: [`src/routes.rs`](src/routes.rs)

- [x] Wire all five methods on `/{table}`
- [x] Auth + allowlist layers
- [x] CORS permissive + trace layer
- [x] Normalize `:8080` → `0.0.0.0:8080`
- [x] Graceful shutdown on SIGINT **and** SIGTERM (Go parity; containers stop with SIGTERM) — load-drain behavior not yet exercised
- [ ] Concurrent request safety: `Mutex<Connection>` OK for skeleton; evaluate `r2d2` / connection pool if blocking becomes an issue
- [x] Do not block tokio runtime: rusqlite work via `spawn_blocking` ([`src/state.rs`](src/state.rs) `db_*` helpers)

---

## 7. Prefer header

File: [`src/prefer.rs`](src/prefer.rs)

- [x] Parse `count`, `resolution`, `return`
- [ ] Multiple Prefer values comma-separated mixed prefs (already partially handled — add tests)
- [ ] Unknown preference keys ignored; unknown values → `400` (tested)
- [ ] Document Go gap: Go ignores `return=`; Rust honors it

---

## 8. Parity test suite

Reference fixtures: `/home/artlu/others_repos/sqlite-rest/integration_*.go`, `fixture_test.go`

- [x] Minimal smoke: allowlist deny + insert/select/patch/delete ([`tests/smoke.rs`](tests/smoke.rs))
- [x] Port select suite (filter/order/limit/count/view) — core cases in [`tests/select.rs`](tests/select.rs)
- [x] Port insert + upsert suite — [`tests/insert.rs`](tests/insert.rs)
- [ ] Port update + PUT suite
- [ ] Port delete suite
- [x] Port security suite (auth + allowlist) — [`tests/auth.rs`](tests/auth.rs)
- [ ] Bookstore example roundtrip matching Go README curls
- [x] Shared raw-HTTP test helpers in [`tests/common/mod.rs`](tests/common/mod.rs); postgrest client still optional

Success gate: `cargo test` covers the behaviors above; no ignored failing parity tests without a note in this file.

---

## 9. Docs + DX

- [x] README quick start ([`README.md`](README.md))
- [ ] Expand README with Prefer / filter examples
- [ ] Document intentional differences from Go (identifier quoting, `return=representation`, `ilike`; plus: `select=` accepts a name matching no column → SQLite renders it as a literal string column via its double-quoted-string fallback where Go 500s `no such column`)
- [ ] Add `examples/bookstore` SQL copy or symlink instructions from Go repo
- [ ] `cargo run -- serve --help` reviewed for flag names matching Go

---

## 10. Release hygiene (later)

- [ ] CI workflow (fmt, clippy -D warnings, test)
- [x] `cargo fmt` / `clippy` clean
- [ ] Version / `Server` header strategy vs Go `ServerVersion`
- [ ] License file (MIT) if publishing

---

## Agent working rules

1. Prefer extending existing modules over new crates.
2. Before changing filter/SQL behavior, read the matching function in `/home/artlu/others_repos/sqlite-rest/query.go`.
3. Every behavioral change gets a test in `tests/` or a `#[cfg(test)]` module next to the code.
4. Keep drop-in CLI flag names stable.
5. Do not implement migrate/metrics/RSA unless the user asks.
6. After a batch of work: run `cargo test`, update checkboxes in this file, summarize what moved `[ ]` → `[x]`.

---

## Suggested next batch (pick in order)

1. **Update/delete parity tests:** port Go PATCH/PUT/DELETE cases; `return=representation` on mutate.
2. **Docs:** README Prefer/filter examples + intentional Go diffs (`return=`, quoting, `ilike`).
3. **Select rename/cast** (`new:col`, `col::type`) or explicitly defer in README.
4. **Error mapping:** rusqlite “no such table” / constraints → stable client messages.

---

## Done definition (v1)

- [ ] `cargo test` green with ports of Go select/insert/update/delete/security suites (core cases)
- [ ] README documents Prefer return/resolution and filter grammar
- [ ] Manual bookstore check against Go README curls succeeds with HS256 token
- [ ] This checklist sections 1–8 have no unmarked critical `[ ]` without an explicit defer note
