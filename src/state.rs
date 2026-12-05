use crate::db::Db;
use crate::error::{AppResult, ServerError};
use crate::query::CompiledQuery;
use crate::token_cache::TokenFileCache;
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub struct AppState {
    pub db: Db,
    pub allowlist: HashSet<String>,
    pub token_cache: TokenFileCache,
    /// Local-testing opt-in: skips JWT verification entirely.
    pub auth_disabled: bool,
    /// `--require-exp`: reject tokens that carry no `exp` claim.
    pub require_exp: bool,
    /// One permit per pooled connection, taken before any database work is
    /// handed to a blocking thread. Waiting for a permit is an async wait, so
    /// a request abandoned while it waits — timed out, or a client that went
    /// away — leaves the queue with it. Without this the abandoned work would
    /// block a thread on the pool, then run its query for nobody.
    db_slots: Arc<Semaphore>,
}

impl AppState {
    pub fn new(
        db: Db,
        allowlist: HashSet<String>,
        token_cache: TokenFileCache,
        auth_disabled: bool,
        require_exp: bool,
    ) -> Self {
        Self {
            db_slots: Arc::new(Semaphore::new(db.pool_size())),
            db,
            allowlist,
            token_cache,
            auth_disabled,
            require_exp,
        }
    }

    pub async fn db_execute(self: &Arc<Self>, compiled: CompiledQuery) -> AppResult<usize> {
        let this = Arc::clone(self);
        self.on_blocking_pool(move || this.db.execute(&compiled))
            .await
    }

    pub async fn db_query_json(
        self: &Arc<Self>,
        compiled: CompiledQuery,
    ) -> AppResult<(Vec<u8>, usize)> {
        let this = Arc::clone(self);
        self.on_blocking_pool(move || this.db.query_json(&compiled))
            .await
    }

    pub async fn db_query_count(self: &Arc<Self>, compiled: CompiledQuery) -> AppResult<i64> {
        let this = Arc::clone(self);
        self.on_blocking_pool(move || this.db.query_count(&compiled))
            .await
    }

    /// Run a database call on tokio's blocking pool, so that SQLite never
    /// stalls an async worker thread. The permit travels with the task and
    /// is released when the call returns, so a connection is always free by
    /// the time the task asks the pool for one.
    async fn on_blocking_pool<T, F>(&self, task: F) -> AppResult<T>
    where
        F: FnOnce() -> AppResult<T> + Send + 'static,
        T: Send + 'static,
    {
        let permit = self
            .db_slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|err| ServerError::internal(format!("database pool closed: {err}")))?;
        tokio::task::spawn_blocking(move || {
            let _permit: OwnedSemaphorePermit = permit;
            task()
        })
        .await
        .map_err(|err| ServerError::internal(format!("db task join: {err}")))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::time::Duration;

    fn state(dir: &std::path::Path) -> Arc<AppState> {
        let target = dir.join("test.db");
        let target = target.to_str().unwrap();
        let state = Arc::new(AppState::new(
            Db::open(target, 1, false).unwrap(),
            HashSet::new(),
            TokenFileCache::new(""),
            true,
            false,
        ));
        state
            .db
            .execute_sql("CREATE TABLE test (id INTEGER PRIMARY KEY)")
            .unwrap();
        state
    }

    /// A request that gives up while waiting for the one connection takes its
    /// place in the queue with it: no slot stays taken, nothing runs later
    /// for a client that is no longer listening.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_abandoned_while_waiting_keeps_no_slot() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        assert_eq!(state.db_slots.available_permits(), 1);

        // Someone else holds the database's write lock, so the insert below
        // sits in SQLite's busy handler holding the only slot.
        let blocker = Connection::open(dir.path().join("test.db")).unwrap();
        blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let holder = {
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                state
                    .db_execute(CompiledQuery::new(
                        r#"insert into "test" ("id") values (1)"#,
                        vec![],
                    ))
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            state.db_slots.available_permits(),
            0,
            "the insert holds the slot"
        );

        // Readers queue up behind it and each gives up.
        for _ in 0..5 {
            let read = state.db_query_json(CompiledQuery::new(r#"select * from "test""#, vec![]));
            assert!(
                tokio::time::timeout(Duration::from_millis(20), read)
                    .await
                    .is_err()
            );
        }
        assert_eq!(
            state.db_slots.available_permits(),
            0,
            "an abandoned wait holds no slot"
        );

        // The lock is released: the insert goes through, and every slot is
        // back. Nothing is left over from the abandoned reads.
        blocker.execute_batch("COMMIT").unwrap();
        holder.await.unwrap().unwrap();
        assert_eq!(state.db_slots.available_permits(), 1);
        let (rows, count) = state
            .db_query_json(CompiledQuery::new(r#"select * from "test""#, vec![]))
            .await
            .unwrap();
        assert_eq!(rows, br#"[{"id":1}]"#);
        assert_eq!(count, 1);
    }
}
