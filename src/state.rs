use crate::db::Db;
use crate::error::{AppResult, ServerError};
use crate::query::CompiledQuery;
use crate::token_cache::TokenFileCache;
use std::collections::HashSet;
use std::sync::Arc;

pub struct AppState {
    pub db: Db,
    pub allowlist: HashSet<String>,
    pub token_cache: TokenFileCache,
    /// Local-testing opt-in: skips JWT verification entirely.
    pub auth_disabled: bool,
    /// `--require-exp`: reject tokens that carry no `exp` claim.
    pub require_exp: bool,
}

/// Run a blocking database call on tokio's blocking pool, so that waiting for
/// a connection or a database lock never stalls an async worker thread.
async fn on_blocking_pool<T, F>(task: F) -> AppResult<T>
where
    F: FnOnce() -> AppResult<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|err| ServerError::internal(format!("db task join: {err}")))?
}

impl AppState {
    pub async fn db_execute(self: &Arc<Self>, compiled: CompiledQuery) -> AppResult<usize> {
        let this = Arc::clone(self);
        on_blocking_pool(move || this.db.execute(&compiled)).await
    }

    pub async fn db_query_json(self: &Arc<Self>, compiled: CompiledQuery) -> AppResult<Vec<u8>> {
        let this = Arc::clone(self);
        on_blocking_pool(move || this.db.query_json(&compiled)).await
    }

    pub async fn db_query_count(self: &Arc<Self>, compiled: CompiledQuery) -> AppResult<i64> {
        let this = Arc::clone(self);
        on_blocking_pool(move || this.db.query_count(&compiled)).await
    }
}
