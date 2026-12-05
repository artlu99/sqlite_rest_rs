use crate::error::{AppResult, ServerError};
use crate::query::CompiledQuery;
use axum::http::StatusCode;
use rusqlite::{
    Connection, Error as SqliteError, OptionalExtension, ffi::ErrorCode as SqliteCode,
    params_from_iter, types::Value as SqlValue, types::ValueRef as SqlValueRef,
};
use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};
use serde_json::Number;
use std::collections::BTreeMap;
use std::ops::{Deref, DerefMut};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

/// A fixed pool of SQLite connections. Every connection carries the same
/// per-connection settings, so any of them can serve any request.
///
/// Writable file databases are switched to WAL journalling, which lets readers
/// and the writer work at the same time instead of queueing behind each other.
/// A pool of more than one connection only pays off in that mode: on a
/// rollback-journal database a writer still excludes every reader.
pub struct Db {
    pool: Pool,
}

impl std::fmt::Debug for Db {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Db").finish_non_exhaustive()
    }
}

impl Db {
    /// Open the database at `target` with a pool of up to `pool_max`
    /// connections: a file path, or a SQLite `file:` URI
    /// (`file:books.db?mode=ro`) for read-only and other open-time options.
    ///
    /// What the target is, is taken from SQLite rather than from how the
    /// string is spelled, and decides the pool. An in-memory database is
    /// private to the connection that opened it and gets exactly one; so does
    /// `cache=shared`, whose table locks do not wait for one another. A
    /// writable file gets the pool asked for, on WAL. One that cannot be
    /// switched keeps a single connection, since on a rollback journal extra
    /// connections would only contend. A read-only database keeps the pool,
    /// readers never blocking one another. A target that cannot be opened, or
    /// that is not a database, is an error here, before anything is served.
    pub fn open(target: &str, pool_max: usize, foreign_keys: bool) -> AppResult<Self> {
        validate_db_target(target)?;
        Self::open_pool(target, pool_max, foreign_keys)
    }

    /// A private in-memory database backed by a single connection.
    pub fn open_in_memory() -> AppResult<Self> {
        Self::open_pool(":memory:", 1, false)
    }

    /// Like [`Self::open_in_memory`], with foreign-key enforcement enabled.
    pub fn open_in_memory_with_foreign_keys() -> AppResult<Self> {
        Self::open_pool(":memory:", 1, true)
    }

    /// Number of connections in the pool, idle or in use.
    pub fn pool_size(&self) -> usize {
        self.pool.size
    }

    fn open_pool(target: &str, pool_max: usize, foreign_keys: bool) -> AppResult<Self> {
        let mut connections = vec![connect(target, foreign_keys)?];
        // `path()` is empty for exactly the databases no other connection can
        // share, however the target spelled them: in-memory and temporary.
        let wal = if connections[0].path() == Some("") {
            warn_pool_ignored(
                pool_max,
                "an in-memory database is private to the connection that opened it",
            );
            false
        } else if has_shared_cache(target) {
            warn_pool_ignored(
                pool_max,
                "cache=shared locks whole tables per connection without waiting, so connections cannot run at once",
            );
            false
        } else {
            switch_to_wal(&mut connections, pool_max.max(1), target, foreign_keys)?
        };
        tracing::info!(
            pool = connections.len(),
            wal,
            foreign_keys,
            "database opened"
        );

        Ok(Self {
            pool: Pool::new(connections),
        })
    }

    pub fn execute(&self, compiled: &CompiledQuery) -> AppResult<usize> {
        let conn = self.pool.acquire();
        conn.execute(
            &compiled.sql,
            params_from_iter(compiled.params.iter().cloned()),
        )
        .map_err(db_error)
    }

    /// Run a query and return its rows as a compact JSON array
    /// (`[{"col":value,…},…]`), written while the rows are read. A result set
    /// is never held in memory as JSON values, only as the finished text.
    ///
    /// Object keys are sorted, and a column that appears twice keeps its last
    /// value — the shape of the `serde_json::Map` rows this replaced, and of
    /// Go's `encoding/json`.
    ///
    /// Column names are taken from the statement once it has produced its
    /// first row, and not before. A statement is compiled against the schema
    /// its connection held when it was prepared, and nothing but a step
    /// notices a change made to the schema since — the sqlite3 shell, a
    /// migration while the server runs — and prepares it again; until then
    /// it reports the old columns.
    /// Run a query and return its rows as a compact JSON array together with
    /// how many rows that array holds (used for mutation `Content-Range`).
    pub fn query_json(&self, compiled: &CompiledQuery) -> AppResult<(Vec<u8>, usize)> {
        let conn = self.pool.acquire();
        // Repeated SQL shapes skip SQLite's parse and plan steps.
        let mut stmt = conn.prepare_cached(&compiled.sql).map_err(db_error)?;
        let mut rows = stmt
            .query(params_from_iter(compiled.params.iter().cloned()))
            .map_err(db_error)?;

        let mut out = Vec::new();
        let mut serializer = serde_json::Serializer::new(&mut out);
        let mut array = serializer
            .serialize_seq(None)
            .map_err(ServerError::internal)?;

        // The first row's cells are taken out before its names are read: a
        // row and its statement cannot be borrowed at the same time, and
        // reading its cells is the row's last use.
        let mut keys = Vec::new();
        let mut row_count = 0usize;
        if let Some(first) = rows.next().map_err(ServerError::internal)? {
            let cells = cells_of(first)?;
            keys = column_keys(
                rows.as_ref()
                    .expect("a row was stepped, so the statement is live")
                    .column_names(),
            );
            array
                .serialize_element(&JsonRow {
                    keys: &keys,
                    values: RowValues::Copied(&cells),
                })
                .map_err(ServerError::internal)?;
            row_count = 1;
        }
        while let Some(row) = rows.next().map_err(ServerError::internal)? {
            array
                .serialize_element(&JsonRow {
                    keys: &keys,
                    values: RowValues::Live(row),
                })
                .map_err(ServerError::internal)?;
            row_count += 1;
        }
        SerializeSeq::end(array).map_err(ServerError::internal)?;
        Ok((out, row_count))
    }

    pub fn query_count(&self, compiled: &CompiledQuery) -> AppResult<i64> {
        let conn = self.pool.acquire();
        let mut stmt = conn.prepare_cached(&compiled.sql).map_err(db_error)?;
        stmt.query_row(params_from_iter(compiled.params.iter().cloned()), |row| {
            row.get(0)
        })
        .optional()
        .map_err(db_error)?
        .ok_or_else(|| ServerError::internal("count query returned no rows"))
    }

    pub fn execute_sql(&self, sql: &str) -> AppResult<()> {
        let conn = self.pool.acquire();
        conn.execute_batch(sql).map_err(ServerError::internal)?;
        Ok(())
    }
}

/// Open one connection with the settings every connection carries: optional
/// foreign-key enforcement, and writers waiting up to five seconds for a lock
/// instead of failing at once with "database is locked". Both are
/// per-connection settings, so they are set on each.
fn connect(target: &str, foreign_keys: bool) -> AppResult<Connection> {
    let conn = Connection::open(target).map_err(ServerError::internal)?;
    let fk = if foreign_keys { "ON" } else { "OFF" };
    conn.execute_batch(&format!(
        "PRAGMA foreign_keys = {fk};
         PRAGMA busy_timeout = 5000;"
    ))
    .map_err(ServerError::internal)?;
    require_strict_identifiers(&conn)?;
    Ok(conn)
}

/// Say so when the pool asked for cannot be given.
fn warn_pool_ignored(pool_max: usize, why: &str) {
    if pool_max > 1 {
        tracing::warn!("--db-pool-max {pool_max} ignored: {why}");
    }
}

/// Whether a `file:` URI asks for `cache=shared`. SQLite compares the
/// parameter's name and value exactly, upper case included, and lets a later
/// `cache=` override an earlier one; this does the same.
fn has_shared_cache(target: &str) -> bool {
    let Some((_, query)) = target.split_once('?') else {
        return false;
    };
    if !target.starts_with("file:") {
        return false;
    }
    let mut cache = None;
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        if key == "cache" {
            cache = Some(value);
        }
    }
    cache.as_deref() == Some("shared")
}

/// Switch a writable file database to WAL and complete the pool around it.
/// Returns whether WAL is in effect.
fn switch_to_wal(
    connections: &mut Vec<Connection>,
    size: usize,
    target: &str,
    foreign_keys: bool,
) -> AppResult<bool> {
    // WAL is recorded in the database file, but a connection only adopts it
    // once it reads a non-empty file, so each one is switched explicitly.
    match enable_wal(&connections[0]) {
        Ok(()) => {
            while connections.len() < size {
                let conn = connect(target, foreign_keys)?;
                enable_wal(&conn).map_err(|failure| {
                    ServerError::internal(format!(
                        "a pooled connection could not be put into WAL mode: {failure}"
                    ))
                })?;
                connections.push(conn);
            }
            Ok(true)
        }
        Err(failure @ WalFailure::Unusable(_)) => Err(ServerError::internal(format!(
            "--db-dsn {target:?} cannot be served: {failure}"
        ))),
        Err(WalFailure::ReadOnly) => {
            tracing::info!("database is read-only; its journal mode is left as it is");
            while connections.len() < size {
                connections.push(connect(target, foreign_keys)?);
            }
            Ok(false)
        }
        Err(WalFailure::Refused(reason)) => {
            tracing::warn!(
                "could not enable WAL journaling ({reason}); serving on the database's own journal \
                 with one connection, where readers and the writer would otherwise block each other"
            );
            connections.truncate(1);
            Ok(false)
        }
    }
}

/// Why a database could not be switched to WAL.
enum WalFailure {
    /// Not a database, or a damaged one: nothing could be served from it.
    Unusable(SqliteError),
    /// Read-only, or in a directory that is. Readers share a rollback journal
    /// without blocking one another, so the pool can stay.
    ReadOnly,
    /// Writable but not switchable. On a rollback journal a writer excludes
    /// every reader, so only one connection is kept.
    Refused(String),
}

impl std::fmt::Display for WalFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unusable(err) => write!(f, "{}", sqlite_message(err)),
            Self::ReadOnly => write!(f, "the database is read-only"),
            Self::Refused(reason) => write!(f, "{reason}"),
        }
    }
}

/// Put `conn` into WAL mode, or say why it could not be.
fn enable_wal(conn: &Connection) -> Result<(), WalFailure> {
    let mode: String = conn
        .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
        .map_err(wal_failure)?;
    if mode.eq_ignore_ascii_case("wal") {
        Ok(())
    } else {
        Err(WalFailure::Refused(format!("journal mode is {mode}")))
    }
}

/// What SQLite failing to switch a database to WAL means for serving it.
/// Matched on primary codes, so every extended form is covered as well.
fn wal_failure(err: SqliteError) -> WalFailure {
    match err.sqlite_error_code() {
        Some(SqliteCode::NotADatabase | SqliteCode::DatabaseCorrupt) => WalFailure::Unusable(err),
        // Read-only, or in a directory too tight for the journal files:
        // reads still work and never block one another.
        Some(SqliteCode::ReadOnly | SqliteCode::CannotOpen) => WalFailure::ReadOnly,
        _ => WalFailure::Refused(sqlite_message(&err)),
    }
}

/// Connections waiting to be used. Callers never run code of their own under
/// the lock, so the state is consistent whenever the lock is released and a
/// panic elsewhere cannot leave it unusable; a poisoned lock is therefore
/// ignored rather than turned into a permanent failure.
struct Pool {
    /// Connections in existence, idle or checked out. Fixed at startup.
    size: usize,
    state: Mutex<PoolState>,
    released: Condvar,
}

struct PoolState {
    idle: Vec<Connection>,
}

impl Pool {
    fn new(connections: Vec<Connection>) -> Self {
        let size = connections.len();
        Self {
            size,
            state: Mutex::new(PoolState { idle: connections }),
            released: Condvar::new(),
        }
    }

    /// Take a connection, waiting for one to be released if all are in use.
    fn acquire(&self) -> PooledConnection<'_> {
        let conn = {
            let mut state = self.lock();
            while state.idle.is_empty() {
                state = self
                    .released
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            state.idle.pop().expect("checked above")
        };
        PooledConnection {
            pool: self,
            conn: Some(conn),
        }
    }

    fn lock(&self) -> MutexGuard<'_, PoolState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A connection checked out of the pool; handing it back is what the drop
/// does, so an early return or a panicking caller cannot leak it.
struct PooledConnection<'a> {
    pool: &'a Pool,
    conn: Option<Connection>,
}

impl Deref for PooledConnection<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.conn.as_ref().expect("held until the guard drops")
    }
}

impl DerefMut for PooledConnection<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        self.conn.as_mut().expect("held until the guard drops")
    }
}

impl Drop for PooledConnection<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            self.pool.lock().idle.push(conn);
            self.pool.released.notify_one();
        }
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

/// SQLite's own message for a failed statement.
///
/// rusqlite reports statement-preparation failures as
/// `SqliteError::SqlInputError { msg, sql, offset }`; the statement can be
/// megabytes long, so only the message is passed on. Runtime errors
/// (`SqliteError::SqliteFailure`) carry the message in the optional string.
fn sqlite_message(err: &SqliteError) -> String {
    match err {
        SqliteError::SqlInputError { msg, .. } => msg.clone(),
        SqliteError::SqliteFailure(_, Some(msg)) => msg.clone(),
        other => other.to_string(),
    }
}

/// Classify a SQLite error as a client fault (400) or a server fault (500).
///
/// Schema and constraint problems (`no such column`, `no such table`,
/// foreign-key / unique / check violations, too many SQL variables) are caused
/// by the request, not the server, so they are `400`. Locking, I/O, and
/// memory failures are server faults and stay `500`.
fn db_error(err: SqliteError) -> ServerError {
    let msg = sqlite_message(&err);
    let status = match &err {
        SqliteError::SqlInputError { msg, .. } if is_client_fault(msg) => StatusCode::BAD_REQUEST,
        SqliteError::SqliteFailure(_, Some(msg)) if is_client_fault(msg) => StatusCode::BAD_REQUEST,
        SqliteError::QueryReturnedNoRows => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    ServerError::new(status, msg)
}

/// Whether a SQLite error message describes a problem with the request
/// (bad column/table name, constraint violation) rather than the server.
fn is_client_fault(msg: &str) -> bool {
    msg.contains("no such column")
        || msg.contains("no such table")
        || msg.contains("has no column named")
        || msg.contains("FOREIGN KEY constraint failed")
        || msg.contains("UNIQUE constraint failed")
        || msg.contains("CHECK constraint failed")
        || msg.contains("NOT NULL constraint failed")
        || msg.contains("datatype mismatch")
        || msg.contains("because it is a view")
        || msg.contains("too many SQL variables")
}

/// Every identifier this server emits is double-quoted. With SQLite's
/// "double-quoted string" fallback in effect, a quoted name that matches no
/// column becomes a string literal, so a filter on a typo quietly matches
/// nothing. The bundled build turns the fallback off (`.cargo/config.toml`);
/// verify that here, since a library consumer or a system SQLite may not.
fn require_strict_identifiers(conn: &Connection) -> AppResult<()> {
    const PROBE: &str = r#"select "__sqlite_rest_probe__" where 0"#;
    match conn.prepare(PROBE) {
        Err(ref err) if sqlite_message(err).contains("no such column") => Ok(()),
        Err(err) => {
            let message = sqlite_message(&err);
            Err(ServerError::internal(format!(
                "checking SQLite configuration: {message}"
            )))
        }
        Ok(_) => Err(ServerError::internal(
            "SQLite was built with the double-quoted-string fallback (SQLITE_DQS); \
             build it with SQLITE_DQS=0 so that unknown columns are errors",
        )),
    }
}

/// One row's keys in output order: sorted by name, and a name that occurs
/// twice keeps its last column.
struct ColumnKey {
    name: String,
    index: usize,
}

fn column_keys<'a>(names: impl Iterator<Item = &'a str>) -> Vec<ColumnKey> {
    let mut keys: BTreeMap<&str, usize> = BTreeMap::new();
    for (index, name) in names.enumerate() {
        keys.insert(name, index);
    }
    keys.into_iter()
        .map(|(name, index)| ColumnKey {
            name: name.to_string(),
            index,
        })
        .collect()
}

/// A row as a JSON object, serialized straight from SQLite without building
/// the intermediate `serde_json::Value`s.
struct JsonRow<'a, 'b> {
    keys: &'a [ColumnKey],
    values: RowValues<'a, 'b>,
}

/// Where a row's cells come from: the statement, or a copy taken from it.
enum RowValues<'a, 'b> {
    Live(&'b rusqlite::Row<'b>),
    Copied(&'a [SqlValue]),
}

impl RowValues<'_, '_> {
    fn get(&self, index: usize) -> rusqlite::Result<SqlValueRef<'_>> {
        match self {
            Self::Live(row) => row.get_ref(index),
            Self::Copied(cells) => cells
                .get(index)
                .ok_or(SqliteError::InvalidColumnIndex(index))
                .map(SqlValueRef::from),
        }
    }
}

impl Serialize for JsonRow<'_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.keys.len()))?;
        for key in self.keys {
            let value = self
                .values
                .get(key.index)
                .map_err(serde::ser::Error::custom)?;
            map.serialize_entry(&key.name, &JsonCell(value))?;
        }
        map.end()
    }
}

/// The cells of a row whose column count is not known yet: read index by
/// index until the statement reports that there is no such column.
fn cells_of(row: &rusqlite::Row<'_>) -> AppResult<Vec<SqlValue>> {
    let mut cells = Vec::new();
    for index in 0.. {
        match row.get_ref(index) {
            Ok(value) => cells.push(SqlValue::try_from(value).map_err(ServerError::internal)?),
            Err(SqliteError::InvalidColumnIndex(_)) => return Ok(cells),
            Err(err) => return Err(ServerError::internal(err)),
        }
    }
    Err(ServerError::internal(
        "a row with more columns than can be counted",
    ))
}

/// A SQLite value as JSON: text as a string, integers and reals as numbers, a
/// non-finite real as `null`, and a BLOB as the base64 string Go's
/// `encoding/json` gives a `[]byte`.
struct JsonCell<'a>(SqlValueRef<'a>);

impl Serialize for JsonCell<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            SqlValueRef::Null => serializer.serialize_unit(),
            SqlValueRef::Integer(v) => serializer.serialize_i64(v),
            SqlValueRef::Real(v) => match Number::from_f64(v) {
                Some(number) => number.serialize(serializer),
                None => serializer.serialize_unit(),
            },
            // Text is validated on the way out, exactly as `Value::Text`
            // would be: a cell that is not UTF-8 is a server fault.
            SqlValueRef::Text(v) => {
                serializer.serialize_str(std::str::from_utf8(v).map_err(serde::ser::Error::custom)?)
            }
            SqlValueRef::Blob(v) => serializer.serialize_str(&encode_blob_base64(v)),
        }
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
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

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
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE books (id INTEGER)")
            .unwrap();

        // rusqlite's text for this is
        // `no such column: desc in select * from books order by  desc at offset 31`.
        let err = conn
            .prepare("select * from books order by  desc")
            .unwrap_err();
        assert_eq!(sqlite_message(&err), "no such column: desc");

        // The statement itself can be huge; the message must not echo it.
        let err = conn
            .prepare(&format!("insert into t values ({}?)", "?, ".repeat(40_000)))
            .unwrap_err();
        assert_eq!(sqlite_message(&err), "too many SQL variables");
    }

    #[test]
    fn non_sqlite_errors_keep_their_text() {
        let err = SqliteError::InvalidQuery;
        let text = err.to_string();
        assert_eq!(sqlite_message(&err), text);
    }

    #[test]
    fn bundled_sqlite_rejects_unknown_quoted_names() {
        let db = Db::open_in_memory().unwrap();

        // A quoted name that matches nothing is an error, not a string literal.
        let err = db
            .execute_sql(r#"insert into "__sqlite_rest_probe__" default values"#)
            .unwrap_err();
        assert!(err.message.contains("no such table"), "{}", err.message);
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

    #[test]
    fn a_database_no_other_connection_can_share_gets_no_pool() {
        // However the target is spelled, SQLite reports no path for exactly
        // the databases that are private to the connection that opened them:
        // in-memory ones, and temporary ones.
        for target in [
            ":memory:",
            "file::memory:",
            "file::memory:?cache=shared",
            "file:books?mode=memory&cache=shared",
            "file:%3Amemory:",
            "file:books.db?mode=memory",
            "file:",
        ] {
            assert_eq!(Db::open_pool(target, 8, false).unwrap().pool_size(), 1, "{target}");
        }
    }

    #[test]
    fn shared_cache_is_recognized_exactly_as_sqlite_reads_it() {
        assert!(has_shared_cache("file:books.db?cache=shared"));
        assert!(has_shared_cache("file:books.db?mode=rw&cache=sh%61red"));
        assert!(has_shared_cache("file:books.db?cache=private&cache=shared"));

        // SQLite matches the name and the value exactly and lets a later
        // `cache=` win, so none of these asks for a shared cache.
        for target in [
            "books.db?cache=shared",
            "file:books.db?Cache=shared",
            "file:books.db?cache=Shared",
            "file:books.db?xcache=shared",
            "file:books.db?cache=shared&cache=private",
            "file:books.db",
        ] {
            assert!(!has_shared_cache(target), "{target}");
        }

        // Shared-cache table locks do not wait for one another: one connection.
        let dir = tempfile::tempdir().unwrap();
        let target = format!("file:{}?cache=shared", dir.path().join("b.db").display());
        assert_eq!(Db::open_pool(&target, 4, false).unwrap().pool_size(), 1);
    }

    #[test]
    fn column_keys_are_sorted_and_last_duplicate_wins() {
        let keys = column_keys(["id", "title", "id"].into_iter());
        let shape: Vec<(&str, usize)> = keys.iter().map(|k| (k.name.as_str(), k.index)).collect();
        assert_eq!(shape, [("id", 2), ("title", 1)]);

        assert!(column_keys([].into_iter()).is_empty());
    }

    #[test]
    fn only_an_unusable_database_is_fatal_at_startup() {
        use rusqlite::ffi::{
            SQLITE_BUSY, SQLITE_CANTOPEN, SQLITE_CORRUPT, SQLITE_FULL, SQLITE_IOERR, SQLITE_LOCKED,
            SQLITE_NOMEM, SQLITE_NOTADB, SQLITE_READONLY,
        };
        let failure = |code| {
            wal_failure(SqliteError::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                Some("message".into()),
            ))
        };
        assert!(matches!(failure(SQLITE_NOTADB), WalFailure::Unusable(_)));
        assert!(matches!(failure(SQLITE_CORRUPT), WalFailure::Unusable(_)));
        assert!(matches!(failure(SQLITE_READONLY), WalFailure::ReadOnly));
        assert!(matches!(failure(SQLITE_CANTOPEN), WalFailure::ReadOnly));
        // Anything else is a writable database left on its own journal.
        for code in [
            SQLITE_IOERR,
            SQLITE_BUSY,
            SQLITE_LOCKED,
            SQLITE_FULL,
            SQLITE_NOMEM,
        ] {
            assert!(
                matches!(failure(code), WalFailure::Refused(_)),
                "code {code}"
            );
        }
    }

    fn select(db: &Db, sql: &str) -> String {
        String::from_utf8(db.query_json(&CompiledQuery::new(sql, vec![])).unwrap().0).unwrap()
    }

    /// The realistic case: the schema changes under a running server, from
    /// another connection to the same file.
    #[test]
    fn a_schema_change_by_another_connection_is_seen_by_cached_statements() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("books.db");
        let target = target.to_str().unwrap();
        let db = Db::open(target, 1, false).unwrap();
        db.execute_sql("CREATE TABLE t (a)").unwrap();
        let select = || CompiledQuery::new("select * from t", vec![]);

        // This run leaves the statement in the cache.
        assert_eq!(db.query_json(&select()).unwrap().0, b"[]");

        let other = Connection::open(target).unwrap();
        other
            .execute_batch(
                "INSERT INTO t VALUES (1); ALTER TABLE t ADD COLUMN b; UPDATE t SET b = 2;",
            )
            .unwrap();
        assert_eq!(db.query_json(&select()).unwrap().0, br#"[{"a":1,"b":2}]"#);

        other.execute_batch("ALTER TABLE t DROP COLUMN a").unwrap();
        assert_eq!(db.query_json(&select()).unwrap().0, br#"[{"b":2}]"#);
    }

    /// Statements are cached, but a schema change made elsewhere (the sqlite3
    /// shell, a library consumer) is only picked up when a cached statement
    /// is first stepped. The columns must be the ones actually returned.
    #[test]
    fn column_names_follow_a_schema_change_made_elsewhere() {
        let db = Db::open_in_memory().unwrap();
        db.execute_sql("CREATE TABLE t (a)").unwrap();
        let select = || CompiledQuery::new("select * from t", vec![]);

        // This run is what leaves the statement in the cache.
        assert_eq!(db.query_json(&select()).unwrap().0, b"[]");

        db.execute_sql("ALTER TABLE t ADD COLUMN b; INSERT INTO t VALUES (1, 2)")
            .unwrap();
        assert_eq!(db.query_json(&select()).unwrap().0, br#"[{"a":1,"b":2}]"#);

        db.execute_sql("ALTER TABLE t DROP COLUMN a").unwrap();
        assert_eq!(db.query_json(&select()).unwrap().0, br#"[{"b":2}]"#);

        // The same for a write that returns rows: its result must not lose a
        // column, and it must not be reported as failed once it has run.
        db.execute_sql("CREATE TABLE u (x)").unwrap();
        let insert = || {
            CompiledQuery::new(
                r#"insert into "u" ("x") values (?) returning *"#,
                vec![rusqlite::types::Value::Integer(9)],
            )
        };
        assert_eq!(db.query_json(&insert()).unwrap().0, br#"[{"x":9}]"#);
        db.execute_sql("ALTER TABLE u ADD COLUMN y").unwrap();
        assert_eq!(
            db.query_json(&insert()).unwrap().0,
            br#"[{"x":9,"y":null}]"#
        );
    }

    #[test]
    fn rows_serialize_like_materialized_maps() {
        let db = Db::open_in_memory().unwrap();
        db.execute_sql(
            "CREATE TABLE t (b REAL, a BLOB, c TEXT);
             INSERT INTO t VALUES (2.5, X'DEADBEEF', NULL);
             INSERT INTO t VALUES (9e999, NULL, 'te\"xt' || char(10));",
        )
        .unwrap();

        // Keys are sorted; a BLOB is base64; an infinite real is null.
        assert_eq!(
            select(&db, "select * from t"),
            "[{\"a\":\"3q2+7w==\",\"b\":2.5,\"c\":null},{\"a\":null,\"b\":null,\"c\":\"te\\\"xt\\n\"}]"
        );

        // A column named twice keeps its last value; no rows give `[]`.
        assert_eq!(
            select(&db, r#"select 1 as "x", 2 as "x", 'k' as "a""#),
            r#"[{"a":"k","x":2}]"#
        );
        assert_eq!(select(&db, "select * from t where 0"), "[]");
    }

    #[test]
    fn a_single_connection_is_handed_to_one_caller_at_a_time() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        assert_eq!(db.pool_size(), 1);

        // A pool of one is forced for in-memory databases however many were
        // asked for: other connections could not see its tables.
        assert_eq!(Db::open_pool(":memory:", 8, false).unwrap().pool_size(), 1);

        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let db = Arc::clone(&db);
                let active = Arc::clone(&active);
                let peak = Arc::clone(&peak);
                std::thread::spawn(move || {
                    let conn = db.pool.acquire();
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    active.fetch_sub(1, Ordering::SeqCst);
                    drop(conn);
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(peak.load(Ordering::SeqCst), 1);

        // Every checkout above gave the connection back.
        assert_eq!(select(&db, "select 1 as \"n\""), r#"[{"n":1}]"#);
    }

    #[test]
    fn a_pool_hands_out_as_many_connections_as_it_has() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(dir.path().join("books.db").to_str().unwrap(), 3, false).unwrap());
        assert_eq!(db.pool_size(), 3);

        // Three callers hold a connection at the same time; a fourth would
        // have to wait for one of them, so none is started.
        let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
        let mut release_senders = Vec::new();
        let threads: Vec<_> = (0..3)
            .map(|_| {
                let db = Arc::clone(&db);
                let acquired_tx = acquired_tx.clone();
                // Blocks the thread until its sender is dropped.
                let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
                release_senders.push(release_tx);
                std::thread::spawn(move || {
                    let conn = db.pool.acquire();
                    acquired_tx.send(()).unwrap();
                    let _ = release_rx.recv();
                    drop(conn);
                })
            })
            .collect();
        drop(acquired_tx);
        for _ in 0..3 {
            acquired_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("three connections must be checked out at once");
        }
        drop(release_senders);
        for thread in threads {
            thread.join().unwrap();
        }

        // All three are back.
        assert_eq!(
            select(&db, "select 1 as \"n\""),
            r#"[{"n":1}]"#,
            "the pool serves again after every guard was dropped"
        );
    }
}
