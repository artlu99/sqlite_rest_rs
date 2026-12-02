use crate::error::{AppResult, ServerError};
use crate::query::ident::quote_ident;
use axum::http::Uri;
use rusqlite::types::Value as SqlValue;
use serde_json::Value as JsonValue;

#[derive(Debug, Clone)]
pub struct CompiledParam {
    pub expr: String,
    pub values: Vec<SqlValue>,
}

const RESERVED: &[&str] = &["select", "order", "limit", "offset", "on_conflict"];

/// Maximum nesting of `and(` / `or(` groups and `not.` prefixes. Far above any
/// useful query; the parser recurses per level, and unbounded input used to
/// overflow the thread stack and abort the process.
pub const MAX_FILTER_NESTING: usize = 200;

/// Decode a raw query string into key/value pairs (`%XX` and `+` decoded).
pub(crate) fn decode_query_pairs(query: &str) -> Vec<(String, String)> {
    form_urlencoded::parse(query.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

pub fn parse_filters_from_query(uri: &Uri) -> AppResult<Vec<CompiledParam>> {
    let mut out = Vec::new();
    let Some(query) = uri.query() else {
        return Ok(out);
    };

    // Go skips empty values after decoding: `?id=` produces no clause.
    for (key, value) in decode_query_pairs(query) {
        if value.is_empty() {
            continue;
        }
        if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(&key)) {
            continue;
        }
        // Go's `switch column { case "and", "or" }` is case-sensitive.
        let clause = if key == "and" || key == "or" {
            format!("{key}({value})")
        } else {
            format!("{key}.{value}")
        };
        out.extend(parse_query_clauses(&clause)?);
    }
    Ok(out)
}

pub fn parse_query_clauses(input: &str) -> AppResult<Vec<CompiledParam>> {
    parse_query_clauses_at(input, 0)
}

fn parse_query_clauses_at(input: &str, nesting: usize) -> AppResult<Vec<CompiledParam>> {
    if nesting > MAX_FILTER_NESTING {
        return Err(ServerError::bad_request("query nesting is too deep"));
    }
    let s = input.trim();
    if s.is_empty() {
        return Ok(vec![]);
    }

    if s.starts_with('(') {
        if !s.ends_with(')') {
            return Err(ServerError::bad_request(format!(
                "incomplete sub query: \"{s}\""
            )));
        }
        let mut out = Vec::new();
        for sub in tokenize_subqueries(s) {
            out.extend(parse_query_clauses_at(&sub, nesting + 1)?);
        }
        return Ok(out);
    }

    if let Some(rest) = s.strip_prefix("not.") {
        return negate(parse_query_clauses_at(rest, nesting + 1)?);
    }
    // Match Go: require `and(` / `or(` prefix, then strip only the operator name.
    // The group itself counts as the nesting level, so the operator does not.
    if s.starts_with("and(") {
        return join(
            "and",
            parse_query_clauses_at(s.strip_prefix("and").unwrap(), nesting)?,
        );
    }
    if s.starts_with("or(") {
        return join(
            "or",
            parse_query_clauses_at(s.strip_prefix("or").unwrap(), nesting)?,
        );
    }

    // column.operator.value | column.not.operator.value
    let mut parts = s.splitn(3, '.');
    let column = parts
        .next()
        .ok_or_else(|| ServerError::bad_request(format!("invalid query clause: \"{s}\"")))?;
    let mut op = parts
        .next()
        .ok_or_else(|| ServerError::bad_request(format!("invalid query clause: \"{s}\"")))?;
    let mut value = parts
        .next()
        .ok_or_else(|| ServerError::bad_request(format!("invalid query clause: \"{s}\"")))?;

    let mut negated = false;
    if op == "not" {
        negated = true;
        let mut rest = value.splitn(2, '.');
        op = rest
            .next()
            .ok_or_else(|| ServerError::bad_request(format!("invalid query clause: \"{s}\"")))?;
        value = rest
            .next()
            .ok_or_else(|| ServerError::bad_request(format!("invalid query clause: \"{s}\"")))?;
    }

    let compiled = compile_operator(column, op, value)?;
    if negated {
        return negate(compiled);
    }
    Ok(compiled)
}

fn compile_operator(column: &str, op: &str, value: &str) -> AppResult<Vec<CompiledParam>> {
    let col = quote_ident(column)?;
    match op {
        "eq" => unary(&col, "=", value),
        "gt" => unary(&col, ">", value),
        "ge" | "gte" => unary(&col, ">=", value),
        "lt" => unary(&col, "<", value),
        "le" | "lte" => unary(&col, "<=", value),
        "neq" => unary(&col, "!=", value),
        "like" => unary(&col, "LIKE", value),
        "ilike" => Ok(vec![CompiledParam {
            // SQLite has no ILIKE; emulate with lower().
            expr: format!("lower({col}) LIKE lower(?)"),
            values: vec![SqlValue::Text(value.to_string())],
        }]),
        "in" => compile_in(&col, value),
        "is" => compile_is(&col, op, value),
        other => Err(ServerError::unsupported_operator(format!(
            "{column}.{other}.{value}"
        ))),
    }
}

fn unary(col: &str, sql_op: &str, value: &str) -> AppResult<Vec<CompiledParam>> {
    Ok(vec![CompiledParam {
        expr: format!("{col} {sql_op} ?"),
        values: vec![SqlValue::Text(value.to_string())],
    }])
}

fn compile_in(col: &str, value: &str) -> AppResult<Vec<CompiledParam>> {
    let trimmed = value.trim().trim_start_matches('(').trim_end_matches(')');
    let json = format!("[{trimmed}]");
    let parsed: Vec<JsonValue> = serde_json::from_str(&json)
        .map_err(|_| ServerError::bad_request(format!("invalid in() list: {value}")))?;
    if parsed.is_empty() {
        return Err(ServerError::bad_request("in() list must not be empty"));
    }
    let placeholders = vec!["?"; parsed.len()].join(", ");
    let values = parsed.into_iter().map(json_to_sql).collect();
    Ok(vec![CompiledParam {
        expr: format!("{col} IN ({placeholders})"),
        values,
    }])
}

fn compile_is(col: &str, op: &str, value: &str) -> AppResult<Vec<CompiledParam>> {
    let sql_value = match value.to_ascii_lowercase().as_str() {
        "null" => SqlValue::Null,
        "true" => SqlValue::Integer(1),
        "false" => SqlValue::Integer(0),
        _ => {
            return Err(ServerError::unsupported_operator(format!("{op}.{value}")));
        }
    };
    Ok(vec![CompiledParam {
        expr: format!("{col} IS ?"),
        values: vec![sql_value],
    }])
}

fn json_to_sql(value: JsonValue) -> SqlValue {
    match value {
        JsonValue::Null => SqlValue::Null,
        JsonValue::Bool(v) => SqlValue::Integer(i64::from(v)),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                SqlValue::Integer(i)
            } else if let Some(f) = n.as_f64() {
                SqlValue::Real(f)
            } else {
                SqlValue::Text(n.to_string())
            }
        }
        JsonValue::String(s) => SqlValue::Text(s),
        other => SqlValue::Text(other.to_string()),
    }
}

fn negate(params: Vec<CompiledParam>) -> AppResult<Vec<CompiledParam>> {
    if params.is_empty() {
        return Ok(params);
    }
    let mut values = Vec::new();
    let exprs: Vec<_> = params
        .into_iter()
        .map(|p| {
            values.extend(p.values);
            p.expr
        })
        .collect();
    Ok(vec![CompiledParam {
        expr: format!("(not ({}))", exprs.join(" and ")),
        values,
    }])
}

fn join(operator: &str, params: Vec<CompiledParam>) -> AppResult<Vec<CompiledParam>> {
    if params.is_empty() {
        return Ok(params);
    }
    let mut values = Vec::new();
    let exprs: Vec<_> = params
        .into_iter()
        .map(|p| {
            values.extend(p.values);
            p.expr
        })
        .collect();
    Ok(vec![CompiledParam {
        expr: format!("({})", exprs.join(&format!(" {operator} "))),
        values,
    }])
}

fn tokenize_subqueries(s: &str) -> Vec<String> {
    let mut s = s.trim();
    while s.starts_with('(') && s.ends_with(')') {
        s = &s[1..s.len() - 1];
    }

    let mut out = Vec::new();
    let mut current = String::new();
    let mut depth = 0;
    for c in s.chars() {
        if c == ',' && depth == 0 {
            out.push(std::mem::take(&mut current));
            continue;
        }
        if c == '(' {
            depth += 1;
        }
        if c == ')' {
            depth -= 1;
        }
        current.push(c);
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// Minimal `application/x-www-form-urlencoded` parser without an extra crate.
mod form_urlencoded {
    use std::borrow::Cow;

    /// Mirrors Go net/url ParseQuery: pairs whose segment contains ';' or whose
    /// key/value hold invalid percent escapes are dropped silently.
    pub fn parse(input: &[u8]) -> impl Iterator<Item = (Cow<'_, str>, Cow<'_, str>)> + '_ {
        input.split(|&b| b == b'&').filter_map(|pair| {
            if pair.is_empty() {
                return None;
            }
            // Go checks the whole key=value segment for ';' before cutting.
            if pair.contains(&b';') {
                return None;
            }
            let mut it = pair.splitn(2, |&b| b == b'=');
            let raw_key = it.next().unwrap_or_default();
            let raw_value = it.next().unwrap_or_default();
            Some((decode(raw_key)?, decode(raw_value)?))
        })
    }

    fn decode(input: &[u8]) -> Option<Cow<'_, str>> {
        let mut out = Vec::with_capacity(input.len());
        let mut i = 0;
        let mut changed = false;
        while i < input.len() {
            match input[i] {
                b'+' => {
                    changed = true;
                    out.push(b' ');
                    i += 1;
                }
                b'%' if i + 2 < input.len() => {
                    let (h, l) = (from_hex(input[i + 1]), from_hex(input[i + 2]));
                    let byte = h?.checked_mul(16)?.checked_add(l?)?;
                    changed = true;
                    out.push(byte);
                    i += 3;
                }
                // Truncated or invalid escape: Go drops the whole pair.
                b'%' => return None,
                b => {
                    out.push(b);
                    i += 1;
                }
            }
        }
        if changed || std::str::from_utf8(input).is_err() {
            Some(Cow::Owned(String::from_utf8_lossy(&out).into_owned()))
        } else {
            Some(Cow::Borrowed(std::str::from_utf8(input).unwrap()))
        }
    }

    fn from_hex(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_eq_and_nested_or() {
        let params = parse_query_clauses("or(id.eq.1,not.and(id.gte.11,id.lte.17))").unwrap();
        assert_eq!(params.len(), 1);
        assert!(params[0].expr.contains(" or "));
        assert!(params[0].expr.contains("not"));
    }

    #[test]
    fn parses_in_is_and_not_eq() {
        let inn = parse_query_clauses("id.in.(1,2,3)").unwrap();
        assert_eq!(inn.len(), 1);
        assert!(inn[0].expr.contains("IN"));
        assert_eq!(inn[0].values.len(), 3);

        let is_null = parse_query_clauses("v.is.null").unwrap();
        assert_eq!(is_null[0].values, vec![SqlValue::Null]);

        let negated = parse_query_clauses("id.not.eq.1").unwrap();
        assert!(negated[0].expr.contains("not"));
    }

    #[test]
    fn rejects_unbalanced_group() {
        let err = parse_query_clauses("(id.eq.1").unwrap_err();
        assert!(err.to_string().contains("incomplete sub query"));
    }
}
