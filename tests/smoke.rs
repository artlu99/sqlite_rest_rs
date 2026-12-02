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
    assert_eq!(patch.status(), StatusCode::ACCEPTED);

    let delete = send(env.app(), {
        axum::http::Request::builder()
            .method("DELETE")
            .uri("/books?id=eq.1")
            .header("Authorization", &auth)
            .body(axum::body::Body::empty())
            .unwrap()
    })
    .await;
    assert_eq!(delete.status(), StatusCode::ACCEPTED);
}

/// Every response declares `Content-Type: application/json` — success and
/// error, with a body or empty. Remote consumers' SDKs gate JSON decoding on
/// the header, so an empty 201/202/405 without it fails client-side even with
/// the right status.
#[tokio::test]
async fn every_response_declares_content_type() {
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

    // Empty mutation bodies: 201 insert, 202 patch, 202 delete.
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
    assert_eq!(insert.headers().get("content-type").unwrap(), json_ct());

    let patch = send(
        env.app(),
        json_req("PATCH", "/books?id=eq.1", &auth, r#"{"price":9.99}"#),
    )
    .await;
    assert_eq!(patch.status(), StatusCode::ACCEPTED);
    assert_eq!(patch.headers().get("content-type").unwrap(), json_ct());
    assert_eq!(
        patch.headers().get("server").unwrap(),
        HeaderValue::from_str(&format!("sqlite_rest_rs/{}", env!("CARGO_PKG_VERSION"))).unwrap()
    );

    let delete = send(env.app(), {
        axum::http::Request::builder()
            .method("DELETE")
            .uri("/books?id=eq.1")
            .header("Authorization", &auth)
            .body(axum::body::Body::empty())
            .unwrap()
    })
    .await;
    assert_eq!(delete.status(), StatusCode::ACCEPTED);
    assert_eq!(delete.headers().get("content-type").unwrap(), json_ct());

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
    assert_eq!(trace.headers().get("content-type").unwrap(), json_ct());
    assert_eq!(
        trace.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );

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
