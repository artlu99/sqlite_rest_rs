use crate::error::{AppResult, ServerError};
use crate::query::filter::parse_filters_from_query;
use crate::query::ident::quote_ident;
use crate::query::CompiledQuery;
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
        if let Some(limit) = lo.limit {
            sql.push_str(&format!(" limit {limit}"));
        } else {
            // Unbounded range: SQLite treats negative limit as no bound.
            sql.push_str(" limit -1");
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
    match lo.limit {
        None => Some(format!("{}-/{total}", lo.offset)),
        Some(limit) => Some(format!("{}-{}/{total}", lo.offset, lo.offset + limit - 1)),
    }
}

fn select_columns(uri: &Uri) -> AppResult<Vec<String>> {
    let Some(raw) = query_param(uri, "select") else {
        return Ok(vec!["*".to_string()]);
    };
    Ok(raw
        .split(',')
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty())
        .collect())
}

fn order_clauses(uri: &Uri) -> AppResult<Vec<String>> {
    let Some(raw) = query_param(uri, "order") else {
        return Ok(vec![]);
    };

    let mut out = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let bits: Vec<_> = part.split('.').collect();
        match bits.as_slice() {
            [col] => out.push(quote_ident(col)?),
            [col, dir] => out.push(format!("{} {}", quote_ident(col)?, translate_order(dir))),
            [col, dir, nulls] => out.push(format!(
                "{} {} {}",
                quote_ident(col)?,
                dir,
                translate_order(nulls)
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

fn translate_order(s: &str) -> &str {
    match s {
        "nullslast" => "nulls last",
        "nullsfirst" => "nulls first",
        other => other,
    }
}

fn limit_offset(uri: &Uri, headers: &HeaderMap) -> AppResult<Option<LimitOffset>> {
    if let Some(range) = headers.get("range").and_then(|v| v.to_str().ok()) {
        let mut parts = range.splitn(2, '-');
        let start = parts
            .next()
            .ok_or_else(|| ServerError::bad_request("invalid Range header"))?;
        let end = parts.next().unwrap_or("");
        let offset: i64 = start
            .parse()
            .map_err(|_| ServerError::bad_request("invalid Range header"))?;
        if end.is_empty() {
            return Ok(Some(LimitOffset {
                limit: None,
                offset,
            }));
        }
        let to: i64 = end
            .parse()
            .map_err(|_| ServerError::bad_request("invalid Range header"))?;
        return Ok(Some(LimitOffset {
            limit: Some(to - offset + 1),
            offset,
        }));
    }

    let Some(limit_raw) = query_param(uri, "limit") else {
        return Ok(None);
    };
    let limit: i64 = limit_raw
        .parse()
        .map_err(|_| ServerError::bad_request("invalid limit"))?;
    let offset = match query_param(uri, "offset") {
        Some(v) => v
            .parse()
            .map_err(|_| ServerError::bad_request("invalid offset"))?,
        None => 0,
    };
    Ok(Some(LimitOffset {
        limit: Some(limit),
        offset,
    }))
}

fn query_param<'a>(uri: &'a Uri, name: &str) -> Option<&'a str> {
    let query = uri.query()?;
    for pair in query.split('&') {
        let mut it = pair.splitn(2, '=');
        let key = it.next().unwrap_or_default();
        if key.eq_ignore_ascii_case(name) {
            return Some(it.next().unwrap_or_default());
        }
    }
    None
}
