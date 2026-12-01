mod common;

use axum::http::StatusCode;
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
