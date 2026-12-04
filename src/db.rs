use crate::error::{AppResult, ServerError};
use crate::query::CompiledQuery;
use axum::http::StatusCode;
use rusqlite::{
    Connection, Error as SqliteError, OptionalExtension, params_from_iter,
    types::ValueRef as SqlValueRef,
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
    /// An in-memory database is private to the connection that opened it, so
    /// it always gets a pool of one. All connections are opened here, before
    /// any request is served, so an unusable target fails at startup.
    pub fn open(target: &str, pool_max: usize) -> AppResult<Self> {
        validate_db_target(target)?;
        Self::open_pool(target, pool_max)
    }

    /// A private in-memory database backed by a single connection.
    pub fn open_in_memory() -> AppResult<Self> {
        Self::open_pool(":memory:", 1)
    }

    /// Number of connections in the pool.
    pub fn pool_size(&self) -> usize {
        self.pool.size
    }

    fn open_pool(target: &str, pool_max: usize) -> AppResult<Self> {
        let storage = StorageKind::of(target);
        let size = match storage {
            StorageKind::Memory => {
                if pool_max > 1 {
                    tracing::warn!(
                        "--db-pool-max {pool_max} ignored: an in-memory database cannot be shared between connections"
                    );
                }
                1
            }
            _ => pool_max.max(1),
        };

        let mut connections = Vec::with_capacity(size);
        for _ in 0..size {
            let conn = Connection::open(target).map_err(ServerError::internal)?;
            conn.execute_batch(
                "PRAGMA foreign_keys = ON;
                 PRAGMA busy_timeout = 5000;",
            )
            .map_err(ServerError::internal)?;
            require_strict_identifiers(&conn)?;
            connections.push(conn);
        }

        // WAL is recorded in the database file, but a connection only adopts
        // it once it reads a non-empty file, so each one is switched
        // explicitly. Read-only opens cannot switch and must not need to.
        // Failing is not fatal: the server then runs on the database's
        // rollback journal, where readers and the writer block each other.
        let wal = match storage {
            StorageKind::File => match connections.iter().try_for_each(enable_wal) {
                Ok(()) => true,
                Err(err) => {
                    tracing::warn!(
                        "could not enable WAL journaling ({err}); readers and the writer will block each other"
                    );
                    false
                }
            },
            _ => false,
        };
        tracing::info!(pool = size, wal, "database opened");

        Ok(Self {
            pool: Pool {
                size,
                state: Mutex::new(PoolState { idle: connections }),
                released: Condvar::new(),
            },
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
    pub fn query_json(&self, compiled: &CompiledQuery) -> AppResult<Vec<u8>> {
        let conn = self.pool.acquire();
        // Repeated SQL shapes skip SQLite's parse and plan steps.
        let mut stmt = conn.prepare_cached(&compiled.sql).map_err(db_error)?;
        let keys = column_keys(stmt.column_names());
        let mut rows = stmt
            .query(params_from_iter(compiled.params.iter().cloned()))
            .map_err(db_error)?;

        let mut out = Vec::new();
        let mut serializer = serde_json::Serializer::new(&mut out);
        let mut array = serializer
            .serialize_seq(None)
            .map_err(ServerError::internal)?;
        while let Some(row) = rows.next().map_err(ServerError::internal)? {
            array
                .serialize_element(&JsonRow { keys: &keys, row })
                .map_err(ServerError::internal)?;
        }
        SerializeSeq::end(array).map_err(ServerError::internal)?;
        Ok(out)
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
    /// Take a connection, waiting for one to be released if all are in use.
    fn acquire(&self) -> PooledConnection<'_> {
        let mut state = self.lock();
        while state.idle.is_empty() {
            state = self
                .released
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        PooledConnection {
            pool: self,
            conn: Some(state.idle.pop().expect("checked above")),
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

/// Where a database lives, read off its target. This decides whether
/// connections can share it and whether WAL journalling applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StorageKind {
    /// A private in-memory database: no other connection can see its data.
    Memory,
    /// Opened with `mode=ro`: its journal mode must be left alone.
    ReadOnly,
    /// A database file this process may write.
    File,
}

impl StorageKind {
    fn of(target: &str) -> Self {
        if target.eq_ignore_ascii_case(":memory:") {
            return Self::Memory;
        }
        if target
            .get(..5)
            .is_none_or(|prefix| !prefix.eq_ignore_ascii_case("file:"))
        {
            return Self::File;
        }
        let (path, query) = target[5..].split_once('?').unwrap_or((&target[5..], ""));
        if path.eq_ignore_ascii_case(":memory:") {
            return Self::Memory;
        }
        // SQLite decodes `%XX` escapes and compares names and values without
        // regard to case; the last `mode=` wins.
        let mut mode = None;
        for (key, value) in form_urlencoded::parse(query.as_bytes()) {
            if key.eq_ignore_ascii_case("mode") {
                mode = Some(value.to_ascii_lowercase());
            }
        }
        match mode.as_deref() {
            Some("memory") => Self::Memory,
            Some("ro") => Self::ReadOnly,
            _ => Self::File,
        }
    }
}

/// Put `conn` into WAL mode, if it can be. Reports the journal mode SQLite
/// kept when it could not switch.
fn enable_wal(conn: &Connection) -> Result<(), String> {
    let mode: String = conn
        .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
        .map_err(|err| sqlite_message(&err))?;
    if mode.eq_ignore_ascii_case("wal") {
        Ok(())
    } else {
        Err(format!("journal mode is {mode}"))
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
    row: &'a rusqlite::Row<'b>,
}

impl Serialize for JsonRow<'_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.keys.len()))?;
        for key in self.keys {
            let value = self
                .row
                .get_ref(key.index)
                .map_err(serde::ser::Error::custom)?;
            map.serialize_entry(&key.name, &JsonCell(value))?;
        }
        map.end()
    }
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
    fn storage_kind_is_read_off_the_target() {
        for (target, kind) in [
            ("books.db", StorageKind::File),
            ("./books.db", StorageKind::File),
            ("file:books.db", StorageKind::File),
            ("file:books.db?cache=shared", StorageKind::File),
            ("file:books.db?mode=rwc", StorageKind::File),
            ("file:books.db?mode=ro", StorageKind::ReadOnly),
            ("file:books.db?immutable=1&mode=R%4F", StorageKind::ReadOnly),
            ("file:books.db?mode=rw&mode=ro", StorageKind::ReadOnly),
            (":memory:", StorageKind::Memory),
            (
                "file:books.db?mode=memory&cache=shared",
                StorageKind::Memory,
            ),
            ("file::memory:?cache=shared", StorageKind::Memory),
        ] {
            assert_eq!(StorageKind::of(target), kind, "{target}");
        }
    }

    #[test]
    fn column_keys_are_sorted_and_last_duplicate_wins() {
        let keys = column_keys(["id", "title", "id"].into_iter());
        let shape: Vec<(&str, usize)> = keys.iter().map(|k| (k.name.as_str(), k.index)).collect();
        assert_eq!(shape, [("id", 2), ("title", 1)]);

        assert!(column_keys([].into_iter()).is_empty());
    }

    fn select(db: &Db, sql: &str) -> String {
        String::from_utf8(db.query_json(&CompiledQuery::new(sql, vec![])).unwrap()).unwrap()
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
        assert_eq!(Db::open_pool(":memory:", 8).unwrap().pool_size(), 1);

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
        let db = Arc::new(Db::open(dir.path().join("books.db").to_str().unwrap(), 3).unwrap());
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
