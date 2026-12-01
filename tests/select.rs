mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::*;

fn test_table_env() -> TestEnv {
    make_env(
        &["test", "test_view"],
        r#"
        CREATE TABLE test (id INTEGER, s TEXT, v INTEGER);
        INSERT INTO test (id, s, v) VALUES (1, 'a', NULL), (2, 'b', NULL), (3, 'c', 1);
        CREATE VIEW test_view (id) AS SELECT id + 1 FROM test;
        "#,
    )
}

#[tokio::test]
async fn empty_table_returns_empty_array_not_null() {
    let env = make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER);",
    );
    let resp = send(env.app(), get("/test?select=id", &env.bearer())).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp.into_body()).await;
    assert_eq!(body, serde_json::json!([]));
}

#[tokio::test]
async fn select_with_eq_filter() {
    let env = test_table_env();
    let resp = send(env.app(), get("/test?select=id&id=eq.1", &env.bearer())).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp.into_body()).await;
    assert_eq!(body, serde_json::json!([{"id": 1}]));
}

#[tokio::test]
async fn select_operators_neq_lt_like_in_is() {
    let env = test_table_env();
    let auth = env.bearer();

    let neq = body_json(
        send(
            env.app(),
            get("/test?select=id&id=neq.1&s=lt.c&order=id.asc", &auth),
        )
        .await
        .into_body(),
    )
    .await;
    assert_eq!(neq, serde_json::json!([{"id": 2}]));

    let like = body_json(
        send(
            env.app(),
            get("/test?select=id&id=neq.1&s=like.c", &auth),
        )
        .await
        .into_body(),
    )
    .await;
    assert_eq!(like, serde_json::json!([{"id": 3}]));

    let inn = body_json(
        send(
            env.app(),
            get("/test?select=id&id=in.(1,2,4,10000)&order=id.asc", &auth),
        )
        .await
        .into_body(),
    )
    .await;
    assert_eq!(inn, serde_json::json!([{"id": 1}, {"id": 2}]));

    let is_null = body_json(
        send(
            env.app(),
            get("/test?select=id&v=is.null&order=id.asc", &auth),
        )
        .await
        .into_body(),
    )
    .await;
    assert_eq!(is_null, serde_json::json!([{"id": 1}, {"id": 2}]));
}

#[tokio::test]
async fn select_or_and_not_nesting() {
    let env = test_table_env();
    // id=eq.1 OR (NOT (id >= 3)) → ids 1 and 2
    let resp = send(
        env.app(),
        get(
            "/test?select=id&or=(id.eq.1,not.and(id.gte.3))&order=id.asc",
            &env.bearer(),
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp.into_body()).await;
    assert_eq!(body, serde_json::json!([{"id": 1}, {"id": 2}]));
}

#[tokio::test]
async fn select_order_limit_and_range_headers() {
    let env = make_env(
        &["test"],
        r#"
        CREATE TABLE test (id INTEGER);
        INSERT INTO test (id) VALUES (1),(2),(3),(4),(5),(6),(7),(8),(9),(10);
        "#,
    );
    let auth = env.bearer();

    let limited = body_json(
        send(
            env.app(),
            get("/test?select=id&order=id.asc&limit=3", &auth),
        )
        .await
        .into_body(),
    )
    .await;
    assert_eq!(
        limited,
        serde_json::json!([{"id": 1}, {"id": 2}, {"id": 3}])
    );

    let ranged = send(
        env.app(),
        Request::builder()
            .uri("/test?order=id.asc")
            .header("Authorization", &auth)
            .header("Range", "3-5")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(ranged.status(), StatusCode::OK);
    assert_eq!(ranged.headers().get("Content-Range").unwrap(), "3-5/*");
    let rows = body_json(ranged.into_body()).await;
    assert_eq!(
        rows,
        serde_json::json!([{"id": 4}, {"id": 5}, {"id": 6}])
    );

    let exact = send(
        env.app(),
        Request::builder()
            .uri("/test?order=id.asc")
            .header("Authorization", &auth)
            .header("Range", "3-5")
            .header("Prefer", "count=exact")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(exact.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(exact.headers().get("Content-Range").unwrap(), "3-5/10");
}

#[tokio::test]
async fn select_from_view() {
    let env = make_env(
        &["test", "test_view"],
        r#"
        CREATE TABLE test (id INTEGER);
        INSERT INTO test (id) VALUES (1), (1), (1);
        CREATE VIEW test_view (id) AS SELECT id + 1 FROM test;
        "#,
    );
    let resp = send(env.app(), get("/test_view?select=id", &env.bearer())).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp.into_body()).await;
    assert_eq!(body.as_array().unwrap().len(), 3);
    for row in body.as_array().unwrap() {
        assert_eq!(row["id"], 2);
    }
}

#[tokio::test]
async fn unsupported_media_type_on_write() {
    let env = books_env(&["books"]);
    let resp = send(
        env.app(),
        Request::builder()
            .method("POST")
            .uri("/books")
            .header("Authorization", env.bearer())
            .header("Content-Type", "text/plain")
            .body(Body::from(r#"{"id":1}"#))
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
}
