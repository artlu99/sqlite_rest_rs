# sqlite_rest_rs

PostgREST-shaped HTTP API over SQLite, in a single Rust binary (`sqlite_rest_rs serve`; `sqlite_rest_rs --version` prints its version). It began as a rewrite of [sqlite-rest](https://github.com/b4fun/sqlite-rest) and keeps its request shapes, status codes and error JSON `{message, code?, hint?}`; see [Intentional differences from Go](#intentional-differences-from-go).

## Quick start

```bash
# create the bookstore example database (SQLite schema + seed data)
sqlite3 bookstore.sqlite3 < examples/bookstore/data.sql

# mint a test token (HS256 secret)
printf 'topsecret' > test.token

cargo run -- serve \
  --db-dsn ./bookstore.sqlite3 \
  --auth-token-file ./test.token \
  --security-allow-table books \
  --http-addr 127.0.0.1:8080
```

Then mint an HS256 JWT signed with `topsecret` and query:

```bash
export AUTH_TOKEN=<jwt>

# by id
curl -s -H "Authorization: Bearer $AUTH_TOKEN" 'http://127.0.0.1:8080/books?id=eq.1'
# [{"author":"Stephen King","id":1,"price":23.54,"title":"Fairy Tale"}]

# by price
curl -s -H "Authorization: Bearer $AUTH_TOKEN" 'http://127.0.0.1:8080/books?price=lt.10'
```

## CLI flags

| Flag | Default | Meaning |
| --- | --- | --- |
| `--http-addr` | `127.0.0.1:8080` | listen address |
| `--verbose` | off | log every request with the HTTP trace layer |
| `--db-dsn` | required | SQLite database file, or a SQLite `file:` URI (see below) |
| `--db-pool-max` | `8` | SQLite connections kept open (1–256); in-memory databases always get 1 |
| `--max-body-bytes` | `10485760` (10 MiB) | largest request body accepted on the write routes |
| `--request-timeout-secs` | `30` | total time budget for one request, body reads and database work included |
| `--auth-token-file` | required unless `--auth-disabled` | HMAC secret for HS256/384/512 JWT; hot-reloaded on mtime change |
| `--auth-disabled` | off | disable JWT auth entirely — local testing only, mutually exclusive with `--auth-token-file` |
| `--require-exp` | off | refuse tokens that carry no `exp` claim |
| `--security-allow-table` | empty (deny all) | comma-separated tables/views |
| `--cors-origin` | empty (CORS off) | comma-separated allowed origins, or `*` for any |
| `--foreign-keys` | off | enforce `PRAGMA foreign_keys=ON` (SQLite / Go / `sqlite3` CLI default is off; Postgres/PostgREST always enforce) |

`--db-dsn` takes a plain path (`./bookstore.sqlite3`; the file is created if
missing) or a SQLite URI for open-time options, for example
`file:bookstore.sqlite3?mode=ro` to serve a database read-only. Anything else
with a query string is refused at startup — in particular a `go-sqlite3` DSN
such as `bookstore.sqlite3?_journal_mode=WAL` is not a file name here.

Graceful shutdown on SIGINT **and** SIGTERM.

### Connections and journaling

Requests run on a pool of SQLite connections (`--db-pool-max`) rather than one
at a time. A writable database file is switched to **WAL journaling** at
startup, which is what lets readers and the writer work at the same time; the
mode is stored in the file and stays until something switches it back. That
has consequences worth knowing:

- Recent commits can sit in `books.db-wal` rather than in `books.db`. Copying
  the database file alone while the server runs can lose them: back up with
  `sqlite3 books.db ".backup backup.db"` (or `VACUUM INTO`), or stop the
  server first.
- `books.db-wal` and `books.db-shm` appear next to the database, and are
  removed when the last connection closes cleanly.
- A database the server cannot switch — a read-only file, or a filesystem
  without shared memory — is served on its rollback journal instead, where
  readers queue behind the writer. The start-up log line says `wal=false`.

Read-only opens (`mode=ro`) are never converted. An in-memory database is
private to the connection that opened it, so it always gets a pool of one
whatever `--db-pool-max` says.

## Authentication

Requests carry `Authorization: Bearer <jwt>`, signed (HS256, HS384 or HS512)
with the secret in the token file. The file's raw bytes are the key — create it
without a trailing newline (`printf 'topsecret' > test.token`).

**The token file must be private.** On Unix, a file readable by group or other
users (`mode & 0o077`) is refused at startup with an error — `chmod 600` it.
The same check runs on every request, so a rotation that recreates the file
with wider permissions makes requests fail with `500` (and a line in the log)
until the file is tightened again. An empty or missing token file is also a
fatal startup error. These checks are deliberate: an exposed secret lets any
local user mint tokens.

### Token validity policy

Token validation matches the Go implementation exactly (a `golang-jwt/v5`
parser created with `WithValidMethods` only):

- No claim is required — a static token carrying only `sub` is accepted.
  `--require-exp` opts out of exactly this: tokens without `exp` are then
  refused with `401`, hint `token is missing required claim exp`.
- `exp` and `nbf` are honoured when present: an expired or not-yet-valid token
  gets `401`. There is **no leeway** for clock skew; an expiry in the past is
  rejected immediately, like Go.
- `exp` has no maximum lifetime, and `aud`, `iss`, `sub` and `iat` are never
  compared against expected values.

Rotation remains good operational hygiene: rewrite the token file to revoke
the old secret (it is hot-reloaded on mtime change), and prefer shorter `exp`
windows for machine tokens.

## TLS and network exposure

The server speaks **plain HTTP only** — no TLS termination is built in. It binds
to `127.0.0.1` by default, which keeps tokens off the network. If you pass
`--http-addr 0.0.0.0:8080` (or any non-loopback address), put the server behind
a TLS-terminating reverse proxy (nginx, Caddy, etc.) before using it over an
untrusted network. Without TLS, every bearer token travels in cleartext.

CORS is **off by default** — no `Access-Control-Allow-Origin` header is emitted
unless `--cors-origin` is given. List specific origins; use `*` only if you
understand that any website can then read responses from the API.

Every response carries `X-Content-Type-Options: nosniff`.

## Foreign keys

SQLite's default is `PRAGMA foreign_keys=OFF` — a fresh `sqlite3` session does
not enforce foreign keys until you turn them on for that connection. Go
sqlite-rest never enabled them either. This server matches that default.

PostgREST is different: it sits on PostgreSQL, where declared foreign keys are
always enforced (there is no equivalent off-switch). Matching PostgREST's
*HTTP shapes* does not mean matching Postgres FK policy.

Pass `--foreign-keys` to run with `PRAGMA foreign_keys=ON`. Then an insert or
update that references a missing row, or a delete that would orphan one, is
rejected with `400 {"message":"FOREIGN KEY constraint failed"}`. The whole
statement is rejected, so a batch with one dangling row inserts nothing.

Schemas whose insert/update/delete **triggers** write related rows often only
succeed with FKs left off — enabling `--foreign-keys` can make those writes
fail even when a manual `sqlite3` insert still succeeds.

## Filters

Column filters take the shape `col=op.value`; values are URL-decoded.

| Operator | SQL | Example |
| --- | --- | --- |
| `eq` / `neq` | `=` / `!=` | `id=eq.1` |
| `gt` / `ge` / `gte` | `>` / `>=` | `price=gt.10` |
| `lt` / `le` / `lte` | `<` / `<=` | `price=lt.10` |
| `like` | `LIKE` | `title=like.Fairy%` |
| `ilike` | case-insensitive LIKE (emulated with `lower()`) | `title=ilike.fairy%` |
| `in` | `IN (…)` JSON list | `id=in.(1,2,3)` |
| `is` | `IS ?` (`null`, `true`, `false`) | `d=is.null` |
| `col.not.op.v` | negated operator | `id=not.eq.1` |

Nested logical filters, joined with `and` at the top level:

```
?or=(id.eq.1,id.eq.2)              # (id = 1 OR id = 2)
?and=(id.gte.1,id.lte.3)           # (id >= 1 AND id <= 3)
?or=(id.eq.1,not.and(id.gte.3))    # (id = 1 OR (NOT (id >= 3)))
```

Values are always bound as parameters; table and column names are validated
(see [Limits and safety](#limits-and-safety)).

## Limits and safety

- **Identifiers must be plain names** (`[A-Za-z0-9_]`, not starting with a
  digit) wherever a request names a table or column: `select`, `order`,
  `on_conflict`, filter columns and payload keys. Anything else is a
  `400 invalid identifier` before SQL is built.
- **Unknown columns fail loudly.** A name that matches no column is a
  `400 no such column` in every slot, including filters — a typo such as
  `?status=eq.open` is an error, not a query that silently matches nothing.
- **Filter nesting is capped** at 200 levels of `and(...)` / `or(...)` groups
  and `not.` prefixes; deeper queries get `400 query nesting is too deep`.
- **Request bodies are capped** at 10 MiB (`--max-body-bytes`); larger payloads
  get `413 {"message":"Payload Too Large"}` as soon as the limit is crossed,
  without reading the rest. (Bodies are held in memory.)
- **Every request has a time budget**, 30 s by default
  (`--request-timeout-secs`). Its whole head has to arrive within the budget,
  counted from its first byte, and the rest — body and database work — has to
  finish within it. A request that outruns it gets
  `408 {"message":"Request Timeout"}`: a client that announces a body and
  never finishes sending it is dropped, not waited on. Database work that has
  already started cannot be stopped, so a `408` on a write means its outcome
  is unknown — as with any timeout, check before retrying. Two kinds of
  connection are deliberately not closed: one on which a client never sends
  anything, and a keep-alive connection idling between requests. In front of
  an untrusted network, a reverse proxy's idle timeout covers both.
- **A GET without `limit` or `Range` returns one page** of at most 1000 rows
  rather than the whole table (see [Shaping results](#shaping-results)).
- **Client errors are `400`, not `500`.** Unknown columns, bad identifiers,
  constraint violations (foreign-key / unique / check), and invalid integers all
  return `400 Bad Request` with SQLite's message text. Only genuine server
  faults (locking, I/O, disk) return `500`, and those carry a fixed body —
  `{"message":"Internal Server Error"}` — with the details in the server log.
  The compiled SQL is never echoed.
- **Values keep their SQLite type.** Writes bind JSON numbers as integers or
  reals, strings as text, `null` as NULL, and nested objects/arrays as JSON
  text. Reads return integers, reals, text, NULL, and BLOBs as base64 strings;
  declared column types such as `BOOLEAN` or `DATETIME` are not converted.

## Shaping results

```
?select=title,price                 # projection
?select=id_str:id::text,s::int      # rename and cast: cast("id" as text) as "id_str"
?select=d_text:d                    # rename
?order=id.asc.nullsfirst            # asc|desc + nullsfirst|nullslast
?limit=10&offset=20
Range: 0-9                          # same as limit/offset, via header
Prefer: count=exact                 # adds the total to Content-Range and answers 206
```

`select` supports Go's adapting-column syntax (`alias:col`, `col::type`,
`alias:col::type`); names and cast types are validated.

A GET that names neither `limit` nor `Range` returns the first 1000 rows and
says so with `Content-Range: 0-999/*` (and `Range-Unit: items`). Page through
with `limit` and `offset` or a `Range` header; an explicit range is honoured
exactly as asked, including `limit=-1` or `Range: 0-` for "everything". An
`offset` on its own is ignored, as in Go: it only applies together with a
`limit`, so `?offset=1000` alone is still the first page. Without `Prefer: count=exact` the total after the `/` is `*`;
with it, it is the number of rows the filters match, not the page.

### What the API does not restrict

Any authenticated token can read **and write** every table on the allowlist,
including a `PATCH` or `DELETE` with no filter, which updates or removes every
row. The allowlist grants read and write together, as in the Go implementation;
`--auth-disabled` leaves the allowlist as the only control at all. Treat the
bearer token as full access to the allowlisted tables, and leave tables that
must stay read-only off the allowlist or serve their database with a read-only
`file:` URI.

## Writes

Mutation status codes follow [PostgREST](https://docs.postgrest.org/):

```
POST   /books           # 201 Created; empty body by default
PATCH  /books?id=eq.1   # 204 No Content; filters optional
PUT    /books?id=eq.1   # 204 No Content; filters REQUIRED (hint: "expect to specifiy primary key query", Go typo kept)
DELETE /books?id=eq.1   # 204 No Content
```

Without `Prefer: return=representation`, those successes have an **empty body and
no `Content-Type`**. With `return=representation`, PATCH/PUT/DELETE answer
`200` (POST still `201`) with a JSON array of affected rows and
`Preference-Applied: return=representation`. An explicit `return=minimal` is
echoed the same way.

Every successful write carries `Content-Range`, PostgREST-style:

- PATCH/PUT: `0-(n-1)/*` when `n` rows were touched, or `*/*` when none were;
  with `Prefer: count=exact`, the `*` after the slash becomes `n` (so `0-0/1`,
  or `*/0` when nothing matched).
- POST/DELETE: `*/*`, or `*/n` with `count=exact`.

Preferences:

- `Prefer: return=representation` — respond with the affected rows (`RETURNING *`).
- `Prefer: resolution=merge-duplicates|ignore-duplicates` — upsert; target columns
  via `?on_conflict=col1,col2`.
- `Prefer: count=exact` — on GET, total in `Content-Range` and status `206`; on
  writes, puts the affected-row count after the `/` in `Content-Range` and
  echoes `count=exact` in `Preference-Applied`.

Empty JSON payloads (`[]`, `[{}]`) answer `400` hint `no columns to insert`, like Go.

## Intentional differences from Go

This server started as a rewrite of [b4fun/sqlite-rest](https://github.com/b4fun/sqlite-rest)
and keeps its request shapes. Where it differs on purpose:

- **`Server` names our binary**: every response carries
  `Server: sqlite_rest_rs/<version>` (success and error, like Go), instead of
  Go's `sqlite-rest/<version> ...`. Same header behaviour, different value —
  so logs and traces show which implementation served a request.
- **Mutation statuses and `Content-Range` match PostgREST**, not Go: PATCH/PUT/DELETE
  are `204` (or `200` with `return=representation`); POST stays `201`. Minimal
  writes have an empty body and omit `Content-Type`. Writes always carry
  `Content-Range` (`0-(n-1)/*` on updates, `*/*` on inserts/deletes; the total
  after `/` is filled in under `count=exact`). JSON responses (reads, errors,
  and `return=representation`) still declare `application/json`. Go used
  `202` for PATCH/DELETE, sent no mutation `Content-Range`, and labeled error
  bodies `text/plain`.
- **`Prefer: return=representation` is honored** on POST/PATCH/PUT/DELETE via
  SQLite `RETURNING`; Go ignores it. Explicit `return=` / `count=exact` values
  are echoed as `Preference-Applied`. `Prefer` is parsed strictly on all routes:
  unknown `count=`/`resolution=` values answer `400` everywhere, not just on
  GET/POST.
- **Foreign keys stay off by default** (see [Foreign keys](#foreign-keys)):
  that is SQLite's own default (`PRAGMA foreign_keys=OFF`), shared with Go and
  the `sqlite3` CLI. PostgREST/Postgres always enforce FKs; we do not copy that.
  Pass `--foreign-keys` to opt in.
- **`gte` and `lte`** are accepted as aliases of `ge` and `le`.
- **Limits are enforced** (see [Limits and safety](#limits-and-safety)):
  identifiers are validated, unknown columns fail loudly, filter nesting is
  capped at 200, bodies at 10 MiB (`--max-body-bytes`), every request has a
  time budget, a GET without a range is paged at 1000 rows, and error
  responses omit the SQL — `5xx` bodies are fixed. Go interpolates
  identifiers into SQL raw, accepts unbounded nesting, bodies and result sets,
  and lets SQLite's double-quoted-string fallback turn an unknown column into
  a string literal.
- **Requests run on a pool of connections** in WAL journaling mode, so reads
  do not queue behind writes. Go relies on `database/sql`'s pool and whatever
  journal mode the file already has.
- **`--require-exp`** can make the `exp` claim mandatory. Go has no such
  switch: a token without `exp` is valid forever.
- **`ilike`** emulates case-insensitivity with `lower(col) LIKE lower(?)`; there
  is no `ILIKE` in SQLite.
- **Errors are `application/json` without a trailing newline**; Go answers
  every error as sniffed `text/plain` and ends every JSON body with `\n`.
- **`HEAD` is served** like `GET` (without a body); Go answers `405`.
- **The server binds to `127.0.0.1` by default** (loopback only), since it is a
  single-user tool. Use `--http-addr 0.0.0.0:8080` to listen on all interfaces.

Error messages use plain Rust text rather than Go's `strconv.ParseInt` wording,
and `Content-Range` uses saturating arithmetic rather than Go's int64 wrapping.

## Development

```bash
cargo test          # full suite; green is the success gate
cargo fmt --check && cargo clippy --all-targets -- -D warnings
cargo audit         # dependency vulnerability scan (also gated in CI)
```

Requires Rust 1.89 or newer (MSRV set by `rusqlite` 0.41).

### Portable release binary

The release profile is tuned for size (full LTO, stripped, panic=abort). To
produce a **static, self-contained** binary with no glibc dependency:

```bash
# one-time setup (Debian/Ubuntu; adjust for your distro)
sudo apt-get install musl-tools
rustup target add x86_64-unknown-linux-musl

cargo build --release --target x86_64-unknown-linux-musl
# -> target/x86_64-unknown-linux-musl/release/sqlite_rest_rs
```

The artifact is a stripped static-pie ELF (~3.2 MB). The musl linker, bundled
SQLite C compiler, and `SQLITE_DQS=0` flag are configured in
[`.cargo/config.toml`](.cargo/config.toml). Native glibc builds still work with
plain `cargo build --release`.

## License

MIT
