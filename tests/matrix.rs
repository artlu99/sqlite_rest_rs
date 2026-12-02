//! Generated matrices and boundary ladders: each input channel is exercised
//! across a range of shapes rather than one hand-picked fixture, so limits and
//! validation rules are pinned where they bite instead of only on the happy path.
mod common;

use axum::Router;
use axum::body::Body;
use axum::extract::DefaultBodyLimit;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use axum::routing::post;
use common::*;
use serde_json::{Value, json};
use sqlite_rest_rs::auth::JWT_LEEWAY_SECONDS;
use sqlite_rest_rs::db::Db;
use sqlite_rest_rs::query::{CompiledQuery, MAX_FILTER_NESTING};
use sqlite_rest_rs::routes::JsonPayload;
use std::time::{SystemTime, UNIX_EPOCH};

fn test_table() -> TestEnv {
    make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER PRIMARY KEY, name TEXT);
         INSERT INTO test (id, name) VALUES (1, 'a'), (2, 'b'), (3, 'c');",
    )
}

// ---------------------------------------------------------------------------
// Boundary ladder: filter nesting
// ---------------------------------------------------------------------------

/// `or=not.not.…(id.eq.1)` with `depth` `not.` prefixes.
fn negated(depth: usize) -> String {
    format!("{}(id.eq.1)", "not.".repeat(depth))
}

/// `or=and(and(…id.eq.1…))` with `depth` nested groups.
fn grouped(depth: usize) -> String {
    format!("{}id.eq.1{}", "and(".repeat(depth), ")".repeat(depth))
}

#[tokio::test]
async fn filter_nesting_ladder_is_bounded() {
    let env = test_table();
    let uri = |chain: &str| format!("/test?select=id&or={chain}");
    let all = json!([{"id": 1}, {"id": 2}, {"id": 3}]);

    // Shallow nesting filters as intended: an odd number of negations selects
    // everything but id 1, an even one selects id 1 again.
    for (chain, expected) in [
        (negated(1), json!([{"id": 2}, {"id": 3}])),
        (negated(2), json!([{"id": 1}])),
        (grouped(1), json!([{"id": 1}])),
        (grouped(2), json!([{"id": 1}])),
    ] {
        let resp = send(env.app(), get(&uri(&chain), &env.bearer())).await;
        assert_eq!(resp.status(), StatusCode::OK, "{chain}");
        assert_eq!(body_json(resp.into_body()).await, expected, "{chain}");
    }

    // Deep but allowed nesting: the parser answers (SQLite may still refuse
    // the expression); it never trips our limit.
    for chain in [negated(100), grouped(100), negated(190), grouped(190)] {
        let resp = send(env.app(), get(&uri(&chain), &env.bearer())).await;
        assert!(
            matches!(
                resp.status(),
                StatusCode::OK | StatusCode::INTERNAL_SERVER_ERROR
            ),
            "len {} -> {}",
            chain.len(),
            resp.status()
        );
    }

    // Beyond the limit: a plain 400, whatever the size of the input. Inputs
    // this deep used to overflow the stack and abort the process (at roughly
    // 3 000 levels). The ladder tops out where the HTTP layer stops: request
    // targets longer than 64 KiB are refused before they reach the parser.
    for depth in [250, 1_000, 5_000, 10_000] {
        for chain in [negated(depth), grouped(depth)] {
            let resp = send(env.app(), get(&uri(&chain), &env.bearer())).await;
            let status = resp.status();
            let body = body_json(resp.into_body()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "depth {depth}");
            assert_eq!(body["hint"], "query nesting is too deep", "depth {depth}");
        }
    }

    // The same limit applies to DELETE filters, and a refused query deletes nothing.
    let req = Request::builder()
        .method("DELETE")
        .uri(format!("/test?or={}", grouped(10_000)))
        .header("Authorization", env.bearer())
        .body(Body::empty())
        .unwrap();
    let resp = send(env.app(), req).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = send(env.app(), get("/test?select=id&order=id", &env.bearer())).await;
    assert_eq!(body_json(resp.into_body()).await, all);
}

#[test]
fn nesting_limit_is_exact_at_the_parser_boundary() {
    let at_limit = "not.".repeat(MAX_FILTER_NESTING);
    assert!(sqlite_rest_rs::query::parse_query_clauses(&at_limit).is_ok());

    let over = "not.".repeat(MAX_FILTER_NESTING + 1);
    let err = sqlite_rest_rs::query::parse_query_clauses(&over).unwrap_err();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert_eq!(err.hint.as_deref(), Some("query nesting is too deep"));
}

// ---------------------------------------------------------------------------
// Matrix: token claims
// ---------------------------------------------------------------------------

#[tokio::test]
async fn token_claims_matrix() {
    let env = test_table();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let later = now + 3600;
    let earlier = now - 3600;

    #[allow(clippy::type_complexity)]
    let cases: Vec<(&str, Value, StatusCode)> = vec![
        (
            "minimal",
            json!({"sub": "u1", "exp": later}),
            StatusCode::OK,
        ),
        ("no exp", json!({"sub": "u1"}), StatusCode::UNAUTHORIZED),
        (
            "exp beyond one year",
            json!({"exp": later + 366 * 24 * 3600}),
            StatusCode::UNAUTHORIZED,
        ),
        (
            "audience",
            json!({"sub": "u1", "aud": "api", "exp": later}),
            StatusCode::OK,
        ),
        (
            "audience list",
            json!({"aud": ["api", "other"], "exp": later}),
            StatusCode::OK,
        ),
        (
            "issuer + misc claims",
            json!({"iss": "https://idp.example", "jti": "a1", "email": "u@x", "admin": true, "exp": later}),
            StatusCode::OK,
        ),
        ("exp in the future", json!({"exp": later}), StatusCode::OK),
        (
            "nbf in the past",
            json!({"nbf": earlier, "exp": later}),
            StatusCode::OK,
        ),
        ("iat now", json!({"iat": now, "exp": later}), StatusCode::OK),
        (
            "expired beyond leeway",
            json!({"exp": earlier}),
            StatusCode::UNAUTHORIZED,
        ),
        (
            "not valid yet beyond leeway",
            json!({"nbf": later, "exp": later}),
            StatusCode::UNAUTHORIZED,
        ),
        (
            "otherwise fine, but expired",
            json!({"sub": "u1", "exp": earlier, "aud": "api"}),
            StatusCode::UNAUTHORIZED,
        ),
    ];

    for (name, claims, expected) in cases {
        let auth = format!("Bearer {}", env.mint(&claims));
        let resp = send(env.app(), get("/test?select=id&id=eq.1", &auth)).await;
        let status = resp.status();
        let body = body_json(resp.into_body()).await;
        assert_eq!(status, expected, "{name}: {body}");
        match name {
            "expired beyond leeway" => assert_eq!(body["hint"], "token has expired"),
            "not valid yet beyond leeway" => assert_eq!(body["hint"], "token is not valid yet"),
            "no exp" => assert_eq!(body["hint"], "token is missing exp claim"),
            "exp beyond one year" => {
                assert_eq!(body["hint"], "token expiry exceeds the one-year maximum")
            }
            _ => {}
        }
    }

    // exp is honoured with slack for clock skew: a token that expired within
    // the leeway is still accepted.
    let inside_leeway = json!({"exp": now - JWT_LEEWAY_SECONDS / 2});
    let auth = format!("Bearer {}", env.mint(&inside_leeway));
    let resp = send(env.app(), get("/test?select=id", &auth)).await;
    assert_eq!(resp.status(), StatusCode::OK, "within leeway");
}

// ---------------------------------------------------------------------------
// Matrix: identifiers in every slot where a request names one
// ---------------------------------------------------------------------------

/// Shapes no slot may accept.
const MALFORMED: [&str; 8] = ["a-b", "1x", "a b", "a;b", "(a)", "a--", "a\"b", "a)b"];

const SLOTS: [&str; 10] = [
    "filter",
    "filter in group",
    "negated filter",
    "order",
    "select",
    "select rename",
    "select cast",
    "on_conflict",
    "payload column",
    "set column",
];

fn enc(ident: &str) -> String {
    ident
        .replace('%', "%25")
        .replace(' ', "%20")
        .replace(';', "%3B")
        .replace('"', "%22")
}

/// Build the request that puts `ident` into the given slot.
fn in_slot(slot: &str, ident: &str, auth: &str) -> Request<Body> {
    let e = enc(ident);
    match slot {
        "filter" => get(&format!("/test?select=id&{e}=eq.1"), auth),
        "filter in group" => get(&format!("/test?select=id&or=(id.eq.1,{e}.eq.1)"), auth),
        "negated filter" => get(&format!("/test?select=id&or=(not.{e}.eq.1)"), auth),
        "order" => get(&format!("/test?select=id&order={e}"), auth),
        "select" => get(&format!("/test?select={e}"), auth),
        "select rename" => get(&format!("/test?select=alias:{e}"), auth),
        "select cast" => get(&format!("/test?select={e}::text"), auth),
        "on_conflict" => json_req_prefer(
            "POST",
            &format!("/test?on_conflict={e}"),
            auth,
            "resolution=ignore-duplicates",
            r#"{"id":1,"name":"x"}"#,
        ),
        "payload column" => json_req("POST", "/test", auth, &json!({ ident: 1 }).to_string()),
        "set column" => json_req(
            "PATCH",
            "/test?id=eq.1",
            auth,
            &json!({ ident: 1 }).to_string(),
        ),
        other => panic!("unknown slot {other}"),
    }
}

#[tokio::test]
async fn malformed_identifiers_are_rejected_in_every_slot() {
    let env = test_table();
    for slot in SLOTS {
        for ident in MALFORMED {
            let resp = send(env.app(), in_slot(slot, ident, &env.bearer())).await;
            let status = resp.status();
            let body = body_json(resp.into_body()).await;
            // The parser may reject the shape before the name is even looked
            // at ("incomplete sub query" for `(a)=eq.1`); what matters is that
            // nothing here is accepted or reaches SQLite.
            assert_eq!(status, StatusCode::BAD_REQUEST, "{slot}: {ident:?}");
            assert!(
                body["hint"].as_str().is_some_and(|h| !h.is_empty()),
                "{slot}: {ident:?}: {body}"
            );
        }
    }

    // Nothing above changed any data.
    let resp = send(
        env.app(),
        get("/test?select=id,name&order=id", &env.bearer()),
    )
    .await;
    assert_eq!(
        body_json(resp.into_body()).await,
        json!([
            {"id": 1, "name": "a"},
            {"id": 2, "name": "b"},
            {"id": 3, "name": "c"}
        ])
    );
}

/// A name that matches no column is an error in every slot. (With SQLite's
/// double-quoted-string fallback compiled in, a quoted unknown column silently
/// becomes a string literal and filters match nothing; see `.cargo/config.toml`.)
#[tokio::test]
async fn unknown_identifiers_fail_loudly_in_every_slot() {
    let env = test_table();
    for slot in SLOTS {
        let resp = send(env.app(), in_slot(slot, "nope", &env.bearer())).await;
        let status = resp.status();
        let body = body_json(resp.into_body()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{slot}");
        let message = body["message"].as_str().expect("message");
        assert!(message.contains("nope"), "{slot}: {message}");
        // The compiled statement is never echoed back.
        assert!(message.len() < 120, "{slot}: {message}");
    }

    // In particular a filter on an unknown column selects nothing and
    // deletes nothing, instead of quietly succeeding.
    let resp = send(env.app(), get("/test?select=id&nope=eq.1", &env.bearer())).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = send(
        env.app(),
        json_req("DELETE", "/test?nope=eq.1", &env.bearer(), ""),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = send(env.app(), get("/test?select=id&order=id", &env.bearer())).await;
    assert_eq!(
        body_json(resp.into_body()).await.as_array().unwrap().len(),
        3
    );
}

// ---------------------------------------------------------------------------
// Foreign keys
// ---------------------------------------------------------------------------

fn family() -> TestEnv {
    make_env(
        &["parent", "child"],
        "CREATE TABLE parent (id INTEGER PRIMARY KEY);
         CREATE TABLE child (id INTEGER PRIMARY KEY, parent INTEGER REFERENCES parent(id));
         INSERT INTO parent (id) VALUES (1);
         INSERT INTO child (id, parent) VALUES (1, 1);",
    )
}

async fn expect_fk_error(resp: Response) {
    let status = resp.status();
    let body = body_json(resp.into_body()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["message"], "FOREIGN KEY constraint failed");
}

/// Foreign keys are enforced on every write path (see README "Foreign keys").
#[tokio::test]
async fn foreign_keys_are_enforced_on_every_write_path() {
    let env = family();
    let auth = env.bearer();

    // insert / update pointing at a missing parent
    expect_fk_error(
        send(
            env.app(),
            json_req("POST", "/child", &auth, r#"{"id":2,"parent":999}"#),
        )
        .await,
    )
    .await;
    expect_fk_error(
        send(
            env.app(),
            json_req("PATCH", "/child?id=eq.1", &auth, r#"{"parent":42}"#),
        )
        .await,
    )
    .await;
    expect_fk_error(
        send(
            env.app(),
            json_req("PUT", "/child?id=eq.1", &auth, r#"{"parent":42}"#),
        )
        .await,
    )
    .await;
    // deleting a parent that is still referenced
    expect_fk_error(send(env.app(), json_req("DELETE", "/parent?id=eq.1", &auth, "")).await).await;
    // batch insert where one row dangles: the whole statement is rejected
    expect_fk_error(
        send(
            env.app(),
            json_req(
                "POST",
                "/child",
                &auth,
                r#"[{"id":3,"parent":1},{"id":4,"parent":9}]"#,
            ),
        )
        .await,
    )
    .await;

    // A consistent write goes through, and the parent is deletable once unreferenced.
    let resp = send(
        env.app(),
        json_req("POST", "/child", &auth, r#"{"id":5,"parent":1}"#),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let resp = send(env.app(), json_req("DELETE", "/child", &auth, "")).await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let resp = send(env.app(), json_req("DELETE", "/parent?id=eq.1", &auth, "")).await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);

    // The refused writes left no rows behind.
    let resp = send(env.app(), get("/child?select=id&order=id", &auth)).await;
    assert_eq!(body_json(resp.into_body()).await, json!([]));
}

// ---------------------------------------------------------------------------
// Request body size
// ---------------------------------------------------------------------------

#[tokio::test]
async fn multi_megabyte_payloads_are_accepted() {
    let env = make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER PRIMARY KEY, note TEXT);",
    );
    let note = "x".repeat(3 * 1024 * 1024);
    let resp = send(
        env.app(),
        json_req(
            "POST",
            "/test",
            &env.bearer(),
            &json!({ "id": 1, "note": note }).to_string(),
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);

    let resp = send(env.app(), get("/test?select=note", &env.bearer())).await;
    let rows = body_json(resp.into_body()).await;
    assert_eq!(rows[0]["note"].as_str().unwrap().len(), 3 * 1024 * 1024);
}

#[tokio::test]
async fn oversized_payload_is_413_in_the_json_error_shape() {
    // The real limit is far too large to send in a test; a tiny router with
    // the same extractor proves the rejection is rendered by our error type.
    async fn echo(JsonPayload(body): JsonPayload) -> String {
        body.len().to_string()
    }
    let app = Router::new()
        .route("/echo", post(echo))
        .layer(DefaultBodyLimit::max(64));

    let post = |content_type: &str, body: &str| {
        Request::builder()
            .method("POST")
            .uri("/echo")
            .header("Content-Type", content_type)
            .body(Body::from(body.to_string()))
            .unwrap()
    };

    let resp = send(app.clone(), post("application/json", "hello")).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_bytes(resp.into_body()).await, "5");

    let resp = send(app.clone(), post("application/json", &"y".repeat(65))).await;
    let status = resp.status();
    let body = body_json(resp.into_body()).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body, json!({"message": "Payload Too Large"}));

    // Content type is judged before the body is read: an unsupported type
    // is a 415 even when the body is also too large.
    let resp = send(app, post("text/plain", &"y".repeat(65))).await;
    assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

// ---------------------------------------------------------------------------
// SQLite error text
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sqlite_errors_name_the_problem_without_echoing_the_statement() {
    let env = test_table();
    let auth = env.bearer();
    let message = |uri: &'static str| {
        let app = env.app();
        let auth = auth.clone();
        async move {
            let resp = send(app, get(uri, &auth)).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{uri}");
            body_json(resp.into_body()).await["message"]
                .as_str()
                .unwrap()
                .to_string()
        }
    };

    // SQLite's wording for a quoted name that matches no column, with the
    // double-quoted-string fallback disabled.
    assert_eq!(
        message("/test?select=nope").await,
        "no such column: \"nope\" - should this be a string literal in single-quotes?"
    );

    // A statement with tens of thousands of placeholders still yields a
    // one-line message.
    let rows: Vec<String> = (10_000..50_000)
        .map(|id| format!(r#"{{"id":{id}}}"#))
        .collect();
    let resp = send(
        env.app(),
        json_req("POST", "/test", &auth, &format!("[{}]", rows.join(","))),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(resp.into_body()).await["message"],
        "too many SQL variables"
    );
}

// ---------------------------------------------------------------------------
// Opening the database
// ---------------------------------------------------------------------------

fn pragma(db: &Db, name: &str) -> Value {
    let rows = db
        .query_maps(&CompiledQuery::new(format!("pragma {name}"), vec![]))
        .unwrap();
    Value::Object(rows[0].clone())
}

#[test]
fn opening_a_file_applies_connection_settings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("books.db");
    let target = path.to_str().unwrap();

    // Opening creates the file...
    assert!(!path.exists());
    let db = Db::open(target).unwrap();
    assert!(path.exists());

    // ...with foreign keys enforced and writers waiting for locks.
    assert_eq!(pragma(&db, "foreign_keys"), json!({"foreign_keys": 1}));
    assert_eq!(pragma(&db, "busy_timeout"), json!({"timeout": 5000}));
    db.execute_sql(
        "CREATE TABLE parent (id INTEGER PRIMARY KEY);
         CREATE TABLE child (parent INTEGER REFERENCES parent(id));",
    )
    .unwrap();
    let err = db
        .execute(&CompiledQuery::new(
            r#"insert into "child" ("parent") values (?)"#,
            vec![rusqlite::types::Value::Integer(99)],
        ))
        .unwrap_err();
    assert_eq!(err.message, "FOREIGN KEY constraint failed");
}

#[test]
fn opening_in_memory_applies_the_same_settings() {
    let db = Db::open_in_memory().unwrap();
    assert_eq!(pragma(&db, "foreign_keys"), json!({"foreign_keys": 1}));
}

#[test]
fn read_only_uris_open_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("books.db");
    let target = path.to_str().unwrap();
    Db::open(target).unwrap();

    let db = Db::open(&format!("file:{target}?mode=ro")).unwrap();
    let err = db.execute_sql("CREATE TABLE t (x)").unwrap_err();
    assert!(err.message.contains("readonly"), "{}", err.message);

    // A read-only open never creates the file.
    let missing = dir.path().join("missing.db");
    let err = Db::open(&format!("file:{}?mode=ro", missing.display())).unwrap_err();
    assert!(!missing.exists());
    assert!(err.message.contains("unable to open"), "{}", err.message);
}

#[test]
fn targets_that_would_not_mean_what_they_say_are_refused() {
    // A go-sqlite3 style DSN is not a file name: SQLite would create an empty
    // database literally called `books.db?_journal_mode=WAL` and serve that.
    let dir = tempfile::tempdir().unwrap();
    let dsn = dir.path().join("books.db?_journal_mode=WAL");
    let err = Db::open(dsn.to_str().unwrap()).unwrap_err();
    assert!(
        err.message.contains("file:books.db?mode=ro"),
        "{}",
        err.message
    );
    assert!(!dsn.exists());

    let err = Db::open("").unwrap_err();
    assert!(err.message.contains("empty"), "{}", err.message);
}
