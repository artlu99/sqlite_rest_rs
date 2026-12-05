//! Generated matrices and boundary ladders: each input channel is exercised
//! across a range of shapes rather than one hand-picked fixture, so limits and
//! validation rules are pinned where they bite instead of only on the happy path.
mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use common::*;
use serde_json::{Value, json};
use sqlite_rest_rs::db::Db;
use sqlite_rest_rs::query::{CompiledQuery, MAX_FILTER_NESTING};
use sqlite_rest_rs::routes::HttpLimits;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
        (
            "no exp (static token)",
            json!({"sub": "u1"}),
            StatusCode::OK,
        ),
        (
            "exp beyond one year",
            json!({"exp": later + 366 * 24 * 3600}),
            StatusCode::OK,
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
        ("expired", json!({"exp": earlier}), StatusCode::UNAUTHORIZED),
        (
            "not valid yet",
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
            "expired" => assert_eq!(body["hint"], "token has expired"),
            "not valid yet" => assert_eq!(body["hint"], "token is not valid yet"),
            _ => {}
        }
    }

    // Zero leeway, like Go's parser: an expiry in the past is rejected no
    // matter how recent — clock skew is not tolerated.
    let just_expired = json!({"exp": now - 120});
    let auth = format!("Bearer {}", env.mint(&just_expired));
    let resp = send(env.app(), get("/test?select=id", &auth)).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "no leeway");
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
    make_env_with_foreign_keys(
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

/// With `--foreign-keys`, constraints are enforced on every write path.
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
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let resp = send(env.app(), json_req("DELETE", "/parent?id=eq.1", &auth, "")).await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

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
    let env = test_table();
    // The default is 10 MiB, far too large to bother sending; the real
    // routes with a tiny limit exercise the same code path.
    const LIMIT: usize = 64;
    let app = env.app_with_limits(HttpLimits {
        max_body_bytes: LIMIT,
        ..HttpLimits::default()
    });

    let post = |content_type: &'static str, body: Body| {
        Request::builder()
            .method("POST")
            .uri("/test")
            .header("Authorization", env.bearer())
            .header("Content-Type", content_type)
            .body(body)
            .unwrap()
    };

    let resp = send(
        app.clone(),
        post("application/json", Body::from(r#"{"id":4,"name":"hello"}"#)),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);

    // One byte over: refused as the regular JSON error, before it is parsed.
    let resp = send(
        app.clone(),
        post("application/json", Body::from("y".repeat(LIMIT + 1))),
    )
    .await;
    let status = resp.status();
    let body = body_json(resp.into_body()).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body, json!({"message": "Payload Too Large"}));

    // Content type is judged before the body is read: an unsupported type
    // is a 415 even when the body is also too large.
    let resp = send(
        app.clone(),
        post("text/plain", Body::from("y".repeat(LIMIT + 1))),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // "Quickly" means without the rest of the request: a body that is over
    // the limit and then never ends is still refused.
    let resp = tokio::time::timeout(
        Duration::from_secs(5),
        send(
            app,
            post("application/json", stalling_body(&[b'x'; LIMIT + 1])),
        ),
    )
    .await
    .expect("the refusal must not wait for the body to end");
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // Nothing above the valid insert was written.
    let rows = body_json(
        send(env.app(), get("/test?select=id&order=id", &env.bearer()))
            .await
            .into_body(),
    )
    .await;
    assert_eq!(rows.as_array().unwrap().len(), 4);
}

// ---------------------------------------------------------------------------
// Request timeout
// ---------------------------------------------------------------------------

/// A client that announces a body and then stops sending gets its 408 once
/// the budget runs out. In-process this shows the request future completing
/// on its own; `tests/process.rs` shows the same over a real socket.
#[tokio::test]
async fn a_request_that_never_completes_is_cut_off() {
    let env = test_table();
    let limits = HttpLimits {
        request_timeout: Duration::from_millis(100),
        ..HttpLimits::default()
    };
    let app = env.app_with_limits(limits);

    // A POST whose body starts arriving and then stops, forever.
    let resp = tokio::time::timeout(
        Duration::from_secs(5),
        send(
            app,
            Request::builder()
                .method("POST")
                .uri("/test")
                .header("Authorization", env.bearer())
                .header("Content-Type", "application/json")
                .body(stalling_body(b"{\"id\":"))
                .unwrap(),
        ),
    )
    .await
    .expect("the timeout must answer a stalled request");

    assert_eq!(resp.status(), StatusCode::REQUEST_TIMEOUT);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/json"
    );
    assert_eq!(
        resp.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );
    assert_eq!(
        body_json(resp.into_body()).await,
        json!({"message": "Request Timeout"})
    );

    // The stalled request left nothing behind: the same routes still serve
    // an ordinary request. Given a comfortable budget, because what is being
    // checked is the routes, not this machine's speed.
    let resp = send(env.app(), get("/test?select=id&order=id", &env.bearer())).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        body_json(resp.into_body()).await.as_array().unwrap().len(),
        3
    );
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
    let (json, _) = db
        .query_json(&CompiledQuery::new(format!("pragma {name}"), vec![]))
        .unwrap();
    let rows: Vec<Value> = serde_json::from_slice(&json).unwrap();
    rows.into_iter().next().unwrap()
}

/// A rollback-journal database made by something other than this server.
fn plain_database(path: &std::path::Path) {
    rusqlite::Connection::open(path)
        .unwrap()
        .execute_batch("CREATE TABLE t (x);")
        .unwrap();
}

fn journal_mode(path: &std::path::Path) -> String {
    rusqlite::Connection::open(path)
        .unwrap()
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap()
}

#[test]
fn opening_a_file_applies_connection_settings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("books.db");
    let target = path.to_str().unwrap();

    // Opening creates the file, with the pool that was asked for...
    assert!(!path.exists());
    let db = Db::open(target, 4, true).unwrap();
    assert!(path.exists());
    assert_eq!(db.pool_size(), 4);

    // ...with foreign keys enforced when asked for, writers waiting for locks,
    // and readers and the writer no longer blocking each other.
    assert_eq!(pragma(&db, "foreign_keys"), json!({"foreign_keys": 1}));
    assert_eq!(pragma(&db, "busy_timeout"), json!({"timeout": 5000}));
    assert_eq!(pragma(&db, "journal_mode"), json!({"journal_mode": "wal"}));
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
    assert_eq!(db.pool_size(), 1);
    // Go parity: foreign keys stay off unless `--foreign-keys` is set.
    assert_eq!(pragma(&db, "foreign_keys"), json!({"foreign_keys": 0}));
    assert_eq!(pragma(&db, "busy_timeout"), json!({"timeout": 5000}));
    // WAL needs its sidecar files; an in-memory database keeps its own mode.
    assert_eq!(
        pragma(&db, "journal_mode"),
        json!({"journal_mode": "memory"})
    );
}

/// WAL is persistent: it is what lets pooled readers and the writer run at
/// once. A database this server cannot switch is left exactly as it is.
#[test]
fn wal_is_enabled_only_where_the_server_can_write() {
    let dir = tempfile::tempdir().unwrap();

    // Read-only: the file is not touched, and the server still reads it.
    let path = dir.path().join("plain.db");
    plain_database(&path);
    let db = Db::open(&format!("file:{}?mode=ro", path.display()), 2, false).unwrap();
    assert_eq!(
        pragma(&db, "journal_mode"),
        json!({"journal_mode": "delete"})
    );
    assert_eq!(
        db.query_json(&CompiledQuery::new("select * from t", vec![]))
            .unwrap()
            .0,
        b"[]"
    );
    drop(db);
    assert_eq!(journal_mode(&path), "delete");

    // In-memory by URI: one connection, no WAL to speak of.
    let db = Db::open("file:books?mode=memory&cache=shared", 4, false).unwrap();
    assert_eq!(db.pool_size(), 1);
    assert_eq!(
        pragma(&db, "journal_mode"),
        json!({"journal_mode": "memory"})
    );

    // Shared cache on a file: its table locks do not wait for one another,
    // so the connections cannot run at once. Nothing is switched.
    let shared = dir.path().join("shared.db");
    let target = format!("file:{}?cache=shared", shared.display());
    let db = Db::open(&target, 4, false).unwrap();
    assert_eq!(db.pool_size(), 1);
    assert_eq!(
        pragma(&db, "journal_mode"),
        json!({"journal_mode": "delete"})
    );
    drop(db);
    assert_eq!(journal_mode(&shared), "delete");
}

/// Not being able to switch to WAL is not fatal: the server opens the
/// database on its rollback journal, as it did before WAL was introduced.
#[cfg(unix)]
#[test]
fn a_database_that_cannot_switch_to_wal_still_opens() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plain.db");
    plain_database(&path);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();

    let db = Db::open(path.to_str().unwrap(), 2, false).unwrap();
    assert_eq!(
        pragma(&db, "journal_mode"),
        json!({"journal_mode": "delete"})
    );
    assert_eq!(pragma(&db, "foreign_keys"), json!({"foreign_keys": 0}));
    assert_eq!(
        db.query_json(&CompiledQuery::new("select * from t", vec![]))
            .unwrap()
            .0,
        b"[]"
    );

    // Readers never block one another, so the pool asked for is kept.
    assert_eq!(db.pool_size(), 2);

    // A write is the server's fault to report.
    let err = db.execute_sql("INSERT INTO t VALUES (1)").unwrap_err();
    assert_eq!(err.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(err.message.contains("readonly"), "{}", err.message);
}

/// Nothing could be served from it, so it is refused rather than warned
/// about and then served broken.
#[test]
fn a_file_that_is_not_a_database_is_refused_at_startup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("books.db");
    std::fs::write(&path, b"not a database, whatever the name says").unwrap();
    let err = Db::open(path.to_str().unwrap(), 2, false).unwrap_err();
    assert_eq!(err.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        err.message.contains("file is not a database"),
        "{}",
        err.message
    );
}

#[test]
fn read_only_uris_open_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("books.db");
    let target = path.to_str().unwrap();
    Db::open(target, 1, false).unwrap();

    let db = Db::open(&format!("file:{target}?mode=ro"), 1, false).unwrap();
    let err = db.execute_sql("CREATE TABLE t (x)").unwrap_err();
    assert!(err.message.contains("readonly"), "{}", err.message);

    // A read-only open never creates the file.
    let missing = dir.path().join("missing.db");
    let err = Db::open(&format!("file:{}?mode=ro", missing.display()), 1, false).unwrap_err();
    assert!(!missing.exists());
    assert!(err.message.contains("unable to open"), "{}", err.message);
}

#[test]
fn targets_that_would_not_mean_what_they_say_are_refused() {
    // A go-sqlite3 style DSN is not a file name: SQLite would create an empty
    // database literally called `books.db?_journal_mode=WAL` and serve that.
    let dir = tempfile::tempdir().unwrap();
    let dsn = dir.path().join("books.db?_journal_mode=WAL");
    let err = Db::open(dsn.to_str().unwrap(), 1, false).unwrap_err();
    assert!(
        err.message.contains("file:books.db?mode=ro"),
        "{}",
        err.message
    );
    assert!(!dsn.exists());

    let err = Db::open("", 1, false).unwrap_err();
    assert!(err.message.contains("empty"), "{}", err.message);
}
