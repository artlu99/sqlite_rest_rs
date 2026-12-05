mod common;

use axum::http::StatusCode;
use common::*;

#[tokio::test]
async fn insert_single_and_multi_row() {
    let env = make_env(&["test"], "CREATE TABLE test (id INTEGER);");
    let auth = env.bearer();

    let one = send(env.app(), json_req("POST", "/test", &auth, r#"{"id":1}"#)).await;
    assert_eq!(one.status(), StatusCode::CREATED);
    assert!(one.headers().get("content-type").is_none());
    assert_eq!(one.headers().get("Content-Range").unwrap(), "*/*");
    assert!(body_bytes(one.into_body()).await.is_empty());

    let many = send(
        env.app(),
        json_req("POST", "/test", &auth, r#"[{"id":2},{"id":3}]"#),
    )
    .await;
    assert_eq!(many.status(), StatusCode::CREATED);

    let rows = body_json(
        send(env.app(), get("/test?select=id&order=id.asc", &auth))
            .await
            .into_body(),
    )
    .await;
    assert_eq!(rows, serde_json::json!([{"id": 1}, {"id": 2}, {"id": 3}]));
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
    assert_eq!(
        resp.headers().get("Preference-Applied").unwrap(),
        "return=representation"
    );
    assert_eq!(resp.headers().get("Content-Range").unwrap(), "*/*");
    let body = body_json(resp.into_body()).await;
    assert_eq!(body, serde_json::json!([{"id": 1, "s": "a"}]));
}

#[tokio::test]
async fn insert_count_exact_sets_content_range_total() {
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
            "return=representation, count=exact",
            r#"{"id":1,"s":"a"}"#,
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    assert_eq!(resp.headers().get("Content-Range").unwrap(), "*/1");
    assert_eq!(
        resp.headers().get("Preference-Applied").unwrap(),
        "return=representation, count=exact"
    );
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

async fn hint_of(resp: axum::response::Response<axum::body::Body>) -> String {
    let body = body_json(resp.into_body()).await;
    body["hint"].as_str().expect("hint present").to_string()
}

#[tokio::test]
async fn empty_payloads_report_no_columns_to_insert() {
    let env = make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER PRIMARY KEY, s TEXT);",
    );
    let auth = env.bearer();

    let resp = send(env.app(), json_req("POST", "/test", &auth, "[]")).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(hint_of(resp).await, "no columns to insert");

    let resp = send(env.app(), json_req("POST", "/test", &auth, "[{}]")).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(hint_of(resp).await, "no columns to insert");

    let resp = send(env.app(), json_req("PATCH", "/test", &auth, "[]")).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(hint_of(resp).await, "no columns to insert");

    // Go checks columns before row count: `[{},{}]` is "no columns", not "too many".
    let resp = send(env.app(), json_req("PATCH", "/test", &auth, r#"[{},{}]"#)).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(hint_of(resp).await, "no columns to insert");
}

#[tokio::test]
async fn multi_row_patch_is_rejected() {
    let env = make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER PRIMARY KEY, s TEXT);",
    );
    let resp = send(
        env.app(),
        json_req(
            "PATCH",
            "/test?id=eq.1",
            &env.bearer(),
            r#"[{"s":"a"},{"s":"b"}]"#,
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(hint_of(resp).await, "too many data to update");
}

#[tokio::test]
async fn on_conflict_param_is_url_decoded() {
    let env = make_env(
        &["test"],
        r#"
        CREATE TABLE test (id INTEGER, s TEXT);
        CREATE UNIQUE INDEX test_id ON test (id);
        INSERT INTO test (id, s) VALUES (1, 'a');
        "#,
    );
    let auth = env.bearer();

    // %69d decodes to "id".
    let upsert = send(
        env.app(),
        json_req_prefer(
            "POST",
            "/test?on_conflict=%69d",
            &auth,
            "resolution=merge-duplicates",
            r#"[{"id":1,"s":"merged"}]"#,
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
    assert_eq!(rows, serde_json::json!([{"id": 1, "s": "merged"}]));
}

#[tokio::test]
async fn on_conflict_columns_must_be_identifiers() {
    let env = make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER PRIMARY KEY, s TEXT);",
    );
    let resp = send(
        env.app(),
        json_req_prefer(
            "POST",
            "/test?on_conflict=id--",
            &env.bearer(),
            "resolution=merge-duplicates",
            r#"{"id":1,"s":"a"}"#,
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(hint_of(resp).await, "invalid identifier: id--");
}

#[tokio::test]
async fn on_conflict_empty_value_means_no_clause() {
    let env = make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER PRIMARY KEY, s TEXT);",
    );
    let resp = send(
        env.app(),
        json_req_prefer(
            "POST",
            "/test?on_conflict=",
            &env.bearer(),
            "resolution=ignore-duplicates",
            r#"{"id":1,"s":"a"}"#,
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn on_conflict_empty_parts_fail_like_go() {
    let env = make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER PRIMARY KEY, s TEXT);",
    );
    let resp = send(
        env.app(),
        json_req_prefer(
            "POST",
            "/test?on_conflict=id,,s",
            &env.bearer(),
            "resolution=ignore-duplicates",
            r#"{"id":1,"s":"a"}"#,
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp.into_body()).await;
    assert!(body["hint"].as_str().unwrap().contains("empty column"));
}

/// Go: `null` unmarshals into a nil map -> empty payload -> "no columns to insert".
#[tokio::test]
async fn null_json_body_maps_to_no_columns() {
    let env = make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER PRIMARY KEY, s TEXT);",
    );
    for method in ["POST", "PATCH"] {
        let resp = send(env.app(), json_req(method, "/test", &env.bearer(), "null")).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{method}");
        let body = body_json(resp.into_body()).await;
        assert_eq!(body["hint"], "no columns to insert", "{method}");
    }
}

/// Go integration_insert_test.go NoTable: insert against a missing table is a
/// plain 500 with SQLite's message.
#[tokio::test]
async fn insert_no_table_surfaces_sqlite_error() {
    let env = make_env(&["test"], "");
    let resp = send(
        env.app(),
        json_req("POST", "/test", &env.bearer(), r#"{"id":1}"#),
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

#[tokio::test]
async fn invalid_resolution_preference_is_400_on_post() {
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
            "resolution=bogus",
            r#"{"id":1}"#,
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp.into_body()).await;
    assert_eq!(body["hint"], "unsupported resolution preference: bogus");
}

/// Constraint violations surface SQLite's message as a 400.
#[tokio::test]
async fn constraint_violation_surfaces_sqlite_error() {
    let env = make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER PRIMARY KEY, s TEXT);
         INSERT INTO test (id, s) VALUES (1, 'a');",
    );
    let resp = send(
        env.app(),
        json_req("POST", "/test", &env.bearer(), r#"{"id":1,"s":"dup"}"#),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp.into_body()).await;
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("UNIQUE constraint failed: test.id"),
        "{}",
        body["message"]
    );
}
