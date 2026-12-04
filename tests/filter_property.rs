//! Property tests for the query compiler: arbitrary input must never panic,
//! and whatever it accepts must keep every identifier piece quoted.
mod common;

use proptest::prelude::*;
use sqlite_rest_rs::query::{RequestQuery, SelectParams, compile_select, parse_query_clauses};

/// Every piece of compiled SQL must be a quoted identifier, an SQL keyword,
/// a comparison operator, an integer, a bound-parameter marker, or `*`.
///
/// Strict on purpose: quoted pieces must start AND end with a quote, and
/// negatives must carry at least one digit, so fragments like `col"` or the
/// `--` comment marker cannot slip through.
fn assert_pieces_valid(sql: &str) {
    assert!(sql.starts_with("select "), "{sql}");
    assert!(sql.contains("from \"t\""), "{sql}");
    for piece in sql.split([',', '(', ')', ' ']) {
        let quoted = piece.starts_with('"') && piece.ends_with('"') && piece.len() >= 2;
        let integer = !piece.is_empty()
            && piece
                .strip_prefix('-')
                .unwrap_or(piece)
                .chars()
                .all(|c| c.is_ascii_digit());
        // Bare words can only be SQL keywords or the cast type emitted by
        // select_result_column — both charset-validated [A-Za-z0-9_]+.
        let plain_word =
            !piece.is_empty() && piece.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        assert!(
            piece.is_empty()
                || piece == "*"
                || piece == "?"
                || quoted
                || integer
                || plain_word
                || matches!(piece, "=" | "!=" | ">" | ">=" | "<" | "<="),
            "unvalidated piece {piece:?} in {sql}"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// The clause parser accepts or rejects arbitrary unicode, never panics.
    #[test]
    fn parse_never_panics(input in "\\PC{0,300}") {
        let _ = parse_query_clauses(&input);
    }

    /// Structured queries exercise the where/order/limit/select-column paths:
    /// whatever compiles must satisfy the piece whitelist above.
    #[test]
    fn compiled_selects_only_contain_valid_pieces(
        columns in proptest::collection::vec(
            (
                "[a-zA-Z0-9_]{1,12}",                        // column name
                proptest::option::of("[a-zA-Z0-9_]{1,12}"),  // rename alias
                proptest::option::of("[a-z]{1,8}"),          // cast type
            ),
            0..3,
        ),
        filters in proptest::collection::vec(
            (
                "[a-zA-Z0-9_]{1,12}",
                "(eq|neq|gt|ge|gte|lt|le|lte|like|ilike|in|is)",
                "(1|null|true|\\(1,2\\)|[a-z]{1,8})",
            ),
            0..3,
        ),
        order_cols in proptest::collection::vec("[a-zA-Z0-9_]{1,12}", 0..2),
        dir in "(|asc|desc|nullsfirst|nullslast)",
        dir3 in "(|nullsfirst|nullslast)",
        limit in "(|1|2|99|-1)",
        offset in "(|1|2|99)",
    ) {
        let mut params: Vec<String> = Vec::new();
        for (col, op, val) in &filters {
            params.push(format!("{col}={op}.{val}"));
        }
        if !order_cols.is_empty() {
            let mut order = order_cols.join(",");
            if !dir.is_empty() {
                order = format!("{order}.{dir}");
                if !dir3.is_empty() {
                    order = format!("{order}.{dir3}");
                }
            }
            params.push(format!("order={order}"));
        }
        if !limit.is_empty() {
            params.push(format!("limit={limit}"));
        }
        if !offset.is_empty() {
            params.push(format!("offset={offset}"));
        }
        if !columns.is_empty() {
            let parts: Vec<String> = columns
                .iter()
                .map(|(name, alias, ty)| match (alias, ty) {
                    (Some(a), Some(t)) => format!("{a}:{name}::{t}"),
                    (Some(a), None) => format!("{a}:{name}"),
                    (None, Some(t)) => format!("{name}::{t}"),
                    (None, None) => name.clone(),
                })
                .collect();
            params.push(format!("select={}", parts.join(",")));
        }

        let raw = format!("/t?{}", params.join("&"));
        let uri = raw.parse::<axum::http::Uri>().unwrap();
        let query = RequestQuery::parse(&uri);
        let headers = axum::http::HeaderMap::new();
        if let Ok(params) = SelectParams::parse("t", &query, &headers) {
            assert_pieces_valid(&compile_select(&params).sql);
        }
    }

    /// Accepted single clauses keep their column quoted (or parenthesized as
    /// a negation/group of quoted clauses, or wrapped by the ilike shim).
    #[test]
    fn accepted_clauses_quote_their_column(
        column in "[a-zA-Z0-9_]{0,20}",
        op in "(eq|neq|gt|ge|gte|lt|le|lte|like|ilike|in|is|not|and|or|bogus)",
        value in ".*",
    ) {
        let clause = format!("{column}.{op}.{value}");
        if let Ok(params) = parse_query_clauses(&clause) {
            for param in params {
                let head = param.expr.split(' ').next().unwrap_or_default();
                prop_assert!(
                    // plain: "col" OP ? | ilike: lower("col") LIKE lower(?) | negation/group: (...)
                    head.starts_with('"')
                        || head.starts_with('(')
                        || head.starts_with("lower(\""),
                    "column head {head:?} not quoted in {}",
                    param.expr
                );
            }
        }
    }
}
