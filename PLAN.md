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
- [x] Optional `--auth-disabled` for local tests only — never default on: opt-in flag, mutually exclusive with `--auth-token-file` (clap `ArgGroup` required/exclusive), verified with CLI + HTTP tests ([`src/config.rs`](src/config.rs), [`tests/auth.rs`](tests/auth.rs))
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
- [x] rusqlite “no such table” / constraint errors surface as plain `500` with SQLite's own message text — same as Go (tests in [`tests/update.rs`](tests/update.rs), [`tests/delete.rs`](tests/delete.rs), [`tests/insert.rs`](tests/insert.rs))
- [x] Bad `limit`/`offset`/`Range` values → `500` with Go strconv error text (plain-error mapping parity, [`src/query/select.rs`](src/query/select.rs))
- [x] Malformed JSON payload on write routes → `415` (Go `getInputPayload` swallows decode errors and falls through to `ErrUnsupportedMediaType` — verified against the live Go server); JSON body `null` unmarshals to an empty payload → `400` hint `no columns to insert` like Go ([`tests/insert.rs`](tests/insert.rs) `null_json_body_maps_to_no_columns`)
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
- [x] URL-decoding of query values (basic `%` / `+` decoder in filter module; now also applied to `select`/`order`/`limit`/`offset`/`on_conflict`). Go `net/url` ParseQuery semantics matched: pairs with `;` in the segment or invalid percent escapes are dropped; param names match exactly (case-sensitive `Get`/`Has`), and the `and`/`or` filter keys are case-sensitive like Go's `switch`
- [x] `ilike` lower() emulation verified by test and documented as an intentional difference in README
- [x] Unbalanced parens → `400` (unit test)
- [x] Property tests for the filter grammar (`proptest`): arbitrary unicode never panics the parser; compiled selects only interpolate quoted identifiers, whitelisted keywords, integers, and `*`; accepted clauses always quote their column ([`tests/filter_property.rs`](tests/filter_property.rs))

---

## 4. Query compiler — select

Reference: Go `CompileAsSelect`, `CompileAsExactCount`, `CompileContentRangeHeader`

File: [`src/query/select.rs`](src/query/select.rs)

- [x] `select`, `order`, `limit`, `offset`, `Range` header
- [x] `Prefer: count=exact` → second count query + `206` + `Content-Range` / `Range-Unit` (Content-Range/Range arithmetic wraps like Go's int64; empty `Range:` header falls through to query params; empty select/order/on_conflict parts pass through verbatim so SQLite surfaces its syntax error as `500`)
- [x] Vertical filter rename/cast ported (`new:col`, `col::type`, `new:col::type`) with alias/column validated and cast types accepted as multi-word identifier tokens (Go parity for `double precision`); spaces after `:` trimmed like Go's raw-SQL behavior; upstream `SelectWithAdaptingColumns` ported ([`tests/select.rs`](tests/select.rs))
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
- [x] PATCH/PUT/DELETE with `return=representation` return bodies ([`tests/update.rs`](tests/update.rs), [`tests/delete.rs`](tests/delete.rs))
- [x] PUT without filter → `400` hint `expect to specifiy primary key query` (Go typo kept; documented in README intentional differences) ([`tests/update.rs`](tests/update.rs))
- [x] Multi-row PATCH payload → `400 too many data to update` ([`tests/insert.rs`](tests/insert.rs); empty payloads `[]` / `[{}]` → `400` hint `no columns to insert`, matching Go's check order)

---

## 6. HTTP routes / server

File: [`src/routes.rs`](src/routes.rs)

- [x] Wire all five methods on `/{table}`
- [x] Auth + allowlist layers
- [x] CORS permissive + trace layer
- [x] Normalize `:8080` → `0.0.0.0:8080`
- [x] Graceful shutdown on SIGINT **and** SIGTERM (Go parity; containers stop with SIGTERM) — load-drain behavior not yet exercised
- [x] Concurrent request safety evaluated: 64 parallel reads + 16 parallel writes all succeed through `Mutex<Connection>` + `spawn_blocking` with no deadlock or lost rows ([`tests/concurrency.rs`](tests/concurrency.rs)); connection pool deferred — Go's `database/sql` pools, so revisit `r2d2_sqlite` only if real load shows contention
- [x] Do not block tokio runtime: rusqlite work via `spawn_blocking` ([`src/state.rs`](src/state.rs) `db_*` helpers)

---

## 7. Prefer header

File: [`src/prefer.rs`](src/prefer.rs)

- [x] Parse `count`, `resolution`, `return`
- [x] Multiple Prefer values comma-separated mixed prefs ([`tests/select.rs`](tests/select.rs) `prefer_header_mixed_and_unknown_keys`)
- [x] Unknown preference keys ignored; unknown values → `400` on GET/POST with the raw value casing in the hint; unknown `return=` values ignored everywhere (Go has no `return=` handling) ([`tests/select.rs`](tests/select.rs) `prefer_strict_values_match_go`, [`src/prefer.rs`](src/prefer.rs) unit tests)
- [x] PATCH/PUT/DELETE never parse Prefer strictly — Go parses it only on GET/POST, so writes ignore invalid values ([`tests/update.rs`](tests/update.rs) `patch_junk_prefer_is_ignored`)
- [x] GET parses Prefer after executing the select: an invalid query beats an invalid Prefer header (Go server.go ordering)
- [x] Documented in README intentional differences (`return=representation`, identifier validation, `ilike`; the `select=` DQS-literal divergence is listed there too)

---

## 8. Parity test suite

Reference fixtures: `/home/artlu/others_repos/sqlite-rest/integration_*.go`, `fixture_test.go`

- [x] Minimal smoke: allowlist deny + insert/select/patch/delete ([`tests/smoke.rs`](tests/smoke.rs))
- [x] Port select suite (filter/order/limit/count/view) — core cases in [`tests/select.rs`](tests/select.rs)
- [x] Port insert + upsert suite — [`tests/insert.rs`](tests/insert.rs)
- [x] Port update + PUT suite ([`tests/update.rs`](tests/update.rs))
- [x] Port delete suite ([`tests/delete.rs`](tests/delete.rs))
- [x] Port security suite (auth + allowlist) — [`tests/auth.rs`](tests/auth.rs)
- [x] Bookstore roundtrip with the real binary: Go README curls (by id / by price), count=exact, insert/upsert/patch/delete representation, adapting columns, 401 unauth — all pass
- [x] Shared raw-HTTP test helpers in [`tests/common/mod.rs`](tests/common/mod.rs); postgrest client still optional

Success gate: `cargo test` covers the behaviors above; no ignored failing parity tests without a note in this file.

---

## 9. Docs + DX

- [x] README quick start ([`README.md`](README.md))
- [x] README: filter grammar, shaping, writes/Prefer, intentional differences
- [x] Document intentional differences from Go in README: identifier quoting, `return=representation` (+ Prefer parsing scope on writes), `ilike`, `select=` double-quoted-string literal column (Go 500s `no such column`), 403 Content-Type
- [x] [`examples/bookstore/data.sql`](examples/bookstore/data.sql) (SQLite flavor of the Go seed data), referenced from README quick start
- [x] `serve --help` flags reviewed: `--http-addr`, `--db-dsn`, `--auth-token-file`, `--security-allow-table` — match Go

---

## 10. Release hygiene (later)

- [x] CI workflow (`.github/workflows/ci.yml`: fmt --check, clippy --all-targets -- -D warnings, cargo test)
- [x] `cargo fmt` / `clippy` clean
- [x] `Server` header: `sqlite_rest_rs/<crate version>`, set on success *and* error responses like Go — but the value names our binary, deliberately not Go's `sqlite-rest/<version>`, so operators can tell which implementation answered ([`src/routes.rs`](src/routes.rs), [`src/error.rs`](src/error.rs))
- [x] Every response declares `Content-Type: application/json`, including empty bodies (201/202/200 without `return=representation`) and 405s via `method_not_allowed_fallback` (registered before the `route_layer`s so auth/allowlist still wrap it); Go omits the header on empty bodies and labels JSON errors `text/plain` — intentional divergence, remote consumers gate JSON decoding on the header ([`src/routes.rs`](src/routes.rs), [`tests/smoke.rs`](tests/smoke.rs) `every_response_declares_content_type`)
- [x] `LICENSE` (MIT) — matches the `license = "MIT"` in [`Cargo.toml`](Cargo.toml)

---

## 11. Post-review hardening (done)

A side-by-side review against the Go binary (150 identical requests) surfaced one
process crash and several silent behaviour changes that 91 green tests had
missed, because every fixture had a single shape and nothing exercised the real
binary. Each fix below is pinned by a generated matrix or a process-level test
rather than one hand-picked case.

- [x] Filter parser no longer aborts the process on deeply nested input (stack overflow at ~3 000 levels): nesting capped at 200 → `400 query nesting is too deep` ([`src/query/filter.rs`](src/query/filter.rs) `MAX_FILTER_NESTING`); depth ladder in [`tests/matrix.rs`](tests/matrix.rs), real-binary survival test in [`tests/process.rs`](tests/process.rs)
- [x] JWT: tokens carrying `aud` were rejected by a library default — fixed. Validation now matches Go's parser exactly (jwt/v5 zero-value validator): no claim is required (`sub`-only static tokens accepted), `exp`/`nbf` honoured when present with **zero leeway**, no maximum lifetime cap (`JWT_LEEWAY_SECONDS`/`MAX_TOKEN_LIFETIME_SECONDS` removed). 401 hints are short and library-neutral ([`src/auth.rs`](src/auth.rs); claims matrix in [`tests/matrix.rs`](tests/matrix.rs), hints in [`tests/auth.rs`](tests/auth.rs))
- [x] `--db-dsn` takes a plain path or a SQLite `file:` URI; a go-sqlite3-style DSN or the empty string is refused at startup instead of silently serving a different (empty) database ([`src/db.rs`](src/db.rs) `validate_db_target`; [`tests/process.rs`](tests/process.rs))
- [x] Unknown columns fail loudly in every slot (filters included): bundled SQLite built with `SQLITE_DQS=0` ([`.cargo/config.toml`](.cargo/config.toml)); 10-slot × malformed/unknown identifier matrix in [`tests/matrix.rs`](tests/matrix.rs)
- [x] `500` messages carry SQLite's message only, never the compiled statement ([`src/db.rs`](src/db.rs) `sqlite_message`)
- [x] Request body limit is explicit (100 MiB, was axum's 2 MiB default); `415` is judged before the body is read; `413` uses the JSON error shape ([`src/routes.rs`](src/routes.rs) `JsonPayload`, `MAX_BODY_BYTES`)
- [x] Foreign keys documented as enforced, proven on every write path (README "Foreign keys", [`tests/matrix.rs`](tests/matrix.rs)); `Db::open` and its PRAGMAs are now exercised by tests (file-based opens; in-memory DBs apply the same PRAGMAs)
- [x] README rewritten standalone-first: Authentication, Foreign keys, Limits and safety; "Intentional differences" corrected (stale `select=` note removed; FK, `gte`/`lte`, body cap, `HEAD`, error content-type added)
- [x] Review round on the above: `500` messages now take rusqlite's `SqlInputError.msg` directly — the text-based strip missed the `at offset -1` form and would have echoed the statement there ([`src/db.rs`](src/db.rs) `sqlite_message`; `modern_sqlite` feature made explicit)
- [x] Review round: the no-DQS guarantee is verified at connection time ([`src/db.rs`](src/db.rs) `require_strict_identifiers`), because `.cargo/config.toml` does not follow the crate into a library consumer's workspace or a system-SQLite build
- [x] Review round: an empty token file is an empty HMAC key — a token minted with it needed no secret and was accepted (verified). Now refused at startup, refused per request if truncated while running, and token-file read failures are a `500` server fault rather than a `401` ([`src/routes.rs`](src/routes.rs) `check_token_file`, [`src/auth.rs`](src/auth.rs), [`src/token_cache.rs`](src/token_cache.rs))
- [x] Review round: HS384/HS512 acceptance pinned in-process ([`tests/auth.rs`](tests/auth.rs)); README dev commands match CI (`-D warnings`)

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

1. **Standalone framing:** drop the Go comparison from README/PLAN now that a simple standalone feature set is the target (keep the "Intentional differences" section only as long as it is useful).
2. **Declared-type JSON shaping:** decide whether `BOOLEAN` / `DATETIME`-declared columns should be converted (currently returned exactly as stored — see README "Values keep their SQLite type").
3. **Connection pool** (`r2d2_sqlite`) only if real-world load shows `Mutex<Connection>` contention (§6 evaluation says deferred; a read benchmark against the Go binary showed Rust ahead at 16-way concurrency).

---

## Done definition (v1) — met

- [x] `cargo test` green with ports of Go select/insert/update/delete/security suites (core cases)
- [x] README documents Prefer return/resolution and filter grammar
- [x] Manual bookstore check against Go README curls succeeds with HS256 token
- [x] Sections 1–10: no `[ ]` boxes remain — everything in scope is done; the only open items are explicitly deferred/publishing-related (connection pool on demonstrated contention, postgrest client, crates.io release flow, migrate/metrics/RSA which stay out of scope unless asked)
- [x] §11 post-review hardening: crash, auth, DSN, DQS, error text, body limit and FK docs — 113 tests green, each fix pinned by a matrix or process-level test
