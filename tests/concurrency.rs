//! Concurrent-load sanity for the `Mutex<Connection>` + `spawn_blocking`
//! model: many parallel readers and writers must all succeed without
//! deadlock or lost rows (PLAN §6 pool evaluation).
mod common;

use axum::http::StatusCode;
use common::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_reads_and_writes_all_succeed() {
    let env = make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER PRIMARY KEY, s TEXT);",
    );
    let auth = env.bearer();

    const READERS: usize = 64;
    const WRITERS: usize = 16;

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
