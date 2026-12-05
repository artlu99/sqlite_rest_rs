mod common;

use axum::http::{HeaderValue, StatusCode};
use common::*;

#[tokio::test]
async fn deny_table_not_on_allowlist() {
    let env = books_env(&["books"]);
    let resp = send(env.app(), get("/authors", &env.bearer())).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn insert_select_update_delete_roundtrip() {
    let env = books_env(&["books"]);
    let auth = env.bearer();

    let insert = send(
        env.app(),
        json_req_prefer(
            "POST",
            "/books",
            &auth,
            "return=representation",
            r#"{"id":1,"title":"Fairy Tale","author":"Stephen King","price":23.54}"#,
        ),
    )
    .await;
    assert_eq!(insert.status(), StatusCode::CREATED);
    assert_eq!(
        insert.headers().get("Preference-Applied").unwrap(),
        "return=representation"
    );
    let inserted = body_json(insert.into_body()).await;
    assert_eq!(inserted[0]["title"], "Fairy Tale");

    let select = send(env.app(), get("/books?id=eq.1&select=title,price", &auth)).await;
    assert_eq!(select.status(), StatusCode::OK);
    let rows = body_json(select.into_body()).await;
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["title"], "Fairy Tale");

    let patch = send(
        env.app(),
        json_req("PATCH", "/books?id=eq.1", &auth, r#"{"price":9.99}"#),
    )
    .await;
    assert_eq!(patch.status(), StatusCode::NO_CONTENT);

    let delete = send(env.app(), {
        axum::http::Request::builder()
            .method("DELETE")
            .uri("/books?id=eq.1")
            .header("Authorization", &auth)
            .body(axum::body::Body::empty())
            .unwrap()
    })
    .await;
    assert_eq!(delete.status(), StatusCode::NO_CONTENT);
}

/// JSON bodies declare `Content-Type: application/json`. Minimal mutations and
/// 405s match PostgREST: empty body, no content type (so clients that gate
/// JSON decoding on the header do not parse nothing).
#[tokio::test]
async fn content_type_matches_postgrest_mutation_shape() {
    let env = books_env(&["books"]);
    let auth = env.bearer();

    let json_ct = || "application/json";

    // 200 select with a body.
    let select = send(env.app(), get("/books?id=eq.1", &auth)).await;
    assert_eq!(select.status(), StatusCode::OK);
    assert_eq!(select.headers().get("content-type").unwrap(), json_ct());

    // Error responses.
    let unauthorized = send(env.app(), get("/books", "Bearer bogus")).await;
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        unauthorized.headers().get("content-type").unwrap(),
        json_ct()
    );

    // Minimal mutations: 201 insert, 204 patch/delete — empty, no Content-Type.
    let insert = send(
        env.app(),
        json_req(
            "POST",
            "/books",
            &auth,
            r#"{"id":1,"title":"Fairy Tale","author":"Stephen King","price":23.54}"#,
        ),
    )
    .await;
    assert_eq!(insert.status(), StatusCode::CREATED);
    assert!(insert.headers().get("content-type").is_none());
    assert_eq!(insert.headers().get("Content-Range").unwrap(), "*/*");
    assert!(body_bytes(insert.into_body()).await.is_empty());

    let patch = send(
        env.app(),
        json_req("PATCH", "/books?id=eq.1", &auth, r#"{"price":9.99}"#),
    )
    .await;
    assert_eq!(patch.status(), StatusCode::NO_CONTENT);
    assert!(patch.headers().get("content-type").is_none());
    assert_eq!(patch.headers().get("Content-Range").unwrap(), "0-0/*");
    assert_eq!(
        patch.headers().get("server").unwrap(),
        HeaderValue::from_str(&format!("sqlite_rest_rs/{}", env!("CARGO_PKG_VERSION"))).unwrap()
    );
    assert!(body_bytes(patch.into_body()).await.is_empty());

    let delete = send(env.app(), {
        axum::http::Request::builder()
            .method("DELETE")
            .uri("/books?id=eq.1")
            .header("Authorization", &auth)
            .body(axum::body::Body::empty())
            .unwrap()
    })
    .await;
    assert_eq!(delete.status(), StatusCode::NO_CONTENT);
    assert!(delete.headers().get("content-type").is_none());
    assert_eq!(delete.headers().get("Content-Range").unwrap(), "*/*");
    assert!(body_bytes(delete.into_body()).await.is_empty());

    // 405 for an unsupported method on a routed path.
    let trace = send(env.app(), {
        axum::http::Request::builder()
            .method("TRACE")
            .uri("/books")
            .header("Authorization", &auth)
            .body(axum::body::Body::empty())
            .unwrap()
    })
    .await;
    assert_eq!(trace.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert!(trace.headers().get("content-type").is_none());
    assert_eq!(
        trace.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );
    assert!(body_bytes(trace.into_body()).await.is_empty());

    // The 405 fallback sits inside the auth middleware: without a token the
    // request is rejected as 401 before routing, matching Go.
    let trace_unauthorized = send(env.app(), {
        axum::http::Request::builder()
            .method("TRACE")
            .uri("/books")
            .header("Authorization", "Bearer bogus")
            .body(axum::body::Body::empty())
            .unwrap()
    })
    .await;
    assert_eq!(trace_unauthorized.status(), StatusCode::UNAUTHORIZED);
}
