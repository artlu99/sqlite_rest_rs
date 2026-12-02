# sqlite-rest (Rust)

Drop-in Rust rewrite of [sqlite-rest](https://github.com/b4fun/sqlite-rest): serve a PostgREST-shaped HTTP API over SQLite.

Single crate, one binary (`sqlite-rest serve`), same CLI flags, same status codes and error JSON shape `{message, code?, hint?}`.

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

Then mint an HS256 JWT signed with `topsecret` (any claims are accepted; see the
[Go README](https://github.com/b4fun/sqlite-rest#generate-authentication-token)) and query:

```bash
export AUTH_TOKEN=<jwt>

# by id
curl -s -H "Authorization: Bearer $AUTH_TOKEN" 'http://127.0.0.1:8080/books?id=eq.1'
# [{"author":"Stephen King","id":1,"price":23.54,"title":"Fairy Tale"}]

# by price
curl -s -H "Authorization: Bearer $AUTH_TOKEN" 'http://127.0.0.1:8080/books?price=lt.10'
```

## CLI flags (parity with Go `serve`)

| Flag | Default | Meaning |
| --- | --- | --- |
| `--http-addr` | `0.0.0.0:8080` | listen address |
| `--db-dsn` | required | SQLite path / DSN |
| `--auth-token-file` | required unless `--auth-disabled` | HMAC secret for HS256/384/512 JWT; hot-reloaded on mtime change |
| `--auth-disabled` | off | disable JWT auth entirely — local testing only, mutually exclusive with `--auth-token-file` |
| `--security-allow-table` | empty (deny all) | comma-separated tables/views |

Graceful shutdown on SIGINT **and** SIGTERM.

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

Values are always bound as parameters; table/column names are validated.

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

- **`Prefer: return=representation` is honored** on POST/PATCH/PUT/DELETE via
  SQLite `RETURNING`; Go ignores it. Because Go never parses `Prefer` on
  PATCH/PUT/DELETE at all, Rust also *ignores invalid preference values* on
  those routes (Go: silent 202/200) and ignores unknown `return=` values
  everywhere (Go has no `return=` handling; unknown `count=`/`resolution=`
  values still answer `400` on GET/POST, with the raw value casing kept in
  the hint).
- **`?select=` with a name matching no column** returns `200` with a
  literal-string column (SQLite's double-quoted-string fallback) where Go
  answers `500 no such column`.
- **`403 Access Restricted` bodies** are `application/json`; the Go server's
  security middleware answers `text/plain` with the same JSON body.
- **Identifiers are validated.** Go interpolates `select`/`order`/`on_conflict`
  input into SQL raw (its own code carries a FIXME about injection). This
  rewrite validates every piece against the `[A-Za-z0-9_]` charset and rejects
  anything else with `400 invalid identifier`; `order` direction slots are
  whitelisted to `asc|desc|nullsfirst|nullslast` (`400` instead of Go's SQLite
  `500` on garbage).
- **`ilike`** emulates case-insensitivity with `lower(col) LIKE lower(?)`; there
  is no `ILIKE` in SQLite.

Everything else — status codes, error JSON, strconv-style `500` texts, `415`
on malformed JSON bodies, `net/url`-style pair dropping (`;` segments,
invalid escapes), int64-wrapped `Content-Range`, empty-value param semantics,
the `expect to specifiy` typo — is matched to the Go server, verified against
the upstream integration suite.

## Development

```bash
cargo test          # full suite; green is the success gate
cargo fmt && cargo clippy --all-targets
```

## License

MIT
