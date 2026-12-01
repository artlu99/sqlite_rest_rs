mod common;

use axum::http::StatusCode;
use common::*;

#[tokio::test]
async fn insert_single_and_multi_row() {
    let env = make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER);",
    );
    let auth = env.bearer();

    let one = send(
        env.app(),
        json_req("POST", "/test", &auth, r#"{"id":1}"#),
    )
    .await;
    assert_eq!(one.status(), StatusCode::CREATED);
    assert!(body_bytes(one.into_body()).await.is_empty());

    let many = send(
        env.app(),
        json_req("POST", "/test", &auth, r#"[{"id":2},{"id":3}]"#),
    )
    .await;
    assert_eq!(many.status(), StatusCode::CREATED);

    let rows = body_json(send(env.app(), get("/test?select=id&order=id.asc", &auth)).await.into_body()).await;
    assert_eq!(
        rows,
        serde_json::json!([{"id": 1}, {"id": 2}, {"id": 3}])
    );
}

#[tokio::test]
async fn insert_return_representation() {
    let env = make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER PRIMARY KEY, s TEXT);",
    );
    let resp = send(
        env.app(),
        json_req_prefer(
            "POST",
            "/test",
            &env.bearer(),
            "return=representation",
            r#"{"id":1,"s":"a"}"#,
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp.into_body()).await;
    assert_eq!(body, serde_json::json!([{"id": 1, "s": "a"}]));
}

#[tokio::test]
async fn upsert_merge_duplicates() {
    let env = make_env(
        &["test"],
        r#"
        CREATE TABLE test (id INTEGER PRIMARY KEY, s TEXT);
        INSERT INTO test (id, s) VALUES (1, 'a'), (2, 'b');
        "#,
    );
    let auth = env.bearer();

    let upsert = send(
        env.app(),
        json_req_prefer(
            "POST",
            "/test",
            &auth,
            "resolution=merge-duplicates",
            r#"[{"id":1,"s":"b"},{"id":2,"s":"c"}]"#,
        ),
    )
    .await;
    assert_eq!(upsert.status(), StatusCode::CREATED);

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

#[tokio::test]
async fn upsert_ignore_duplicates() {
    let env = make_env(
        &["test"],
        r#"
        CREATE TABLE test (id INTEGER PRIMARY KEY, s TEXT);
        INSERT INTO test (id, s) VALUES (1, 'a'), (2, 'b');
        "#,
    );
    let auth = env.bearer();

    let upsert = send(
        env.app(),
        json_req_prefer(
            "POST",
            "/test",
            &auth,
            "resolution=ignore-duplicates",
            r#"[{"id":1,"s":"b"},{"id":2,"s":"c"}]"#,
        ),
    )
    .await;
    assert_eq!(upsert.status(), StatusCode::CREATED);

    let rows = body_json(
        send(env.app(), get("/test?select=*&order=id.asc", &auth))
            .await
            .into_body(),
    )
    .await;
    assert_eq!(
        rows,
        serde_json::json!([{"id": 1, "s": "a"}, {"id": 2, "s": "b"}])
    );
}

#[tokio::test]
async fn upsert_merge_with_on_conflict() {
    let env = make_env(
        &["test"],
        r#"
        CREATE TABLE test (id INTEGER, s TEXT);
        CREATE UNIQUE INDEX test_id ON test (id);
        INSERT INTO test (id, s) VALUES (1, 'a'), (2, 'b');
        "#,
    );
    let auth = env.bearer();

    let upsert = send(
        env.app(),
        json_req_prefer(
            "POST",
            "/test?on_conflict=id",
            &auth,
            "resolution=merge-duplicates",
            r#"[{"id":1,"s":"b"},{"id":2,"s":"c"}]"#,
        ),
    )
    .await;
    assert_eq!(upsert.status(), StatusCode::CREATED);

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
