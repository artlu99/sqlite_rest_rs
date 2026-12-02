mod common;

use axum::http::StatusCode;
use common::*;

/// Go integration_delete_test.go NoTable: delete against a missing table
/// surfaces SQLite's message as a plain 500.
#[tokio::test]
async fn delete_no_table_surfaces_sqlite_error() {
    let env = make_env(&["test"], "");
    let resp = send(env.app(), json_req("DELETE", "/test", &env.bearer(), "")).await;
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_json(resp.into_body()).await;
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("no such table: test"),
        "{}",
        body["message"]
    );
}

/// Go DeleteFromEmptyTable: deleting from an empty table is a 202 no-op.
#[tokio::test]
async fn delete_from_empty_table() {
    let env = make_env(&["test"], "CREATE TABLE test (id INTEGER, s TEXT);");
    let resp = send(env.app(), json_req("DELETE", "/test", &env.bearer(), "")).await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    assert!(body_bytes(resp.into_body()).await.is_empty());
}

/// Go DeleteFromNonEmptyTable: DELETE without filters removes every row.
#[tokio::test]
async fn delete_from_non_empty_table() {
    let env = make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER, s TEXT);
         INSERT INTO test (id, s) VALUES (1, 'a'), (1, 'a'), (1, 'a');",
    );
    let auth = env.bearer();

    let resp = send(env.app(), json_req("DELETE", "/test", &auth, "")).await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);

    let rows = body_json(
        send(env.app(), get("/test?select=id", &auth))
            .await
            .into_body(),
    )
    .await;
    assert_eq!(rows, serde_json::json!([]));
}

/// Go DeleteWithFilter: only matching rows are removed.
#[tokio::test]
async fn delete_with_filter() {
    let env = make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER, s TEXT);
         INSERT INTO test (id, s) VALUES (1, 'a'), (2, 'a'), (3, 'a');",
    );
    let auth = env.bearer();

    let resp = send(env.app(), json_req("DELETE", "/test?id=gt.1", &auth, "")).await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);

    let rows = body_json(
        send(env.app(), get("/test?select=id", &auth))
            .await
            .into_body(),
    )
    .await;
    assert_eq!(rows, serde_json::json!([{"id": 1}]));
}

/// Rust honors `Prefer: return=representation` on DELETE (Go ignores it).
#[tokio::test]
async fn delete_return_representation() {
    let env = make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER PRIMARY KEY, s TEXT);
         INSERT INTO test (id, s) VALUES (1, 'a'), (2, 'b');",
    );
    let auth = env.bearer();

    let resp = send(
        env.app(),
        json_req_prefer(
            "DELETE",
            "/test?id=gt.1",
            &auth,
            "return=representation",
            "",
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let body = body_json(resp.into_body()).await;
    assert_eq!(body, serde_json::json!([{"id": 2, "s": "b"}]));

    let rows = body_json(
        send(env.app(), get("/test?select=id", &auth))
            .await
            .into_body(),
    )
    .await;
    assert_eq!(rows, serde_json::json!([{"id": 1}]));
}
