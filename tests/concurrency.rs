//! Concurrent-load behaviour of the connection pool: many parallel readers
//! and writers must all succeed without deadlock or lost rows, and a read
//! must not queue behind a write that is itself waiting for the database lock
//! (HARDENING_PLAN P1).
//!
//! Parallelism is measured rather than timed: an outside connection holds the
//! database's write lock, so a read that completes *before* that lock is
//! released cannot have waited for the blocked write.
mod common;

use axum::http::StatusCode;
use common::*;
use rusqlite::Connection;
use std::time::Duration;
use tokio::sync::oneshot;

const READERS: usize = 64;
const WRITERS: usize = 16;

/// Far shorter than the connections' 5 s `busy_timeout`, so a request that
/// has to wait for a blocked writer fails the assertion instead of passing it.
const MUST_NOT_BLOCK_FOR: Duration = Duration::from_secs(2);
const SCHEMA: &str = "CREATE TABLE test (id INTEGER PRIMARY KEY, s TEXT);";

async fn concurrent_reads_and_writes_all_succeed(env: TestEnv) {
    let auth = env.bearer();

    let mut tasks = Vec::new();
    for i in 0..READERS + WRITERS {
        let router = env.app();
        let auth = auth.clone();
        tasks.push(tokio::spawn(async move {
            if i < READERS {
                let resp = send(router, get("/test?select=id", &auth)).await;
                assert_eq!(resp.status(), StatusCode::OK);
            } else {
                let body = format!(r#"{{"id":{}}}"#, i - READERS + 1);
                let resp = send(router, json_req("POST", "/test", &auth, &body)).await;
                assert_eq!(resp.status(), StatusCode::CREATED);
            }
        }));
    }
    for task in tasks {
        // A panic inside a request propagates as a JoinError here.
        task.await.unwrap();
    }

    let rows = body_json(
        send(env.app(), get("/test?select=id", &auth))
            .await
            .into_body(),
    )
    .await;
    assert_eq!(rows.as_array().unwrap().len(), WRITERS);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_memory_database_serializes_everything_and_loses_nothing() {
    // A private in-memory database gets a pool of one: every request above
    // still succeeds through that single connection.
    concurrent_reads_and_writes_all_succeed(make_env(&["test"], SCHEMA)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pooled_file_database_loses_nothing_under_load() {
    let dir = tempfile::tempdir().unwrap();
    let env = make_env_on_disk(dir.path(), 8, &["test"], SCHEMA);
    assert_eq!(env.state.db.pool_size(), 8);
    concurrent_reads_and_writes_all_succeed(env).await;
}

/// Hold the database's write lock from outside the server, as another
/// process would while it works.
fn hold_write_lock(dir: &std::path::Path) -> Connection {
    let blocker = Connection::open(dir.join("test.db")).unwrap();
    blocker
        .execute_batch("BEGIN EXCLUSIVE; INSERT INTO test (id) VALUES (2);")
        .unwrap();
    blocker
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reads_do_not_queue_behind_a_writer_waiting_for_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let env = make_env_on_disk(
        dir.path(),
        8,
        &["test"],
        "CREATE TABLE test (id INTEGER PRIMARY KEY);
         INSERT INTO test (id) VALUES (1);",
    );
    let blocker = hold_write_lock(dir.path());

    // The server's insert needs the write lock the blocker holds, so it waits
    // inside SQLite — on one pooled connection, holding no other.
    let (insert_done, mut insert_status) = oneshot::channel();
    let inserter = tokio::spawn({
        let app = env.app();
        let auth = env.bearer();
        async move {
            let resp = send(app, json_req("POST", "/test", &auth, r#"{"id":3}"#)).await;
            let _ = insert_done.send(());
            resp.status()
        }
    });

    fn not_yet(insert: &mut oneshot::Receiver<()>) -> bool {
        matches!(insert.try_recv(), Err(oneshot::error::TryRecvError::Empty))
    }

    // Let the insert reach SQLite and block there.
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        not_yet(&mut insert_status),
        "the insert must still be waiting for the lock"
    );

    // A read is served while the lock is held: it neither waits for the
    // blocked write nor sees its uncommitted row.
    let read = send(env.app(), get("/test?select=id&order=id", &env.bearer()));
    let resp = tokio::time::timeout(MUST_NOT_BLOCK_FOR, read)
        .await
        .expect("a read must not queue behind a writer waiting for the lock");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        body_json(resp.into_body()).await,
        serde_json::json!([{"id": 1}])
    );
    assert!(not_yet(&mut insert_status), "still waiting after the read");

    // Released: the waiting write goes through, and nothing was lost.
    blocker.execute_batch("COMMIT").unwrap();
    let status = tokio::time::timeout(MUST_NOT_BLOCK_FOR, inserter)
        .await
        .expect("the insert completes once the lock is released")
        .unwrap();
    assert_eq!(status, StatusCode::CREATED);

    let rows = body_json(
        send(env.app(), get("/test?select=id&order=id", &env.bearer()))
            .await
            .into_body(),
    )
    .await;
    assert_eq!(rows, serde_json::json!([{"id": 1}, {"id": 2}, {"id": 3}]));
}

/// The measurement above is not vacuous: with a single connection, the same
/// read has to wait for the blocked write. This is what the pool buys.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_single_connection_still_queues_reads_behind_the_blocked_write() {
    let dir = tempfile::tempdir().unwrap();
    let env = make_env_on_disk(
        dir.path(),
        1,
        &["test"],
        "CREATE TABLE test (id INTEGER PRIMARY KEY);
         INSERT INTO test (id) VALUES (1);",
    );
    let blocker = hold_write_lock(dir.path());

    let inserter = tokio::spawn({
        let app = env.app();
        let auth = env.bearer();
        async move { send(app, json_req("POST", "/test", &auth, r#"{"id":3}"#)).await }
    });
    tokio::time::sleep(Duration::from_millis(250)).await;

    // The only connection is the one the insert is waiting on.
    let read = send(env.app(), get("/test?select=id&order=id", &env.bearer()));
    assert!(
        tokio::time::timeout(Duration::from_millis(300), read)
            .await
            .is_err(),
        "with one connection the read has to wait"
    );

    blocker.execute_batch("COMMIT").unwrap();
    let resp = tokio::time::timeout(MUST_NOT_BLOCK_FOR, inserter)
        .await
        .expect("the insert completes once the lock is released")
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
}

/// `PRAGMA foreign_keys` is a per-connection setting. More concurrent
/// violating writes than connections, so that every one of them is used.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_connection_in_the_pool_enforces_foreign_keys() {
    let dir = tempfile::tempdir().unwrap();
    let env = make_env_on_disk(
        dir.path(),
        4,
        &["child"],
        "CREATE TABLE parent (id INTEGER PRIMARY KEY);
         CREATE TABLE child (id INTEGER PRIMARY KEY, parent INTEGER REFERENCES parent(id));
         INSERT INTO parent (id) VALUES (1);",
    );

    for round in 0..3 {
        let mut tasks = Vec::new();
        for i in 0..8 {
            let app = env.app();
            let auth = env.bearer();
            tasks.push(tokio::spawn(async move {
                let id = round * 8 + i;
                let resp = send(
                    app,
                    json_req(
                        "POST",
                        "/child",
                        &auth,
                        &format!(r#"{{"id":{id},"parent":999}}"#),
                    ),
                )
                .await;
                let status = resp.status();
                let body = body_json(resp.into_body()).await;
                (
                    status,
                    body["message"].as_str().unwrap_or_default().to_string(),
                )
            }));
        }
        for task in tasks {
            let (status, message) = task.await.unwrap();
            assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
            assert_eq!(message, "FOREIGN KEY constraint failed");
        }
    }

    // The refused writes left nothing behind; one that satisfies the
    // constraint goes through any connection.
    let resp = send(
        env.app(),
        json_req("POST", "/child", &env.bearer(), r#"{"id":1,"parent":1}"#),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let rows = body_json(
        send(env.app(), get("/child?select=id", &env.bearer()))
            .await
            .into_body(),
    )
    .await;
    assert_eq!(rows, serde_json::json!([{"id": 1}]));
}
