mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::*;
use sqlite_rest_rs::query::DEFAULT_PAGE_SIZE;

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
    let env = make_env(&["test"], "CREATE TABLE test (id INTEGER);");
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
        send(env.app(), get("/test?select=id&id=neq.1&s=like.c", &auth))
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
    assert_eq!(rows, serde_json::json!([{"id": 4}, {"id": 5}, {"id": 6}]));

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

#[tokio::test]
async fn select_ilike_is_case_insensitive() {
    let env = test_table_env();
    // lower() emulation: uppercase pattern matches lowercase data.
    let resp = send(env.app(), get("/test?select=id&s=ilike.A", &env.bearer())).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp.into_body()).await;
    assert_eq!(body, serde_json::json!([{"id": 1}]));
}

#[tokio::test]
async fn prefer_header_mixed_and_unknown_keys() {
    let env = test_table_env();
    let auth = env.bearer();
    let req = |prefer: &str| {
        Request::builder()
            .uri("/test?select=id&order=id.asc&limit=2")
            .header("Authorization", &auth)
            .header("Prefer", prefer)
            .body(Body::empty())
            .unwrap()
    };

    // Mixed preferences parse; unknown keys are ignored (Go parity).
    let resp = send(
        env.app(),
        req("count=exact, unknown=whatever, return=minimal"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);

    let resp = send(env.app(), req("unknown=whatever")).await;
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn prefer_strict_values_match_go() {
    let env = test_table_env();
    let auth = env.bearer();
    let req = |prefer: &str| {
        Request::builder()
            .uri("/test")
            .header("Authorization", &auth)
            .header("Prefer", prefer)
            .body(Body::empty())
            .unwrap()
    };

    let resp = send(env.app(), req("count=PLANNED")).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp.into_body()).await;
    // Go's hint keeps the raw value casing.
    assert_eq!(body["hint"], "unsupported count preference: PLANNED");

    // Go has no `return=` handling at all: unknown values are ignored, not 400.
    let resp = send(env.app(), req("return=bogus")).await;
    assert_eq!(resp.status(), StatusCode::OK);

    // An invalid query wins when both query and Prefer are bad.
    let resp = send(
        env.app(),
        Request::builder()
            .uri("/test?limit=abc")
            .header("Authorization", &auth)
            .header("Prefer", "count=planned")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp.into_body()).await;
    assert_eq!(body["hint"], "invalid integer \"abc\": invalid syntax");
}

#[tokio::test]
async fn select_multi_word_cast_and_spaced_rename() {
    let env = test_table_env();

    // Multi-word SQLite type: cast(v as double precision) on the row with v=1.
    let resp = send(
        env.app(),
        get(
            "/test?select=v_big:v::double%20precision&v=eq.1",
            &env.bearer(),
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp.into_body()).await;
    assert_eq!(body, serde_json::json!([{"v_big": 1.0}]));

    // A space after the colon: Go emits valid SQL for `s_new: s`.
    let resp = send(
        env.app(),
        get("/test?select=s_new:%20s&id=eq.1", &env.bearer()),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp.into_body()).await;
    assert_eq!(body, serde_json::json!([{"s_new": "a"}]));
}

#[tokio::test]
async fn uppercase_and_key_is_not_a_logical_operator() {
    let env = test_table_env();
    // Go's and/or key match is case-sensitive: AND.(...) is parsed as a column
    // clause and fails with the unsupported-operator error.
    let resp = send(env.app(), get("/test?AND=(id.eq.1)", &env.bearer())).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp.into_body()).await;
    assert_eq!(body["message"], "Unsupported Operator");
}

#[tokio::test]
async fn select_with_adapting_columns() {
    let env = make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER, s TEXT, d TEXT);
         INSERT INTO test (id, s, d) VALUES (1, '1', 'a'), (2, '2', 'a'), (3, '3', 'a');",
    );
    let resp = send(
        env.app(),
        get(
            "/test?select=id_str:id::text,s::int,d_text:d&order=id.asc",
            &env.bearer(),
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp.into_body()).await;
    assert_eq!(
        body,
        serde_json::json!([
            {"id_str": "1", "s": 1, "d_text": "a"},
            {"id_str": "2", "s": 2, "d_text": "a"},
            {"id_str": "3", "s": 3, "d_text": "a"},
        ])
    );
}

async fn bad_request_hint(env: &TestEnv, uri: &str) -> String {
    let resp = send(env.app(), get(uri, &env.bearer())).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{uri}");
    let body = body_json(resp.into_body()).await;
    body["hint"].as_str().expect("hint present").to_string()
}

#[tokio::test]
async fn select_subquery_is_rejected() {
    let env = test_table_env();
    let hint = bad_request_hint(
        &env,
        "/test?select=(select/**/group_concat(id)from/**/test)",
    )
    .await;
    assert!(hint.contains("invalid identifier"), "{hint}");
}

#[tokio::test]
async fn select_columns_must_be_plain_identifiers() {
    let env = test_table_env();
    for bad in ["title--", "1abc", "s(drop", "test(id)", "*/*"] {
        let hint = bad_request_hint(&env, &format!("/test?select={bad}")).await;
        assert!(hint.contains("invalid identifier"), "select={bad}: {hint}");
    }

    let ok = send(
        env.app(),
        get("/test?select=id,s&order=id.asc", &env.bearer()),
    )
    .await;
    assert_eq!(ok.status(), StatusCode::OK);
}

#[tokio::test]
async fn order_direction_and_nulls_are_whitelisted() {
    let env = test_table_env();
    let auth = env.bearer();

    let ok = send(
        env.app(),
        get("/test?select=id&order=id.desc.nullsfirst", &auth),
    )
    .await;
    assert_eq!(ok.status(), StatusCode::OK);
    let body = body_json(ok.into_body()).await;
    assert_eq!(body, serde_json::json!([{"id": 3}, {"id": 2}, {"id": 1}]));

    for bad in [
        "id.FOO",
        "id.desc--",
        "id.desc(drop",
        "id.asc.bogus",
        "id.asc.desc",
    ] {
        let hint = bad_request_hint(&env, &format!("/test?order={bad}")).await;
        assert!(
            hint.contains("invalid order direction") || hint.contains("invalid order nulls"),
            "order={bad}: {hint}"
        );
    }
}

#[tokio::test]
async fn query_params_are_url_decoded() {
    let env = test_table_env();
    let auth = env.bearer();

    let resp = send(env.app(), get("/test?select=s%2Cid&order=id.asc", &auth)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp.into_body()).await;
    assert_eq!(
        body,
        serde_json::json!([
            {"s": "a", "id": 1},
            {"s": "b", "id": 2},
            {"s": "c", "id": 3},
        ])
    );
}

#[tokio::test]
async fn empty_query_param_values_are_ignored() {
    let env = test_table_env();
    let auth = env.bearer();

    let all = body_json(
        send(env.app(), get("/test?select=id&id=", &auth))
            .await
            .into_body(),
    )
    .await;
    assert_eq!(all, serde_json::json!([{"id": 1}, {"id": 2}, {"id": 3}]));

    let all = body_json(
        send(env.app(), get("/test?select=id&s=", &auth))
            .await
            .into_body(),
    )
    .await;
    assert_eq!(all, serde_json::json!([{"id": 1}, {"id": 2}, {"id": 3}]));

    let limited = body_json(
        send(env.app(), get("/test?select=id&order=id.asc&limit=", &auth))
            .await
            .into_body(),
    )
    .await;
    assert_eq!(
        limited,
        serde_json::json!([{"id": 1}, {"id": 2}, {"id": 3}])
    );

    let two = body_json(
        send(
            env.app(),
            get("/test?select=id&order=id.asc&limit=2&offset=", &auth),
        )
        .await
        .into_body(),
    )
    .await;
    assert_eq!(two, serde_json::json!([{"id": 1}, {"id": 2}]));
}

#[tokio::test]
async fn invalid_limit_offset_range_return_400() {
    let env = test_table_env();
    let auth = env.bearer();

    let resp = send(env.app(), get("/test?limit=abc", &auth)).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp.into_body()).await;
    assert_eq!(body["hint"], "invalid integer \"abc\": invalid syntax");
    assert!(body.get("message").is_some());

    let resp = send(env.app(), get("/test?limit=1&offset=xyz", &auth)).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let ranged = |range: &str| {
        Request::builder()
            .uri("/test")
            .header("Authorization", &auth)
            .header("Range", range)
            .body(Body::empty())
            .unwrap()
    };
    let resp = send(env.app(), ranged("x-5")).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp.into_body()).await;
    assert_eq!(body["hint"], "invalid integer \"x\": invalid syntax");

    // A dash-less Range header is a client error, not a server panic.
    let resp = send(env.app(), ranged("5")).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn negative_limit_content_range_is_unbound() {
    let env = make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER); INSERT INTO test (id) VALUES (1),(2),(3);",
    );
    let auth = env.bearer();

    let resp = send(
        env.app(),
        Request::builder()
            .uri("/test?limit=-1")
            .header("Authorization", &auth)
            .header("Prefer", "count=exact")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(resp.headers().get("Content-Range").unwrap(), "0-*/3");
}

#[tokio::test]
async fn blob_columns_serialize_as_base64() {
    let env = make_env(
        &["blobs"],
        "CREATE TABLE blobs (id INTEGER PRIMARY KEY, data BLOB);
         INSERT INTO blobs (id, data) VALUES (1, X'DEADBEEF'), (2, NULL), (3, X'61');",
    );
    let resp = send(
        env.app(),
        get("/blobs?select=id,data&order=id.asc", &env.bearer()),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp.into_body()).await;
    assert_eq!(
        body,
        serde_json::json!([
            {"id": 1, "data": "3q2+7w=="},
            {"id": 2, "data": null},
            {"id": 3, "data": "YQ=="},
        ])
    );
}

#[tokio::test]
async fn go_edge_case_semantics() {
    let env = test_table_env();
    let auth = env.bearer();

    // Empty-but-present select/order values mean "no preference" (Go 200).
    for uri in ["/test?select=", "/test?order="] {
        let resp = send(env.app(), get(uri, &auth)).await;
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
    }

    // Empty parts are rejected as client errors (400).
    for uri in [
        "/test?select=,",
        "/test?select=%20",
        "/test?select=id,,s",
        "/test?order=,",
    ] {
        let resp = send(env.app(), get(uri, &auth)).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{uri}");
    }

    // An empty direction slot compiles to plain column ordering (Go 200).
    let resp = send(env.app(), get("/test?select=id&order=id.", &auth)).await;
    assert_eq!(resp.status(), StatusCode::OK);

    // Go's Query().Get matches names exactly: uppercase params are ignored.
    let all = body_json(
        send(env.app(), get("/test?select=id&LIMIT=abc", &auth))
            .await
            .into_body(),
    )
    .await;
    assert_eq!(all, serde_json::json!([{"id": 1}, {"id": 2}, {"id": 3}]));

    // `limit=%` is not a valid integer, so it is rejected as a 400 (the
    // `form_urlencoded` crate passes `%` through rather than dropping it).
    let resp = send(env.app(), get("/test?select=id&limit=%", &auth)).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // `;` is no longer a pair separator (the `form_urlencoded` crate follows
    // the URL-encoded spec), so `x=a;b` is one pair and is rejected as a bad
    // filter clause.
    let resp = send(env.app(), get("/test?select=id&id=eq.1&x=a;b", &auth)).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn invalid_integer_limit_returns_400() {
    let env = test_table_env();
    let auth = env.bearer();

    let resp = send(env.app(), get("/test?limit=-", &auth)).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp.into_body()).await;
    assert_eq!(body["hint"], "invalid integer \"-\": invalid syntax");

    let resp = send(env.app(), get("/test?limit=%2B99999999999999999999", &auth)).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp.into_body()).await;
    assert_eq!(
        body["hint"],
        "invalid integer \"+99999999999999999999\": value out of range"
    );
}

#[tokio::test]
async fn range_and_content_range_wrap_like_go() {
    let env = make_env(
        &["test"],
        "CREATE TABLE test (id INTEGER); INSERT INTO test (id) VALUES (1),(2),(3);",
    );
    let auth = env.bearer();
    let req = |range: &str, uri: &str| {
        Request::builder()
            .uri(uri)
            .header("Authorization", &auth)
            .header("Range", range)
            .body(Body::empty())
            .unwrap()
    };

    // limit wraps to i64::MIN -> negative limit -> unbounded rows.
    let resp = send(
        env.app(),
        req("0-9223372036854775807", "/test?order=id.asc"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers().get("Content-Range").unwrap(), "0-*/*");
    let rows = body_json(resp.into_body()).await;
    assert_eq!(rows, serde_json::json!([{"id": 1}, {"id": 2}, {"id": 3}]));

    // Content-Range end wraps like Go's int64 arithmetic.
    let resp = send(
        env.app(),
        Request::builder()
            .uri("/test?order=id.asc")
            .header("Authorization", &auth)
            .header("Range", "9223372036854775806-9223372036854775807")
            .header("Prefer", "count=exact")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        resp.headers().get("Content-Range").unwrap(),
        "9223372036854775806-9223372036854775806/3"
    );
}

#[tokio::test]
async fn empty_range_header_falls_through_to_query_params() {
    let env = test_table_env();
    let resp = send(
        env.app(),
        Request::builder()
            .uri("/test?select=id&order=id.asc&limit=2")
            .header("Authorization", env.bearer())
            .header("Range", "")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let rows = body_json(resp.into_body()).await;
    assert_eq!(rows, serde_json::json!([{"id": 1}, {"id": 2}]));
}

#[tokio::test]
async fn malformed_json_payload_is_unsupported_media_type() {
    let env = books_env(&["books"]);
    let auth = env.bearer();
    let patch = |body: &str| {
        Request::builder()
            .method("PATCH")
            .uri("/books?id=eq.1")
            .header("Authorization", &auth)
            .header("Content-Type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };

    for body in ["{not json", "[1,2]", "", "5"] {
        let resp = send(env.app(), patch(body)).await;
        assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE, "{body}");
    }
}

/// A GET that names no `limit`/`Range` returns one page rather than the
/// whole table, and says so in `Content-Range`. Explicit ranges — including
/// the ones that mean "everything" — are honoured exactly as asked.
#[tokio::test]
async fn a_get_without_a_range_returns_one_default_page() {
    let inserts: String = (1..=1005)
        .map(|i| format!("INSERT INTO test (id) VALUES ({i});"))
        .collect();
    let env = make_env(
        &["test"],
        &format!("CREATE TABLE test (id INTEGER PRIMARY KEY); {inserts}"),
    );
    let auth = env.bearer();
    let ids = |resp: axum::response::Response| async move {
        body_json(resp.into_body())
            .await
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_i64().unwrap())
            .collect::<Vec<_>>()
    };

    let resp = send(env.app(), get("/test?order=id", &auth)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers().get("Content-Range").unwrap(), "0-999/*");
    assert_eq!(resp.headers().get("Range-Unit").unwrap(), "items");
    let page = ids(resp).await;
    assert_eq!(page.len(), usize::try_from(DEFAULT_PAGE_SIZE).unwrap());
    assert_eq!((page[0], *page.last().unwrap()), (1, 1000));

    // The rest of the table is one explicit page away.
    let resp = send(
        env.app(),
        get("/test?order=id&limit=1000&offset=1000", &auth),
    )
    .await;
    assert_eq!(resp.headers().get("Content-Range").unwrap(), "1000-1999/*");
    assert_eq!(ids(resp).await, [1001, 1002, 1003, 1004, 1005]);

    // An exact count covers the whole table, not the page.
    let resp = send(
        env.app(),
        Request::builder()
            .uri("/test?order=id")
            .header("Authorization", &auth)
            .header("Prefer", "count=exact")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(resp.headers().get("Content-Range").unwrap(), "0-999/1005");

    for (uri, range, count) in [
        ("/test?order=id&limit=5", "0-4/*", 5),
        ("/test?order=id&limit=2000", "0-1999/*", 1005),
        ("/test?order=id&limit=-1", "0-*/*", 1005),
        ("/test?order=id&id=gt.1000", "0-999/*", 5),
    ] {
        let resp = send(env.app(), get(uri, &auth)).await;
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        assert_eq!(resp.headers().get("Content-Range").unwrap(), range, "{uri}");
        assert_eq!(ids(resp).await.len(), count, "{uri}");
    }
}
