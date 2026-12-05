mod common;

use axum::body::Body;
use axum::http::{HeaderValue, Request, StatusCode};
use common::*;
use jsonwebtoken::Algorithm;
use sqlite_rest_rs::db::Db;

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

    // `rewrite_secret` advances the mtime, so the cache notices immediately.
    env.rewrite_secret(b"rotated-secret");

    let stale = send(env.app(), get("/books", &env.bearer())).await;
    assert_eq!(stale.status(), StatusCode::UNAUTHORIZED);

    let fresh = env.mint_token_for_secret(b"rotated-secret");
    let ok2 = send(env.app(), get("/books", &format!("Bearer {fresh}"))).await;
    assert_eq!(ok2.status(), StatusCode::OK);
}

/// `--auth-disabled` lets every request through, even with bad credentials.
#[tokio::test]
async fn auth_disabled_allows_missing_or_invalid_tokens() {
    let env = make_env_no_auth(
        &["books"],
        "CREATE TABLE books (id INTEGER); INSERT INTO books (id) VALUES (1);",
    );

    for auth in [None, Some("Bearer not-a-jwt"), Some("Basic dXNlcjpwYXNz")] {
        let mut builder = Request::builder().uri("/books?select=id");
        if let Some(value) = auth {
            builder = builder.header("Authorization", value);
        }
        let resp = send(env.app(), builder.body(Body::empty()).unwrap()).await;
        assert_eq!(resp.status(), StatusCode::OK, "auth={auth:?}");
        let body = body_json(resp.into_body()).await;
        assert_eq!(body, serde_json::json!([{"id": 1}]), "auth={auth:?}");
    }
}

/// Writes also pass without a token when auth is disabled.
#[tokio::test]
async fn auth_disabled_allows_writes() {
    let env = make_env_no_auth(&["books"], "CREATE TABLE books (id INTEGER);");
    let resp = send(
        env.app(),
        json_req("POST", "/books", "unused", r#"{"id":1}"#),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
}

/// `Server` is set on error responses too, like Go's responseHeader(); the
/// value names our binary (`sqlite_rest_rs/<version>`), not Go's product name.
#[tokio::test]
async fn server_header_present_on_errors_and_success() {
    let env = books_env(&["books"]);

    let ok = send(env.app(), get("/books", &env.bearer())).await;
    assert_eq!(
        ok.headers().get("Server").unwrap(),
        HeaderValue::from_str(&format!("sqlite_rest_rs/{}", env!("CARGO_PKG_VERSION"))).unwrap()
    );

    let err = send(env.app(), get("/books", "Bearer junk")).await;
    assert_eq!(err.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        err.headers().get("Server").unwrap(),
        HeaderValue::from_str(&format!("sqlite_rest_rs/{}", env!("CARGO_PKG_VERSION"))).unwrap()
    );

    // Every response carries nosniff, success and error alike.
    assert_eq!(
        ok.headers().get("X-Content-Type-Options").unwrap(),
        "nosniff"
    );
    assert_eq!(
        err.headers().get("X-Content-Type-Options").unwrap(),
        "nosniff"
    );
}

/// CORS is opt-in: no origin is allowed unless `--cors-origin` is configured,
/// and configured origins are matched explicitly.
#[tokio::test]
async fn cors_origins_are_restricted() {
    let env = books_env(&["books"]);
    let auth = env.bearer();

    let with_origin = |app: axum::Router, origin: &str| {
        let app = app.clone();
        let origin = origin.to_string();
        let auth = auth.clone();
        async move {
            send(
                app,
                Request::builder()
                    .uri("/books")
                    .header("Authorization", auth)
                    .header("Origin", origin)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
        }
    };

    // Default: no CORS layer, no header even with an Origin present.
    let resp = with_origin(env.app(), "http://good.example").await;
    assert!(resp.headers().get("Access-Control-Allow-Origin").is_none());

    // Configured origin is allowed; an unlisted one is not.
    let app = env.app_with_cors(&["http://good.example"]);
    let resp = with_origin(app.clone(), "http://good.example").await;
    assert_eq!(
        resp.headers().get("Access-Control-Allow-Origin").unwrap(),
        "http://good.example"
    );
    let resp = with_origin(app, "http://evil.example").await;
    assert!(resp.headers().get("Access-Control-Allow-Origin").is_none());
}

/// Tokens issued by an identity provider carry an `aud` claim. No audience is
/// configured here, so the claim is accepted rather than required to match.
#[tokio::test]
async fn token_with_audience_claim_is_accepted() {
    let env = books_env(&["books"]);
    for claims in [
        serde_json::json!({"sub": "u1", "aud": "my-api", "exp": now_plus(3600)}),
        serde_json::json!({"aud": ["my-api", "other"], "exp": now_plus(3600)}),
    ] {
        let auth = format!("Bearer {}", env.mint(&claims));
        let resp = send(env.app(), get("/books", &auth)).await;
        assert_eq!(resp.status(), StatusCode::OK, "{claims}");
    }
}

/// Rejection hints are short and stable; the JWT library's own error text
/// leaks parser internals (the algorithms it knows about, serde messages).
#[tokio::test]
async fn rejection_hints_are_short_and_stable() {
    let env = books_env(&["books"]);
    let hint_of = |auth: String| {
        let app = env.app();
        async move {
            let resp = send(app, get("/books", &auth)).await;
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{auth}");
            body_json(resp.into_body()).await["hint"]
                .as_str()
                .unwrap()
                .to_string()
        }
    };

    // header.payload with no signature
    let unsigned = format!("{}.", env.token.rsplit_once('.').unwrap().0);
    // the same payload and signature under a header naming another algorithm
    let segments: Vec<&str> = env.token.split('.').collect();
    let (payload, signature) = (segments[1], segments[2]);
    let alg_none = format!("eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.{payload}.");
    let alg_rs256 = format!("eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.{payload}.{signature}");

    let cases = [
        (
            format!("Bearer {}", env.mint_token_for_secret(b"other-secret")),
            "token signature is invalid",
        ),
        (format!("Bearer {unsigned}"), "token signature is invalid"),
        (
            format!("Bearer {alg_rs256}"),
            "token signing algorithm is not allowed",
        ),
        (format!("Bearer {alg_none}"), "token is malformed"),
        ("Bearer a.b".into(), "token is malformed"),
        ("Bearer not-a-jwt".into(), "token is malformed"),
    ];
    for (auth, expected) in cases {
        let hint = hint_of(auth.clone()).await;
        assert_eq!(hint, expected, "{auth}");
        for leak in [
            "expected one of",
            "line 1 column",
            "HS384",
            "invalid symbol",
        ] {
            assert!(!hint.contains(leak), "{auth}: {hint}");
        }
        assert!(hint.len() < 60, "{auth}: {hint}");
    }
}

#[tokio::test]
async fn all_hmac_algorithms_are_accepted() {
    let env = books_env(&["books"]);
    let claims = serde_json::json!({"sub": "u1", "exp": now_plus(3600)});
    for algorithm in [Algorithm::HS256, Algorithm::HS384, Algorithm::HS512] {
        let auth = format!("Bearer {}", env.mint_with(algorithm, &claims));
        let resp = send(env.app(), get("/books", &auth)).await;
        assert_eq!(resp.status(), StatusCode::OK, "{algorithm:?}");
    }
}

/// An empty token file is an empty HMAC key: a token minted with it needs no
/// knowledge of any secret. The server fails closed instead of accepting it.
#[tokio::test]
async fn empty_token_file_fails_closed() {
    let env = books_env(&["books"]);
    env.rewrite_secret(b"");

    let forged = env.mint_token_for_secret(b"");
    let resp = send(env.app(), get("/books", &format!("Bearer {forged}"))).await;
    let status = resp.status();
    let body = body_json(resp.into_body()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["message"], "Internal Server Error");
}

/// A token file that becomes readable by other local users after startup —
/// a rotation that recreates it with default permissions — is refused from
/// that moment on, not only when the server boots.
#[cfg(unix)]
#[tokio::test]
async fn token_file_opened_to_others_after_startup_fails_closed() {
    use std::os::unix::fs::PermissionsExt;
    let env = books_env(&["books"]);
    let ok = send(env.app(), get("/books", &env.bearer())).await;
    assert_eq!(ok.status(), StatusCode::OK);

    std::fs::write(env.token_file.path(), b"topsecret").unwrap();
    std::fs::set_permissions(
        env.token_file.path(),
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();

    let resp = send(env.app(), get("/books", &env.bearer())).await;
    let status = resp.status();
    let body = body_json(resp.into_body()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(
        body,
        serde_json::json!({"message": "Internal Server Error"})
    );

    // Tightened again: serving resumes without a restart.
    std::fs::set_permissions(
        env.token_file.path(),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let ok = send(env.app(), get("/books", &env.bearer())).await;
    assert_eq!(ok.status(), StatusCode::OK);
}

/// A token without `exp` never expires. That is the Go behaviour and the
/// default here, kept for static tokens; `--require-exp` opts out of it.
#[tokio::test]
async fn token_without_exp_is_accepted_unless_required() {
    // Default: accepted.
    let env = books_env(&["books"]);
    let auth = format!("Bearer {}", env.mint(&serde_json::json!({"sub": "u1"})));
    let resp = send(env.app(), get("/books", &auth)).await;
    assert_eq!(resp.status(), StatusCode::OK);

    // `--require-exp`: refused, with a hint that says what is missing.
    let env = make_env_exp_required(
        &["books"],
        "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT);",
    );
    for claims in [
        serde_json::json!({"sub": "u1"}),
        serde_json::json!({"sub": "u1", "iat": 1}),
    ] {
        let auth = format!("Bearer {}", env.mint(&claims));
        let resp = send(env.app(), get("/books", &auth)).await;
        let status = resp.status();
        let body = body_json(resp.into_body()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{claims}: {body}");
        assert_eq!(body["hint"], "token is missing required claim exp");
    }

    // With an `exp` the token is judged on it, as always.
    for (seconds, expected) in [(3600, StatusCode::OK), (-60, StatusCode::UNAUTHORIZED)] {
        let auth = format!(
            "Bearer {}",
            env.mint(&serde_json::json!({"sub": "u1", "exp": now_plus(seconds)}))
        );
        let resp = send(env.app(), get("/books", &auth)).await;
        assert_eq!(resp.status(), expected, "exp in {seconds}s");
    }
}

/// `exp` carries no maximum lifetime: a token expiring years out is accepted,
/// matching the Go implementation. The claim is still honoured when present.
#[tokio::test]
async fn token_expiring_beyond_one_year_is_accepted() {
    let env = books_env(&["books"]);
    for seconds in [366 * 24 * 3600, 10 * 365 * 24 * 3600] {
        let auth = format!(
            "Bearer {}",
            env.mint(&serde_json::json!({"exp": now_plus(seconds)}))
        );
        let resp = send(env.app(), get("/books", &auth)).await;
        assert_eq!(resp.status(), StatusCode::OK, "{seconds}s out");
    }
}

/// Zero leeway, like Go's parser: an expired token is rejected immediately and
/// a not-yet-valid token stays invalid until `nbf` passes.
#[tokio::test]
async fn expired_and_early_tokens_are_rejected_without_leeway() {
    let env = books_env(&["books"]);

    let expired = format!(
        "Bearer {}",
        env.mint(&serde_json::json!({"exp": now_plus(-120)}))
    );
    let resp = send(env.app(), get("/books", &expired)).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let body = body_json(resp.into_body()).await;
    assert_eq!(body["hint"], "token has expired");

    let early = format!(
        "Bearer {}",
        env.mint(&serde_json::json!({"nbf": now_plus(120), "exp": now_plus(3600)}))
    );
    let resp = send(env.app(), get("/books", &early)).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let body = body_json(resp.into_body()).await;
    assert_eq!(body["hint"], "token is not valid yet");
}

/// No `5xx` body carries the fault's own text: it names files, drivers and
/// I/O, which is the operator's to read in the log, not the client's. Two
/// different internal faults are forced here — an unreadable token file and
/// a write to a read-only database — and both answer the same fixed body.
#[tokio::test]
async fn internal_errors_answer_with_a_fixed_body() {
    let generic = serde_json::json!({"message": "Internal Server Error"});

    // Fault 1: the token file is gone, so its stat fails with the path in it.
    let env = books_env(&["books"]);
    std::fs::remove_file(env.token_file.path()).unwrap();
    let resp = send(env.app(), get("/books", &env.bearer())).await;
    let status = resp.status();
    let body = body_json(resp.into_body()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body, generic);
    for leak in ["auth token file", "failed to stat", "os error", ".tmp"] {
        assert!(!body.to_string().contains(leak), "{leak}: {body}");
    }

    // Fault 2: a database opened read-only is written to.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("books.db");
    Db::open(path.to_str().unwrap(), 1, false)
        .unwrap()
        .execute_sql("CREATE TABLE books (id INTEGER);")
        .unwrap();
    let env = make_env_on(
        Db::open(&format!("file:{}?mode=ro", path.display()), 1, false).unwrap(),
        &["books"],
        "",
    );
    let resp = send(
        env.app(),
        json_req("POST", "/books", &env.bearer(), r#"{"id":1}"#),
    )
    .await;
    let status = resp.status();
    let body = body_json(resp.into_body()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body, generic);
    for leak in ["readonly", "sqlite", "books.db", ".tmp"] {
        assert!(!body.to_string().contains(leak), "{leak}: {body}");
    }

    // The response is otherwise a regular one of this API.
    let resp = send(env.app(), get("/books", &env.bearer())).await;
    assert_eq!(resp.status(), StatusCode::OK);
}
