use crate::error::{AppResult, ServerError};
use crate::query::CompiledQuery;
use rusqlite::{Connection, OptionalExtension, params_from_iter, types::Value as SqlValue};
use serde_json::{Map, Number, Value as JsonValue};
use std::sync::{Mutex, MutexGuard};

pub struct Db {
    conn: Mutex<Connection>,
}

impl std::fmt::Debug for Db {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Db").finish_non_exhaustive()
    }
}

impl Db {
    /// Open the database at `target`: a file path, or a SQLite `file:` URI
    /// (`file:books.db?mode=ro`) for read-only and other open-time options.
    pub fn open(target: &str) -> AppResult<Self> {
        validate_db_target(target)?;
        let conn = Connection::open(target).map_err(ServerError::internal)?;
        Self::from_connection(conn)
    }

    pub fn open_in_memory() -> AppResult<Self> {
        let conn = Connection::open_in_memory().map_err(ServerError::internal)?;
        Self::from_connection(conn)
    }

    /// Per-connection settings. Foreign keys are enforced; writers wait up to
    /// five seconds for a lock instead of failing immediately with "database is
    /// locked".
    fn from_connection(conn: Connection) -> AppResult<Self> {
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )
        .map_err(ServerError::internal)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn lock(&self) -> AppResult<MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| ServerError::internal("database lock poisoned"))
    }

    pub fn execute(&self, compiled: &CompiledQuery) -> AppResult<usize> {
        let conn = self.lock()?;
        conn.execute(
            &compiled.sql,
            params_from_iter(compiled.params.iter().cloned()),
        )
        .map_err(|err| db_error(err, &compiled.sql))
    }

    pub fn query_maps(&self, compiled: &CompiledQuery) -> AppResult<Vec<Map<String, JsonValue>>> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(&compiled.sql)
            .map_err(|err| db_error(err, &compiled.sql))?;
        let column_names: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();

        let mut rows = stmt
            .query(params_from_iter(compiled.params.iter().cloned()))
            .map_err(|err| db_error(err, &compiled.sql))?;

        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(ServerError::internal)? {
            let mut map = Map::new();
            for (idx, name) in column_names.iter().enumerate() {
                let value: SqlValue = row.get(idx).map_err(ServerError::internal)?;
                map.insert(name.clone(), sql_to_json(value));
            }
            out.push(map);
        }
        Ok(out)
    }

    pub fn query_count(&self, compiled: &CompiledQuery) -> AppResult<i64> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(&compiled.sql)
            .map_err(|err| db_error(err, &compiled.sql))?;
        stmt.query_row(params_from_iter(compiled.params.iter().cloned()), |row| {
            row.get(0)
        })
        .optional()
        .map_err(|err| db_error(err, &compiled.sql))?
        .ok_or_else(|| ServerError::internal("count query returned no rows"))
    }

    pub fn execute_sql(&self, sql: &str) -> AppResult<()> {
        let conn = self.lock()?;
        conn.execute_batch(sql).map_err(ServerError::internal)?;
        Ok(())
    }
}

/// Refuse database targets that would not mean what they look like.
///
/// A `go-sqlite3` DSN such as `books.db?_journal_mode=WAL` is not a file name
/// here: SQLite would happily create an empty database with that literal name
/// and every request would then fail with "no such table". The same goes for
/// the empty string, which opens a throwaway database.
fn validate_db_target(target: &str) -> AppResult<()> {
    if target.is_empty() {
        return Err(ServerError::internal(
            "--db-dsn must be a SQLite file path or a file: URI, not an empty string",
        ));
    }
    if !target.starts_with("file:") && target.contains('?') {
        return Err(ServerError::internal(format!(
            "--db-dsn {target:?} is not a file path. Pass a plain path (open-time options \
            belong in a SQLite URI such as file:books.db?mode=ro)"
        )));
    }
    Ok(())
}

/// rusqlite reports statement-preparation failures as
/// `"<sqlite message> in <statement> at offset <n>"`. Clients get the message
/// only: the statement can be megabytes long and describes the schema.
fn sqlite_message(err: rusqlite::Error, sql: &str) -> String {
    let text = err.to_string();
    let suffix = format!(" in {sql} at offset ");
    match text.rsplit_once(&suffix) {
        Some((message, offset))
            if !offset.is_empty() && offset.bytes().all(|b| b.is_ascii_digit()) =>
        {
            message.to_string()
        }
        _ => text,
    }
}

fn db_error(err: rusqlite::Error, sql: &str) -> ServerError {
    ServerError::internal(sqlite_message(err, sql))
}

fn sql_to_json(value: SqlValue) -> JsonValue {
    match value {
        SqlValue::Null => JsonValue::Null,
        SqlValue::Integer(v) => JsonValue::Number(Number::from(v)),
        SqlValue::Real(v) => Number::from_f64(v)
            .map(JsonValue::Number)
            .unwrap_or(JsonValue::Null),
        SqlValue::Text(v) => JsonValue::String(v),
        // Go serializes []byte as a base64 string via encoding/json.
        SqlValue::Blob(v) => JsonValue::String(encode_blob_base64(&v)),
    }
}

pub(crate) fn encode_blob_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_base64_matches_go_json_encoding() {
        assert_eq!(encode_blob_base64(&[0xde, 0xad, 0xbe, 0xef]), "3q2+7w==");
        assert_eq!(encode_blob_base64(b"a"), "YQ==");
        assert_eq!(encode_blob_base64(b"ab"), "YWI=");
        assert_eq!(encode_blob_base64(b"abc"), "YWJj");
        assert_eq!(encode_blob_base64(b""), "");
    }

    #[test]
    fn prepare_errors_carry_only_the_sqlite_message() {
        let db = Db::open_in_memory().unwrap();
        db.execute_sql("CREATE TABLE books (id INTEGER)").unwrap();
        let conn = db.lock().unwrap();

        // rusqlite's text for this is
        // `no such column: desc in select * from books order by  desc at offset 31`.
        let sql = "select * from books order by  desc";
        let err = conn.prepare(sql).unwrap_err();
        assert_eq!(sqlite_message(err, sql), "no such column: desc");

        // The statement itself can be huge; the message must not echo it.
        let sql = format!("insert into t values ({}?)", "?, ".repeat(40_000));
        let err = conn.prepare(&sql).unwrap_err();
        assert_eq!(sqlite_message(err, &sql), "too many SQL variables");
    }

    #[test]
    fn non_sqlite_errors_keep_their_text() {
        let err = rusqlite::Error::InvalidQuery;
        let text = err.to_string();
        assert_eq!(sqlite_message(err, "select 1"), text);
    }

    #[test]
    fn db_target_rejects_empty_and_dsn_style_names() {
        assert!(validate_db_target("books.db").is_ok());
        assert!(validate_db_target("file:books.db?mode=ro").is_ok());
        assert!(validate_db_target("").is_err());

        let err = validate_db_target("books.db?_journal_mode=WAL").unwrap_err();
        assert!(
            err.message.contains("file:books.db?mode=ro"),
            "{}",
            err.message
        );
    }
}
