mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::*;
use std::time::Duration;

#[tokio::test]
async fn missing_authorization_is_401() {
    let env = books_env(&["books"]);
    let resp = send(
        env.app(),
        Request::builder()
            .uri("/books")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_json_message(resp, StatusCode::UNAUTHORIZED, "Unauthorized").await;
}

#[tokio::test]
async fn invalid_bearer_token_is_401() {
    let env = books_env(&["books"]);
    let resp = send(env.app(), get("/books", "Bearer not-a-jwt")).await;
    assert_json_message(resp, StatusCode::UNAUTHORIZED, "Unauthorized").await;
}

#[tokio::test]
async fn wrong_signature_is_401() {
    let env = books_env(&["books"]);
    let bad = env.mint_token_for_secret(b"other-secret");
    let resp = send(env.app(), get("/books", &format!("Bearer {bad}"))).await;
    assert_json_message(resp, StatusCode::UNAUTHORIZED, "Unauthorized").await;
}

#[tokio::test]
async fn empty_allowlist_denies_all_tables() {
    let env = books_env(&[]);
    let resp = send(env.app(), get("/books", &env.bearer())).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let body = body_json(resp.into_body()).await;
    assert_eq!(body["message"], "Access Restricted");
}

#[tokio::test]
async fn token_file_reload_on_mtime_change() {
    let env = books_env(&["books"]);

    // Prime cache with original secret.
    let ok = send(env.app(), get("/books", &env.bearer())).await;
    assert_eq!(ok.status(), StatusCode::OK);

    // Ensure mtime changes on typical filesystems.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    env.rewrite_secret(b"rotated-secret");

    let stale = send(env.app(), get("/books", &env.bearer())).await;
    assert_eq!(stale.status(), StatusCode::UNAUTHORIZED);

    let fresh = env.mint_token_for_secret(b"rotated-secret");
    let ok2 = send(env.app(), get("/books", &format!("Bearer {fresh}"))).await;
    assert_eq!(ok2.status(), StatusCode::OK);
}
