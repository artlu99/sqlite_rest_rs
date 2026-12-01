# sqlite-rest (Rust)

Drop-in Rust rewrite skeleton of [sqlite-rest](https://github.com/b4fun/sqlite-rest): serve a PostgREST-shaped HTTP API over SQLite.

## Status

Scaffold for allowlisted **GET / POST / PATCH / PUT / DELETE** on tables and views, including:

- nested `and` / `or` / `not` filters
- upsert via `Prefer: resolution=…` and `on_conflict`
- `Prefer: return=representation` (SQLite `RETURNING`)
- HS256 Bearer JWT from `--auth-token-file`

## Quick start

```bash
cargo run -- serve \
  --db-dsn ./bookstore.sqlite3 \
  --auth-token-file ./test.token \
  --security-allow-table books \
  --http-addr 127.0.0.1:8080
```

## CLI flags (parity with Go `serve`)

| Flag | Default | Meaning |
| --- | --- | --- |
| `--http-addr` | `:8080` | listen address |
| `--db-dsn` | required | SQLite path / DSN |
| `--auth-token-file` | required | HMAC secret for HS256 JWT |
| `--security-allow-table` | empty (deny all) | comma-separated tables/views |

## License

MIT
