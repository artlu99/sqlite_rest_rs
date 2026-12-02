use crate::error::{AppResult, ServerError};
use crate::query::CompiledQuery;
use crate::query::filter::{decode_query_pairs, parse_filters_from_query};
use crate::query::ident::{quote_ident, validate_ident};
use axum::http::{HeaderMap, Uri};

#[derive(Debug, Clone, Copy)]
pub struct LimitOffset {
    pub limit: Option<i64>,
    pub offset: i64,
}

pub fn compile_select(table: &str, uri: &Uri, headers: &HeaderMap) -> AppResult<CompiledQuery> {
    let table = quote_ident(table)?;
    let columns = select_columns(uri)?;
    let mut sql = format!("select {} from {table}", columns.join(", "));
    let mut params = Vec::new();

    let filters = parse_filters_from_query(uri)?;
    if !filters.is_empty() {
        let mut exprs = Vec::new();
        for f in filters {
            exprs.push(f.expr);
            params.extend(f.values);
        }
        sql.push_str(" where ");
        sql.push_str(&exprs.join(" and "));
    }

    let order = order_clauses(uri)?;
    if !order.is_empty() {
        sql.push_str(" order by ");
        sql.push_str(&order.join(", "));
    }

    if let Some(lo) = limit_offset(uri, headers)? {
        match lo.limit {
            Some(limit) => sql.push_str(&format!(" limit {limit}")),
            // Unbounded range: SQLite treats negative limit as no bound.
            None => sql.push_str(" limit -1"),
        }
        if lo.offset != 0 {
            sql.push_str(&format!(" offset {}", lo.offset));
        }
    }

    Ok(CompiledQuery::new(sql, params))
}

pub fn compile_exact_count(table: &str, uri: &Uri) -> AppResult<CompiledQuery> {
    let table = quote_ident(table)?;
    let mut sql = format!("select count(1) from {table}");
    let mut params = Vec::new();
    let filters = parse_filters_from_query(uri)?;
    if !filters.is_empty() {
        let mut exprs = Vec::new();
        for f in filters {
            exprs.push(f.expr);
            params.extend(f.values);
        }
        sql.push_str(" where ");
        sql.push_str(&exprs.join(" and "));
    }
    Ok(CompiledQuery::new(sql, params))
}

pub fn compile_content_range(uri: &Uri, headers: &HeaderMap, total: &str) -> Option<String> {
    let lo = limit_offset(uri, headers).ok().flatten()?;
    // Go treats a negative limit as an unbound range.
    let unbound = lo.limit.is_none_or(|limit| limit < 0);
    if unbound {
        Some(format!("{}-/{total}", lo.offset))
    } else {
        // Go int64 arithmetic wraps silently; wrapping keeps release and debug
        // builds byte-identical to Go's Content-Range.
        Some(format!(
            "{}-{}/{total}",
            lo.offset,
            lo.offset
                .wrapping_add(lo.limit.unwrap_or(0))
                .wrapping_sub(1)
        ))
    }
}

fn select_columns(uri: &Uri) -> AppResult<Vec<String>> {
    let Some(raw) = query_param(uri, "select") else {
        return Ok(vec!["*".to_string()]);
    };
    if raw.is_empty() {
        return Ok(vec!["*".to_string()]);
    }

    // Empty parts pass through verbatim like Go: the resulting SQL fails to
    // prepare and surfaces SQLite's syntax error as a 500.
    let mut out = Vec::new();
    for col in raw.split(',') {
        let col = col.trim();
        if col.is_empty() {
            out.push(String::new());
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

fn order_clauses(uri: &Uri) -> AppResult<Vec<String>> {
    let Some(raw) = query_param(uri, "order") else {
        return Ok(vec![]);
    };
    if raw.is_empty() {
        return Ok(vec![]);
    }

    let mut out = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        let bits: Vec<_> = part.split('.').collect();
        match bits.as_slice() {
            [col] => out.push(quote_or_empty(col)?),
            [col, dir] => out.push(format!(
                "{} {}",
                quote_or_empty(col)?,
                translate_order(dir)?
            )),
            [col, dir, nulls] => out.push(format!(
                "{} {} {}",
                quote_or_empty(col)?,
                translate_order(dir)?,
                translate_nulls(nulls)?
            )),
            // Go surfaces this as a plain error -> 500.
            _ => {
                return Err(ServerError::internal(format!(
                    "invalid order by clause: {part}"
                )));
            }
        }
    }
    Ok(out)
}

fn quote_or_empty(col: &str) -> AppResult<String> {
    if col.is_empty() {
        Ok(String::new())
    } else {
        quote_ident(col)
    }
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

fn limit_offset(uri: &Uri, headers: &HeaderMap) -> AppResult<Option<LimitOffset>> {
    // Go's Header.Get returns "" for a missing *or* empty-valued header and
    // treats both as "no range"; fall through to query params either way.
    if let Some(range) = headers
        .get("range")
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
    {
        return limit_offset_from_range(range);
    }
    limit_offset_from_query(uri)
}

fn limit_offset_from_range(range: &str) -> AppResult<Option<LimitOffset>> {
    let mut parts = range.splitn(2, '-');
    let start = parts.next().unwrap_or_default();
    let Some(end) = parts.next() else {
        // Go indexes ps[1] unconditionally and panics on a dash-less Range;
        // we reject instead.
        return Err(ServerError::internal("invalid Range header"));
    };
    let offset = parse_int_strconv(start)?;
    if end.is_empty() {
        // No upper bound, per https://www.sqlite.org/lang_select.html#limitoffset
        return Ok(Some(LimitOffset {
            limit: Some(-1),
            offset,
        }));
    }
    let to = parse_int_strconv(end)?;
    Ok(Some(LimitOffset {
        limit: Some(to.wrapping_sub(offset).wrapping_add(1)),
        offset,
    }))
}

fn limit_offset_from_query(uri: &Uri) -> AppResult<Option<LimitOffset>> {
    // Match Go: an absent or empty `limit` disables limit *and* offset.
    let Some(limit_raw) = query_param(uri, "limit").filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let limit = parse_int_strconv(&limit_raw)?;
    let offset = match query_param(uri, "offset") {
        Some(v) if !v.is_empty() => parse_int_strconv(&v)?,
        _ => 0,
    };
    Ok(Some(LimitOffset {
        limit: Some(limit),
        offset,
    }))
}

/// Parse an i64 with Go strconv-style error text; plain errors map to 500.
fn parse_int_strconv(s: &str) -> AppResult<i64> {
    match s.parse::<i64>() {
        Ok(v) => Ok(v),
        Err(_) => {
            // Go reports "value out of range" for +/- all-digit overflow and
            // "invalid syntax" otherwise (strconv.ParseInt accepts a sign).
            let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
            let reason = if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                "value out of range"
            } else {
                "invalid syntax"
            };
            Err(ServerError::internal(format!(
                "strconv.ParseInt: parsing \"{s}\": {reason}"
            )))
        }
    }
}

// Go's URL.Query().Get/Has match parameter names exactly.
fn query_param(uri: &Uri, name: &str) -> Option<String> {
    let query = uri.query()?;
    decode_query_pairs(query)
        .into_iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn rejects_subquery_in_select() {
        let uri: Uri = "/t?select=(select%202)".parse().unwrap();
        let err = compile_select("t", &uri, &HeaderMap::new()).unwrap_err();
        assert_eq!(err.status, axum::http::StatusCode::BAD_REQUEST);
        assert!(err.hint.unwrap().contains("invalid identifier"));
    }

    #[test]
    fn order_direction_is_whitelisted() {
        let uri: Uri = "/t?order=id.desc--".parse().unwrap();
        let err = compile_select("t", &uri, &HeaderMap::new()).unwrap_err();
        assert_eq!(err.status, axum::http::StatusCode::BAD_REQUEST);

        let uri: Uri = "/t?order=id.asc.nullsfirst".parse().unwrap();
        let q = compile_select("t", &uri, &HeaderMap::new()).unwrap();
        assert_eq!(q.sql, "select * from \"t\" order by \"id\" asc nulls first");
    }

    #[test]
    fn encoded_and_empty_query_values_match_go() {
        let uri: Uri = "/t?select=title%2Cid".parse().unwrap();
        let q = compile_select("t", &uri, &HeaderMap::new()).unwrap();
        assert_eq!(q.sql, "select \"title\", \"id\" from \"t\"");

        let uri: Uri = "/t?id=".parse().unwrap();
        let q = compile_select("t", &uri, &HeaderMap::new()).unwrap();
        assert_eq!(q.sql, "select * from \"t\"");

        let uri: Uri = "/t?limit=".parse().unwrap();
        let q = compile_select("t", &uri, &HeaderMap::new()).unwrap();
        assert_eq!(q.sql, "select * from \"t\"");

        let uri: Uri = "/t?limit=2&offset=".parse().unwrap();
        let q = compile_select("t", &uri, &HeaderMap::new()).unwrap();
        assert_eq!(q.sql, "select * from \"t\" limit 2");
    }

    #[test]
    fn invalid_integers_use_strconv_text_and_500() {
        let uri: Uri = "/t?limit=abc".parse().unwrap();
        let err = compile_select("t", &uri, &HeaderMap::new()).unwrap_err();
        assert_eq!(err.status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            err.message,
            "strconv.ParseInt: parsing \"abc\": invalid syntax"
        );

        let uri: Uri = "/t?limit=99999999999999999999".parse().unwrap();
        let err = compile_select("t", &uri, &HeaderMap::new()).unwrap_err();
        assert_eq!(
            err.message,
            "strconv.ParseInt: parsing \"99999999999999999999\": value out of range"
        );
    }

    #[test]
    fn select_rename_and_cast_match_go() {
        let uri: Uri = "/t?select=id_str:id::text,s::int,d_text:d".parse().unwrap();
        let q = compile_select("t", &uri, &HeaderMap::new()).unwrap();
        assert_eq!(
            q.sql,
            "select cast(\"id\" as text) as \"id_str\", cast(\"s\" as int) as \"s\", \"d\" as \"d_text\" from \"t\""
        );

        for bad in [
            "s::(select%201)",
            "s::text--",
            "x--:id",
            "s::text%20dr%2Fop",
        ] {
            let uri: Uri = format!("/t?select={bad}").parse().unwrap();
            let err = compile_select("t", &uri, &HeaderMap::new()).unwrap_err();
            assert_eq!(err.status, axum::http::StatusCode::BAD_REQUEST, "{bad}");
        }

        // Multi-word types are allowed (Go parity: `cast(s as double precision)`
        // is valid SQLite); junk keyword pairs merely fail to prepare like Go.
        let uri: Uri = "/t?select=s::double%20precision".parse().unwrap();
        let q = compile_select("t", &uri, &HeaderMap::new()).unwrap();
        assert_eq!(
            q.sql,
            "select cast(\"s\" as double precision) as \"s\" from \"t\""
        );

        let uri: Uri = "/t?select=s::text%20drop".parse().unwrap();
        let q = compile_select("t", &uri, &HeaderMap::new()).unwrap();
        assert_eq!(q.sql, "select cast(\"s\" as text drop) as \"s\" from \"t\"");
    }

    #[test]
    fn content_range_negative_limit_is_unbound() {
        let uri: Uri = "/t?limit=-1".parse().unwrap();
        let range = compile_content_range(&uri, &HeaderMap::new(), "7").unwrap();
        assert_eq!(range, "0-/7");

        let uri: Uri = "/t?limit=2".parse().unwrap();
        let range = compile_content_range(&uri, &HeaderMap::new(), "7").unwrap();
        assert_eq!(range, "0-1/7");
    }

    #[test]
    fn content_range_wraps_like_go_int64() {
        let uri: Uri = "/t?limit=3&offset=9223372036854775806".parse().unwrap();
        let range = compile_content_range(&uri, &HeaderMap::new(), "7").unwrap();
        assert_eq!(range, "9223372036854775806--9223372036854775808/7");

        let mut headers = HeaderMap::new();
        headers.insert("range", "0-9223372036854775807".parse().unwrap());
        let range = compile_content_range(&uri, &headers, "7").unwrap();
        // The Range header wins, so offset comes from the header (0) and the
        // wrapped limit (i64::MIN) means unbound.
        assert_eq!(range, "0-/7");
    }

    #[test]
    fn strconv_sign_edge_cases_match_go() {
        let uri: Uri = "/t?limit=-".parse().unwrap();
        let err = compile_select("t", &uri, &HeaderMap::new()).unwrap_err();
        assert_eq!(
            err.message,
            "strconv.ParseInt: parsing \"-\": invalid syntax"
        );

        let uri: Uri = "/t?limit=%2B99999999999999999999".parse().unwrap();
        let err = compile_select("t", &uri, &HeaderMap::new()).unwrap_err();
        assert_eq!(
            err.message,
            "strconv.ParseInt: parsing \"+99999999999999999999\": value out of range"
        );
    }

    #[test]
    fn empty_parts_pass_through_like_go() {
        let uri: Uri = "/t?select=,".parse().unwrap();
        let q = compile_select("t", &uri, &HeaderMap::new()).unwrap();
        assert_eq!(q.sql, "select ,  from \"t\"");

        let uri: Uri = "/t?select=id,,s".parse().unwrap();
        let q = compile_select("t", &uri, &HeaderMap::new()).unwrap();
        assert_eq!(q.sql, "select \"id\", , \"s\" from \"t\"");

        let uri: Uri = "/t?select=%20".parse().unwrap();
        let q = compile_select("t", &uri, &HeaderMap::new()).unwrap();
        assert_eq!(q.sql, "select  from \"t\"");

        let uri: Uri = "/t?order=,".parse().unwrap();
        let q = compile_select("t", &uri, &HeaderMap::new()).unwrap();
        assert_eq!(q.sql, "select * from \"t\" order by , ");

        let uri: Uri = "/t?order=id.".parse().unwrap();
        let q = compile_select("t", &uri, &HeaderMap::new()).unwrap();
        assert_eq!(q.sql, "select * from \"t\" order by \"id\" ");
    }

    #[test]
    fn param_names_match_exactly_and_invalid_escapes_drop_pairs() {
        let uri: Uri = "/t?LIMIT=abc".parse().unwrap();
        let q = compile_select("t", &uri, &HeaderMap::new()).unwrap();
        assert_eq!(q.sql, "select * from \"t\"");

        let uri: Uri = "/t?limit=%".parse().unwrap();
        let q = compile_select("t", &uri, &HeaderMap::new()).unwrap();
        assert_eq!(q.sql, "select * from \"t\"");

        let uri: Uri = "/t?select=%".parse().unwrap();
        let q = compile_select("t", &uri, &HeaderMap::new()).unwrap();
        assert_eq!(q.sql, "select * from \"t\"");
    }

    #[test]
    fn empty_range_header_falls_through_to_query_params() {
        let mut headers = HeaderMap::new();
        headers.insert("range", HeaderValue::from_static(""));
        let uri: Uri = "/t?limit=2".parse().unwrap();
        let q = compile_select("t", &uri, &headers).unwrap();
        assert_eq!(q.sql, "select * from \"t\" limit 2");
    }
}
