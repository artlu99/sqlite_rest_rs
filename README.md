# sqlite-rest (Rust)

PostgREST-shaped HTTP API over SQLite, in a single Rust binary (`sqlite-rest serve`). It began as a rewrite of [sqlite-rest](https://github.com/b4fun/sqlite-rest) and keeps its request shapes, status codes and error JSON `{message, code?, hint?}`; see [Intentional differences from Go](#intentional-differences-from-go).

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
| `--http-addr` | `0.0.0.0:8080` | listen address |
| `--db-dsn` | required | SQLite database file, or a SQLite `file:` URI (see below) |
| `--auth-token-file` | required unless `--auth-disabled` | HMAC secret for HS256/384/512 JWT; hot-reloaded on mtime change |
| `--auth-disabled` | off | disable JWT auth entirely — local testing only, mutually exclusive with `--auth-token-file` |
| `--security-allow-table` | empty (deny all) | comma-separated tables/views |

`--db-dsn` takes a plain path (`./bookstore.sqlite3`; the file is created if
missing) or a SQLite URI for open-time options, for example
`file:bookstore.sqlite3?mode=ro` to serve a database read-only. Anything else
with a query string is refused at startup — in particular a `go-sqlite3` DSN
such as `bookstore.sqlite3?_journal_mode=WAL` is not a file name here.

Graceful shutdown on SIGINT **and** SIGTERM.

## Authentication

Requests carry `Authorization: Bearer <jwt>`, signed (HS256, HS384 or HS512)
with the secret in the token file. The file's raw bytes are the key — create it
without a trailing newline (`printf 'topsecret' > test.token`).

An empty token file is refused at startup: an empty secret would let anyone
mint tokens. A missing one is only warned about — it may be provisioned after
start — and requests fail with `500` until it exists.

Validation is deliberately permissive about *which* claims a token carries and
strict about the ones it does carry:

- No claim is mandatory. A token with only `sub` — or no claims at all — is
  accepted, so long-lived static API tokens work.
- `exp` and `nbf` are honoured when present, with 60 seconds of leeway for clock
  skew. Expired or not-yet-valid tokens get `401`.
- `aud`, `iss` and `sub` are not compared against anything (no expected values
  are configured), so tokens issued by an identity provider are accepted as long
  as the signature and validity window check out.

## Foreign keys

Foreign key constraints are **enforced** (`PRAGMA foreign_keys = ON`): an insert
or update that references a missing row, or a delete that would orphan one, is
rejected with `500 {"message":"FOREIGN KEY constraint failed"}`. The whole
statement is rejected, so a batch with one dangling row inserts nothing.
Schemas without foreign keys are unaffected.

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
  `500 no such column` in every slot, including filters — a typo such as
  `?status=eq.open` is an error, not a query that silently matches nothing.
- **Filter nesting is capped** at 200 levels of `and(...)` / `or(...)` groups
  and `not.` prefixes; deeper queries get `400 query nesting is too deep`.
- **Request bodies are capped** at 100 MiB; larger payloads get
  `413 {"message":"Payload Too Large"}`. (Bodies are held in memory.)
- **Error messages name the problem, not the statement.** SQLite's own message
  is returned as-is (`no such column: price`, `UNIQUE constraint failed:
  books.id`, `FOREIGN KEY constraint failed`); the compiled SQL is never echoed.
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
Prefer: count=exact                 # adds Content-Range and answers 206
```

`select` supports Go's adapting-column syntax (`alias:col`, `col::type`,
`alias:col::type`); names and cast types are validated.

## Writes

```
POST   /books      # 201; object or array of objects
PATCH  /books?id=eq.1   # 202; filters optional
PUT    /books?id=eq.1   # 200; filters REQUIRED (hint: "expect to specifiy primary key query", Go typo kept)
DELETE /books?id=eq.1   # 202
```

Preferences:

- `Prefer: return=representation` — respond with the affected rows (`RETURNING *`).
- `Prefer: resolution=merge-duplicates|ignore-duplicates` — upsert; target columns
  via `?on_conflict=col1,col2`.
- `Prefer: count=exact` — total count in `Content-Range`, status `206`.

Empty JSON payloads (`[]`, `[{}]`) answer `400` hint `no columns to insert`, like Go.

## Intentional differences from Go

This server started as a rewrite of [b4fun/sqlite-rest](https://github.com/b4fun/sqlite-rest)
and keeps its request shapes. Where it differs on purpose:

- **`Prefer: return=representation` is honored** on POST/PATCH/PUT/DELETE via
  SQLite `RETURNING`; Go ignores it. Because Go never parses `Prefer` on
  PATCH/PUT/DELETE at all, Rust also *ignores invalid preference values* on
  those routes (Go: silent 202/200) and ignores unknown `return=` values
  everywhere (Go has no `return=` handling; unknown `count=`/`resolution=`
  values still answer `400` on GET/POST, with the raw value casing kept in
  the hint).
- **Foreign keys are enforced** (see above); Go leaves them off, so a schema
  that only worked because constraints were ignored will start rejecting
  writes.
- **`gte` and `lte`** are accepted as aliases of `ge` and `le`.
- **Identifiers are validated, unknown columns fail loudly, filter nesting is
  capped at 200, bodies at 100 MiB, and error messages omit the SQL** (see
  [Limits and safety](#limits-and-safety)). Go interpolates identifiers into
  SQL raw, accepts unbounded nesting and bodies, and lets SQLite's
  double-quoted-string fallback turn an unknown column into a string literal.
- **`ilike`** emulates case-insensitivity with `lower(col) LIKE lower(?)`; there
  is no `ILIKE` in SQLite.
- **Errors are `application/json` without a trailing newline**; Go answers
  every error as sniffed `text/plain` and ends every JSON body with `\n`.
- **`HEAD` is served** like `GET` (without a body); Go answers `405`.

Everything else — status codes, error JSON, strconv-style `500` texts, `415`
on malformed JSON bodies, `net/url`-style pair dropping (`;` segments,
invalid escapes), int64-wrapped `Content-Range`, empty-value param semantics,
the `expect to specifiy` typo — is matched to the Go server.

## Development

```bash
cargo test          # full suite; green is the success gate
cargo fmt --check && cargo clippy --all-targets -- -D warnings
```

## License

MIT
