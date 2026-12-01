use crate::error::{AppResult, ServerError};
use crate::query::CompiledQuery;
use rusqlite::{params_from_iter, types::Value as SqlValue, Connection, OptionalExtension};
use serde_json::{Map, Number, Value as JsonValue};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

pub struct Db {
    conn: Mutex<Connection>,
}

impl Db {
    pub fn open(path: &Path) -> AppResult<Self> {
        let conn = Connection::open(path).map_err(ServerError::internal)?;
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )
        .map_err(ServerError::internal)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn open_in_memory() -> AppResult<Self> {
        let conn = Connection::open_in_memory().map_err(ServerError::internal)?;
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
        conn.execute(&compiled.sql, params_from_iter(compiled.params.iter().cloned()))
            .map_err(ServerError::internal)
    }

    pub fn query_maps(&self, compiled: &CompiledQuery) -> AppResult<Vec<Map<String, JsonValue>>> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(&compiled.sql)
            .map_err(ServerError::internal)?;
        let column_names: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();

        let mut rows = stmt
            .query(params_from_iter(compiled.params.iter().cloned()))
            .map_err(ServerError::internal)?;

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
            .map_err(ServerError::internal)?;
        stmt.query_row(params_from_iter(compiled.params.iter().cloned()), |row| {
            row.get(0)
        })
        .optional()
        .map_err(ServerError::internal)?
        .ok_or_else(|| ServerError::internal("count query returned no rows"))
    }

    pub fn execute_sql(&self, sql: &str) -> AppResult<()> {
        let conn = self.lock()?;
        conn.execute_batch(sql).map_err(ServerError::internal)?;
        Ok(())
    }
}

fn sql_to_json(value: SqlValue) -> JsonValue {
    match value {
        SqlValue::Null => JsonValue::Null,
        SqlValue::Integer(v) => JsonValue::Number(Number::from(v)),
        SqlValue::Real(v) => Number::from_f64(v)
            .map(JsonValue::Number)
            .unwrap_or(JsonValue::Null),
        SqlValue::Text(v) => JsonValue::String(v),
        SqlValue::Blob(v) => JsonValue::String(format!("\\x{}", hex::encode_bytes(&v))),
    }
}

/// Tiny local hex helper so we avoid an extra dependency for blob encoding.
mod hex {
    pub fn encode_bytes(bytes: &[u8]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0xf) as usize] as char);
        }
        out
    }
}
