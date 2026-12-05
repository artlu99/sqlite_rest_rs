mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::*;

fn test_table_env() -> TestEnv {
    make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER, s TEXT);
         INSERT INTO test (id, s) VALUES (1, 'a'), (1, 'a'), (1, 'a');",
    )
}

/// Update against a missing table surfaces SQLite's message as a 400.
#[tokio::test]
async fn update_no_table_surfaces_sqlite_error() {
    let env = make_env(&["test"], "");
    let resp = send(
        env.app(),
        json_req("PATCH", "/test", &env.bearer(), r#"{"id":1}"#),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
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

/// PostgREST: PATCH without filters updates every row, 204 empty body.
#[tokio::test]
async fn update_records_without_filters() {
    let env = test_table_env();
    let auth = env.bearer();

    let resp = send(env.app(), json_req("PATCH", "/test", &auth, r#"{"id":2}"#)).await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert!(resp.headers().get("content-type").is_none());
    assert_eq!(resp.headers().get("Content-Range").unwrap(), "0-2/*");
    assert!(body_bytes(resp.into_body()).await.is_empty());

    let rows = body_json(
        send(env.app(), get("/test?select=id", &auth))
            .await
            .into_body(),
    )
    .await;
    assert_eq!(rows, serde_json::json!([{"id": 2}, {"id": 2}, {"id": 2}]));
}

/// Go UpdateWithFilter: filters that match nothing leave rows untouched.
#[tokio::test]
async fn update_with_filter() {
    let env = test_table_env();
    let auth = env.bearer();

    let resp = send(
        env.app(),
        json_req("PATCH", "/test?id=eq.100", &auth, r#"{"id":2}"#),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    // No rows matched: PostgREST still answers 204 with Content-Range */*.
    assert_eq!(resp.headers().get("Content-Range").unwrap(), "*/*");

    let rows = body_json(
        send(env.app(), get("/test?select=id", &auth))
            .await
            .into_body(),
    )
    .await;
    assert_eq!(rows, serde_json::json!([{"id": 1}, {"id": 1}, {"id": 1}]));
}

/// Go UpdateSingleEntry: PUT requires a filter and updates the single row.
#[tokio::test]
async fn update_single_entry_with_put() {
    let env = make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER, s TEXT);
         INSERT INTO test (id, s) VALUES (1, 'a'), (2, 'c');",
    );
    let auth = env.bearer();

    let resp = send(
        env.app(),
        json_req("PUT", "/test?id=eq.1", &auth, r#"{"id":1,"s":"b"}"#),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(resp.headers().get("Content-Range").unwrap(), "0-0/*");

    let rows = body_json(
        send(env.app(), get("/test?select=*&order=id.asc", &auth))
            .await
            .into_body(),
    )
    .await;
    assert_eq!(
        rows,
        serde_json::json!([{"id": 1, "s": "b"}, {"id": 2, "s": "c"}])
    );
}

/// Go CompileAsUpdateSingleEntry: PUT without filters -> 400 with the Go
/// hint text (typo kept for drop-in parity).
#[tokio::test]
async fn put_without_filter_is_rejected() {
    let env = test_table_env();
    let resp = send(
        env.app(),
        json_req("PUT", "/test", &env.bearer(), r#"{"id":2}"#),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp.into_body()).await;
    assert_eq!(body["hint"], "expect to specify primary key query");
}

/// Rust honors `Prefer: return=representation` on PATCH (Go ignores it).
#[tokio::test]
async fn patch_return_representation() {
    let env = make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER PRIMARY KEY, s TEXT);
         INSERT INTO test (id, s) VALUES (1, 'a'), (2, 'b');",
    );
    let auth = env.bearer();

    let resp = send(
        env.app(),
        json_req_prefer(
            "PATCH",
            "/test?id=eq.1",
            &auth,
            "return=representation",
            r#"{"s":"z"}"#,
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get("Preference-Applied").unwrap(),
        "return=representation"
    );
    assert_eq!(resp.headers().get("Content-Range").unwrap(), "0-0/*");
    let body = body_json(resp.into_body()).await;
    assert_eq!(body, serde_json::json!([{"id": 1, "s": "z"}]));
}

#[tokio::test]
async fn put_return_representation() {
    let env = make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER PRIMARY KEY, s TEXT);
         INSERT INTO test (id, s) VALUES (1, 'a');",
    );
    let resp = send(
        env.app(),
        json_req_prefer(
            "PUT",
            "/test?id=eq.1",
            &env.bearer(),
            "return=representation",
            r#"{"s":"z"}"#,
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get("Preference-Applied").unwrap(),
        "return=representation"
    );
    assert_eq!(resp.headers().get("Content-Range").unwrap(), "0-0/*");
    let body = body_json(resp.into_body()).await;
    assert_eq!(body, serde_json::json!([{"id": 1, "s": "z"}]));
}

#[tokio::test]
async fn patch_filters_are_optional_but_only_update_matching_rows() {
    let env = make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER, s TEXT);
         INSERT INTO test (id, s) VALUES (1, 'a'), (2, 'b'), (3, 'a');",
    );
    let auth = env.bearer();

    let resp = send(
        env.app(),
        json_req("PATCH", "/test?s=eq.a", &auth, r#"{"id":9}"#),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(resp.headers().get("Content-Range").unwrap(), "0-1/*");

    let rows = body_json(
        send(env.app(), get("/test?select=id&order=id.asc", &auth))
            .await
            .into_body(),
    )
    .await;
    assert_eq!(rows, serde_json::json!([{"id": 2}, {"id": 9}, {"id": 9}]));
}

/// Explicit return=minimal is a no-op on the body, and is echoed as applied.
#[tokio::test]
async fn patch_junk_prefer_is_ignored() {
    let env = make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER, s TEXT);
         INSERT INTO test (id, s) VALUES (1, 'a'), (2, 'b');",
    );
    let resp = send(
        env.app(),
        json_req_prefer(
            "PATCH",
            "/test?id=eq.1",
            &env.bearer(),
            "count=exact, return=minimal",
            r#"{"s":"z"}"#,
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        resp.headers().get("Preference-Applied").unwrap(),
        "return=minimal, count=exact"
    );
    assert_eq!(resp.headers().get("Content-Range").unwrap(), "0-0/1");

    let updated = body_json(
        send(env.app(), get("/test?select=*&id=eq.1", &env.bearer()))
            .await
            .into_body(),
    )
    .await;
    assert_eq!(updated, serde_json::json!([{"id": 1, "s": "z"}]));

    let untouched = body_json(
        send(env.app(), get("/test?select=*&id=eq.2", &env.bearer()))
            .await
            .into_body(),
    )
    .await;
    assert_eq!(untouched, serde_json::json!([{"id": 2, "s": "b"}]));
}

#[tokio::test]
async fn put_empty_body_content_type_json_is_415() {
    let env = test_table_env();
    let resp = send(
        env.app(),
        Request::builder()
            .method("PUT")
            .uri("/test?id=eq.1")
            .header("Authorization", env.bearer())
            .header("Content-Type", "application/json")
            .body(Body::from(""))
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
}
