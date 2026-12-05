use crate::error::{AppResult, ServerError};
use crate::query::filter::{CompiledParam, parse_filters_from_query};
use crate::query::ident::{quote_ident, validate_ident};
use crate::query::{CompiledQuery, RequestQuery};
use axum::http::HeaderMap;
use rusqlite::types::Value as SqlValue;

#[derive(Debug, Clone, Copy)]
pub struct LimitOffset {
    pub limit: Option<i64>,
    pub offset: i64,
}

/// Rows returned to a GET that names neither `limit` nor `Range`. Without
/// it a single request would pull a whole table into memory, however large;
/// the page is advertised in `Content-Range` so clients can page through.
/// An explicit limit, including a negative "no limit", is honoured as asked.
pub const DEFAULT_PAGE_SIZE: i64 = 1000;

const DEFAULT_PAGE: LimitOffset = LimitOffset {
    limit: Some(DEFAULT_PAGE_SIZE),
    offset: 0,
};

/// Everything a GET needs from its table name, query string and headers,
/// decoded and validated once per request.
#[derive(Debug, Clone)]
pub struct SelectParams {
    table: String,
    columns: Vec<String>,
    filters: Vec<CompiledParam>,
    order: Vec<String>,
    range: LimitOffset,
}

impl SelectParams {
    /// Checked in the order the request is read — table, select list,
    /// filters, order, then range — so a request with several faults always
    /// reports the same one.
    pub fn parse(table: &str, query: &RequestQuery, headers: &HeaderMap) -> AppResult<Self> {
        Ok(Self {
            table: quote_ident(table)?,
            columns: select_columns(query)?,
            filters: parse_filters_from_query(query)?,
            order: order_clauses(query)?,
            range: limit_offset(query, headers)?.unwrap_or(DEFAULT_PAGE),
        })
    }
}

pub fn compile_select(params: &SelectParams) -> CompiledQuery {
    let mut sql = format!("select {} from {}", params.columns.join(", "), params.table);
    let mut bound = Vec::new();

    if !params.filters.is_empty() {
        sql.push_str(" where ");
        sql.push_str(&filter_clause(&params.filters, &mut bound));
    }

    if !params.order.is_empty() {
        sql.push_str(" order by ");
        sql.push_str(&params.order.join(", "));
    }

    match params.range.limit {
        Some(limit) => sql.push_str(&format!(" limit {limit}")),
        // Unbounded range: SQLite treats negative limit as no bound.
        None => sql.push_str(" limit -1"),
    }
    if params.range.offset != 0 {
        sql.push_str(&format!(" offset {}", params.range.offset));
    }

    CompiledQuery::new(sql, bound)
}

/// `select count(1) from <table>` over the same filters. The range does not
/// apply: the count is of every row the filters match.
pub fn compile_exact_count(params: &SelectParams) -> CompiledQuery {
    let mut sql = format!("select count(1) from {}", params.table);
    let mut bound = Vec::new();
    if !params.filters.is_empty() {
        sql.push_str(" where ");
        sql.push_str(&filter_clause(&params.filters, &mut bound));
    }
    CompiledQuery::new(sql, bound)
}

/// `Content-Range` for the page the select returns, in PostgREST's form.
pub fn compile_content_range(params: &SelectParams, total: &str) -> String {
    let lo = params.range;
    let unbound = lo.limit.is_none_or(|limit| limit <= 0);
    if unbound {
        format!("0-*/{total}")
    } else {
        let end = lo
            .offset
            .saturating_add(lo.limit.unwrap_or(0))
            .saturating_sub(1);
        format!("{}-{end}/{total}", lo.offset)
    }
}

/// Which PostgREST `contentRangeH` shape a mutation uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationRangeKind {
    /// PATCH/PUT: `contentRangeH 0 (n-1) total` → `0-(n-1)/*` or `*/*` when n=0.
    Update,
    /// POST/DELETE: `contentRangeH 1 0 total` → always `*/*` (or `*/n` with count).
    InsertOrDelete,
}

/// Mutation `Content-Range`, matching PostgREST's `RangeQuery.contentRangeH`.
pub fn mutation_content_range(
    kind: MutationRangeKind,
    affected: usize,
    count_exact: bool,
) -> String {
    let total: Option<usize> = count_exact.then_some(affected);
    let (lower, upper): (i64, i64) = match kind {
        MutationRangeKind::Update => (0, affected as i64 - 1),
        MutationRangeKind::InsertOrDelete => (1, 0),
    };
    // PostgREST: range is "*" unless total ≠ Just 0 and lower ≤ upper.
    let total_not_zero = total != Some(0);
    let from_in_range = lower <= upper;
    let range = if total_not_zero && from_in_range {
        format!("{lower}-{upper}")
    } else {
        "*".to_string()
    };
    let total_s = match total {
        Some(n) => n.to_string(),
        None => "*".to_string(),
    };
    format!("{range}/{total_s}")
}

/// The filters joined with `and`, collecting their bound values in order.
fn filter_clause(filters: &[CompiledParam], bound: &mut Vec<SqlValue>) -> String {
    let exprs: Vec<&str> = filters
        .iter()
        .map(|filter| {
            bound.extend(filter.values.iter().cloned());
            filter.expr.as_str()
        })
        .collect();
    exprs.join(" and ")
}

fn select_columns(query: &RequestQuery) -> AppResult<Vec<String>> {
    let Some(raw) = query.get("select") else {
        return Ok(vec!["*".to_string()]);
    };
    if raw.is_empty() {
        return Ok(vec!["*".to_string()]);
    }

    let mut out = Vec::new();
    for col in raw.split(',') {
        let col = col.trim();
        if col.is_empty() {
            return Err(ServerError::bad_request("empty column in select list"));
        } else if col == "*" {
            out.push("*".to_string());
        } else {
            out.push(select_result_column(col)?);
        }
    }
    Ok(out)
}

/// Go `getSelectResultColumn`: `new:col::type` -> `cast("col" as TYPE) as "new"`,
/// `new:col` -> `"col" as "new"`, `col::type` -> `cast("col" as TYPE) as "col"`.
/// Unlike Go, every interpolated piece is validated (ident charset for names and
/// the cast type) instead of passed through raw.
fn select_result_column(part: &str) -> AppResult<String> {
    let mut column = part;
    let mut column_type = "";
    if let Some((col, ty)) = part.split_once("::") {
        column = col;
        column_type = ty;
    }

    let mut target = "";
    if let Some((new_name, col)) = column.split_once(':') {
        target = new_name;
        column = col;
    }

    // Go emits raw whitespace here (` s as s_new` is valid SQL); trimming
    // before validation keeps those inputs working through quote_ident.
    let column = quote_ident(column.trim())?;
    let target = target.trim();
    if column_type.is_empty() {
        if target.is_empty() {
            return Ok(column);
        }
        Ok(format!("{column} as {}", quote_ident(target)?))
    } else {
        // Multi-word SQLite types (e.g. "double precision") are allowed; each
        // whitespace-separated token must be a plain identifier.
        let mut ty = String::new();
        for token in column_type.split_whitespace() {
            validate_ident(token)?;
            if !ty.is_empty() {
                ty.push(' ');
            }
            ty.push_str(token);
        }
        let target = if target.is_empty() {
            column.clone()
        } else {
            quote_ident(target)?
        };
        Ok(format!("cast({column} as {ty}) as {target}"))
    }
}

fn order_clauses(query: &RequestQuery) -> AppResult<Vec<String>> {
    let Some(raw) = query.get("order") else {
        return Ok(vec![]);
    };
    if raw.is_empty() {
        return Ok(vec![]);
    }

    let mut out = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(ServerError::bad_request("empty column in order list"));
        }
        let bits: Vec<_> = part.split('.').collect();
        match bits.as_slice() {
            [col] => out.push(quote_ident(col)?),
            [col, dir] => out.push(format!("{} {}", quote_ident(col)?, translate_order(dir)?)),
            [col, dir, nulls] => out.push(format!(
                "{} {} {}",
                quote_ident(col)?,
                translate_order(dir)?,
                translate_nulls(nulls)?
            )),
            _ => {
                return Err(ServerError::bad_request(format!(
                    "invalid order by clause: {part}"
                )));
            }
        }
    }
    Ok(out)
}

/// Direction/nulls keywords are whitelisted: anything else would otherwise be
/// interpolated raw into ORDER BY. An empty slot passes through like Go.
fn translate_order(s: &str) -> AppResult<&'static str> {
    match s.to_ascii_lowercase().as_str() {
        "" => Ok(""),
        "asc" => Ok("asc"),
        "desc" => Ok("desc"),
        "nullsfirst" => Ok("nulls first"),
        "nullslast" => Ok("nulls last"),
        other => Err(ServerError::bad_request(format!(
            "invalid order direction: {other}"
        ))),
    }
}

/// The third slot (`col.dir.nulls`) only takes null-ordering keywords.
fn translate_nulls(s: &str) -> AppResult<&'static str> {
    match s.to_ascii_lowercase().as_str() {
        "" => Ok(""),
        "nullsfirst" => Ok("nulls first"),
        "nullslast" => Ok("nulls last"),
        other => Err(ServerError::bad_request(format!(
            "invalid order nulls modifier: {other}"
        ))),
    }
}

/// The range a GET asked for, or `None` when it named none.
fn limit_offset(query: &RequestQuery, headers: &HeaderMap) -> AppResult<Option<LimitOffset>> {
    // Go's Header.Get returns "" for a missing *or* empty-valued header and
    // treats both as "no range"; fall through to query params either way.
    if let Some(range) = headers
        .get("range")
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
    {
        return limit_offset_from_range(range).map(Some);
    }
    limit_offset_from_query(query)
}

fn limit_offset_from_range(range: &str) -> AppResult<LimitOffset> {
    let mut parts = range.splitn(2, '-');
    let start = parts.next().unwrap_or_default();
    let Some(end) = parts.next() else {
        // Go indexes ps[1] unconditionally and panics on a dash-less Range;
        // we reject instead.
        return Err(ServerError::bad_request("invalid Range header"));
    };
    let offset = parse_int_strconv(start)?;
    if end.is_empty() {
        // No upper bound, per https://www.sqlite.org/lang_select.html#limitoffset
        return Ok(LimitOffset {
            limit: Some(-1),
            offset,
        });
    }
    let to = parse_int_strconv(end)?;
    Ok(LimitOffset {
        limit: Some(to.wrapping_sub(offset).wrapping_add(1)),
        offset,
    })
}

fn limit_offset_from_query(query: &RequestQuery) -> AppResult<Option<LimitOffset>> {
    // Match Go: an absent or empty `limit` disables limit *and* offset.
    let Some(limit_raw) = query.get("limit").filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let limit = parse_int_strconv(limit_raw)?;
    let offset = match query.get("offset") {
        Some(v) if !v.is_empty() => parse_int_strconv(v)?,
        _ => 0,
    };
    Ok(Some(LimitOffset {
        limit: Some(limit),
        offset,
    }))
}

/// Parse an i64; invalid values are a client error (400).
fn parse_int_strconv(s: &str) -> AppResult<i64> {
    match s.parse::<i64>() {
        Ok(v) => Ok(v),
        Err(_) => {
            let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
            let reason = if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                "value out of range"
            } else {
                "invalid syntax"
            };
            Err(ServerError::bad_request(format!(
                "invalid integer \"{s}\": {reason}"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderValue, StatusCode};

    #[test]
    fn mutation_content_range_matches_postgrest() {
        // PATCH/PUT: 0-(n-1)/* when n>0, */* when n=0; /n with count=exact.
        assert_eq!(
            mutation_content_range(MutationRangeKind::Update, 1, false),
            "0-0/*"
        );
        assert_eq!(
            mutation_content_range(MutationRangeKind::Update, 2, false),
            "0-1/*"
        );
        assert_eq!(
            mutation_content_range(MutationRangeKind::Update, 3, false),
            "0-2/*"
        );
        assert_eq!(
            mutation_content_range(MutationRangeKind::Update, 0, false),
            "*/*"
        );
        assert_eq!(
            mutation_content_range(MutationRangeKind::Update, 1, true),
            "0-0/1"
        );
        assert_eq!(
            mutation_content_range(MutationRangeKind::Update, 0, true),
            "*/0"
        );

        // POST/DELETE: always */* (or */n with count).
        assert_eq!(
            mutation_content_range(MutationRangeKind::InsertOrDelete, 1, false),
            "*/*"
        );
        assert_eq!(
            mutation_content_range(MutationRangeKind::InsertOrDelete, 5, false),
            "*/*"
        );
        assert_eq!(
            mutation_content_range(MutationRangeKind::InsertOrDelete, 0, false),
            "*/*"
        );
        assert_eq!(
            mutation_content_range(MutationRangeKind::InsertOrDelete, 1, true),
            "*/1"
        );
        assert_eq!(
            mutation_content_range(MutationRangeKind::InsertOrDelete, 0, true),
            "*/0"
        );
    }

    /// What `GET {uri}` compiles to.
    fn select(uri: &str, headers: &HeaderMap) -> AppResult<CompiledQuery> {
        let uri: axum::http::Uri = uri.parse().unwrap();
        let query = RequestQuery::parse(&uri);
        Ok(compile_select(&SelectParams::parse("t", &query, headers)?))
    }

    fn content_range_of(uri: &str, headers: &HeaderMap, total: &str) -> String {
        let uri: axum::http::Uri = uri.parse().unwrap();
        let query = RequestQuery::parse(&uri);
        let params = SelectParams::parse("t", &query, headers).unwrap();
        compile_content_range(&params, total)
    }

    #[test]
    fn rejects_subquery_in_select() {
        let err = select("/t?select=(select%202)", &HeaderMap::new()).unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert!(err.hint.unwrap().contains("invalid identifier"));
    }

    #[test]
    fn order_direction_is_whitelisted() {
        let err = select("/t?order=id.desc--", &HeaderMap::new()).unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);

        let q = select("/t?order=id.asc.nullsfirst", &HeaderMap::new()).unwrap();
        assert_eq!(
            q.sql,
            "select * from \"t\" order by \"id\" asc nulls first limit 1000"
        );
    }

    #[test]
    fn encoded_and_empty_query_values_match_go() {
        let q = select("/t?select=title%2Cid", &HeaderMap::new()).unwrap();
        assert_eq!(q.sql, "select \"title\", \"id\" from \"t\" limit 1000");

        let q = select("/t?id=", &HeaderMap::new()).unwrap();
        assert_eq!(q.sql, "select * from \"t\" limit 1000");

        let q = select("/t?limit=", &HeaderMap::new()).unwrap();
        assert_eq!(q.sql, "select * from \"t\" limit 1000");

        let q = select("/t?limit=2&offset=", &HeaderMap::new()).unwrap();
        assert_eq!(q.sql, "select * from \"t\" limit 2");
    }

    #[test]
    fn a_get_without_a_range_gets_the_default_page() {
        let headers = HeaderMap::new();

        let q = select("/t", &headers).unwrap();
        assert_eq!(q.sql, "select * from \"t\" limit 1000");
        assert_eq!(content_range_of("/t", &headers, "*"), "0-999/*");

        // An explicit range is honoured exactly as asked, unbounded ones too.
        let q = select("/t?limit=2500000&offset=7", &headers).unwrap();
        assert_eq!(q.sql, "select * from \"t\" limit 2500000 offset 7");
        assert_eq!(
            content_range_of("/t?limit=2500000&offset=7", &headers, "*"),
            "7-2500006/*"
        );

        let q = select("/t?limit=-1", &headers).unwrap();
        assert_eq!(q.sql, "select * from \"t\" limit -1");

        let q = select("/t?limit=0", &headers).unwrap();
        assert_eq!(q.sql, "select * from \"t\" limit 0");

        // Like Go, an offset without a limit is not a range.
        let q = select("/t?offset=5", &headers).unwrap();
        assert_eq!(q.sql, "select * from \"t\" limit 1000");

        let mut headers = HeaderMap::new();
        headers.insert("range", HeaderValue::from_static("5-"));
        let q = select("/t", &headers).unwrap();
        assert_eq!(q.sql, "select * from \"t\" limit -1 offset 5");
    }

    #[test]
    fn filters_and_their_values_stay_in_step() {
        let q = select(
            "/t?select=id&a=eq.1&or=(b.gt.2,c.in.(3,4))&limit=5",
            &HeaderMap::new(),
        )
        .unwrap();
        assert_eq!(
            q.sql,
            "select \"id\" from \"t\" where \"a\" = ? and (\"b\" > ? or \"c\" IN (?, ?)) limit 5"
        );
        assert_eq!(q.params.len(), 4);

        // The count covers the same rows, without the range.
        let uri: axum::http::Uri = "/t?select=id&a=eq.1&or=(b.gt.2,c.in.(3,4))&limit=5"
            .parse()
            .unwrap();
        let query = RequestQuery::parse(&uri);
        let params = SelectParams::parse("t", &query, &HeaderMap::new()).unwrap();
        let count = compile_exact_count(&params);
        assert_eq!(
            count.sql,
            "select count(1) from \"t\" where \"a\" = ? and (\"b\" > ? or \"c\" IN (?, ?))"
        );
        assert_eq!(count.params.len(), 4);
    }

    #[test]
    fn select_rename_and_cast_match_go() {
        let q = select(
            "/t?select=id_str:id::text,s::int,d_text:d",
            &HeaderMap::new(),
        )
        .unwrap();
        assert_eq!(
            q.sql,
            "select cast(\"id\" as text) as \"id_str\", cast(\"s\" as int) as \"s\", \"d\" as \"d_text\" from \"t\" limit 1000"
        );

        for bad in [
            "s::(select%201)",
            "s::text--",
            "x--:id",
            "s::text%20dr%2Fop",
        ] {
            let err = select(&format!("/t?select={bad}"), &HeaderMap::new()).unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST, "{bad}");
        }

        // Multi-word types are allowed (Go parity: `cast(s as double precision)`
        // is valid SQLite); junk keyword pairs merely fail to prepare like Go.
        let q = select("/t?select=s::double%20precision", &HeaderMap::new()).unwrap();
        assert_eq!(
            q.sql,
            "select cast(\"s\" as double precision) as \"s\" from \"t\" limit 1000"
        );

        let q = select("/t?select=s::text%20drop", &HeaderMap::new()).unwrap();
        assert_eq!(
            q.sql,
            "select cast(\"s\" as text drop) as \"s\" from \"t\" limit 1000"
        );
    }

    #[test]
    fn content_range_negative_limit_is_unbound() {
        let headers = HeaderMap::new();
        assert_eq!(content_range_of("/t?limit=-1", &headers, "7"), "0-*/7");
        assert_eq!(content_range_of("/t?limit=2", &headers, "7"), "0-1/7");
    }

    #[test]
    fn content_range_large_offset_no_wrapping() {
        let headers = HeaderMap::new();
        assert_eq!(
            content_range_of("/t?limit=3&offset=9223372036854775806", &headers, "7"),
            "9223372036854775806-9223372036854775806/7"
        );

        let mut headers = HeaderMap::new();
        headers.insert("range", "0-9223372036854775807".parse().unwrap());
        assert_eq!(content_range_of("/t", &headers, "7"), "0-*/7");
    }

    #[test]
    fn invalid_integers_return_400_with_clear_text() {
        for bad in [
            "-",
            "abc",
            "%2B99999999999999999999",
            "99999999999999999999",
        ] {
            let err = select(&format!("/t?limit={bad}"), &HeaderMap::new()).unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST, "{bad}");
            assert!(
                err.hint
                    .as_deref()
                    .is_some_and(|h| h.starts_with("invalid integer \"")),
                "{bad}: {:?}",
                err.hint
            );
        }
    }

    #[test]
    fn empty_parts_are_rejected() {
        let err = select("/t?select=,", &HeaderMap::new()).unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert_eq!(err.hint.unwrap(), "empty column in select list");

        let err = select("/t?order=,", &HeaderMap::new()).unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert_eq!(err.hint.unwrap(), "empty column in order list");

        // `order=id.` still has a trailing empty dir slot; the column is valid
        // so the dir keyword is empty and passes through.
        let q = select("/t?order=id.", &HeaderMap::new()).unwrap();
        assert_eq!(q.sql, "select * from \"t\" order by \"id\"  limit 1000");
    }

    #[test]
    fn param_names_match_exactly() {
        let q = select("/t?LIMIT=abc", &HeaderMap::new()).unwrap();
        assert_eq!(q.sql, "select * from \"t\" limit 1000");

        // `limit=%` — the `%` is not a valid integer, so it is a 400.
        let err = select("/t?limit=%", &HeaderMap::new()).unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);

        // `select=%` — `%` is not a valid identifier, so it is a 400.
        let err = select("/t?select=%", &HeaderMap::new()).unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn empty_range_header_falls_through_to_query_params() {
        let mut headers = HeaderMap::new();
        headers.insert("range", HeaderValue::from_static(""));
        let q = select("/t?limit=2", &headers).unwrap();
        assert_eq!(q.sql, "select * from \"t\" limit 2");
    }

    #[test]
    fn faults_are_reported_in_reading_order() {
        // Table, then select list, then filters, then order, then range:
        // whichever comes first is the one reported.
        let cases = [
            ("/t?select=%25&order=1x&limit=abc", "invalid identifier: %"),
            ("/t?order=1x&limit=abc", "invalid identifier: 1x"),
            ("/t?limit=abc", "invalid integer \"abc\": invalid syntax"),
        ];
        for (uri, hint) in cases {
            let err = select(uri, &HeaderMap::new()).unwrap_err();
            assert_eq!(err.hint.as_deref(), Some(hint), "{uri}");
        }

        // The table name comes first of all.
        let query = RequestQuery::parse(&"/-t?limit=abc".parse().unwrap());
        let err = SelectParams::parse("-t", &query, &HeaderMap::new()).unwrap_err();
        assert_eq!(err.hint.as_deref(), Some("invalid identifier: -t"));
    }
}
