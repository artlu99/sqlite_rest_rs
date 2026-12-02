use crate::error::{AppResult, ServerError};
use crate::prefer::{Preference, ResolutionMethod, ReturnMethod};
use crate::query::CompiledQuery;
use crate::query::filter::{decode_query_pairs, parse_filters_from_query};
use crate::query::ident::quote_ident;
use axum::http::Uri;
use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Value as JsonValue};
use std::collections::BTreeSet;

pub fn compile_insert(
    table: &str,
    uri: &Uri,
    rows: &[Map<String, JsonValue>],
    preference: Preference,
) -> AppResult<CompiledQuery> {
    // Go checks columns before rows: `[]` and `[{}]` both yield "no columns to insert".
    let columns: BTreeSet<String> = rows.iter().flat_map(|row| row.keys().cloned()).collect();
    if columns.is_empty() {
        return Err(ServerError::bad_request("no columns to insert"));
    }
    if rows.is_empty() {
        return Err(ServerError::bad_request("no data to insert"));
    }

    let table_sql = quote_ident(table)?;
    let col_sql: Vec<String> = columns
        .iter()
        .map(|c| quote_ident(c))
        .collect::<AppResult<_>>()?;
    let placeholders_row = format!("({})", vec!["?"; columns.len()].join(", "));
    let values_sql = vec![placeholders_row.as_str(); rows.len()].join(", ");

    let mut sql = format!(
        "insert into {table_sql} ({}) values {values_sql}",
        col_sql.join(", ")
    );

    match preference.resolution {
        ResolutionMethod::None => {}
        ResolutionMethod::IgnoreDuplicates | ResolutionMethod::MergeDuplicates => {
            let conflict_cols = on_conflict_columns(uri)?;
            let conflict_clause = if conflict_cols.is_empty() {
                String::new()
            } else {
                // Empty parts pass through verbatim like Go: the SQL fails to
                // prepare and surfaces SQLite's syntax error as a 500.
                format!(
                    " ({})",
                    conflict_cols
                        .iter()
                        .map(|c| if c.is_empty() {
                            Ok(String::new())
                        } else {
                            quote_ident(c)
                        })
                        .collect::<AppResult<Vec<_>>>()?
                        .join(", ")
                )
            };
            match preference.resolution {
                ResolutionMethod::IgnoreDuplicates => {
                    sql.push_str(&format!(" on conflict{conflict_clause} do nothing"));
                }
                ResolutionMethod::MergeDuplicates => {
                    let sets: Vec<String> = columns
                        .iter()
                        .map(|c| {
                            let q = quote_ident(c)?;
                            Ok(format!("{q} = excluded.{q}"))
                        })
                        .collect::<AppResult<_>>()?;
                    sql.push_str(&format!(
                        " on conflict{conflict_clause} do update set {}",
                        sets.join(", ")
                    ));
                }
                ResolutionMethod::None => {}
            }
        }
    }

    if preference.return_method == ReturnMethod::Representation {
        sql.push_str(" returning *");
    }

    let mut params = Vec::new();
    for row in rows {
        for col in &columns {
            params.push(json_to_sql(row.get(col).unwrap_or(&JsonValue::Null)));
        }
    }

    Ok(CompiledQuery::new(sql, params))
}

pub fn compile_update(
    table: &str,
    uri: &Uri,
    row: &Map<String, JsonValue>,
    require_filter: bool,
    preference: Preference,
) -> AppResult<CompiledQuery> {
    if row.is_empty() {
        return Err(ServerError::bad_request("no columns to insert"));
    }

    let table_sql = quote_ident(table)?;
    let columns: BTreeSet<_> = row.keys().cloned().collect();
    let mut params = Vec::new();
    let mut sets = Vec::new();
    for col in &columns {
        sets.push(format!("{} = ?", quote_ident(col)?));
        params.push(json_to_sql(row.get(col).unwrap_or(&JsonValue::Null)));
    }

    let mut sql = format!("update {table_sql} set {}", sets.join(", "));
    let filters = parse_filters_from_query(uri)?;
    if require_filter && filters.is_empty() {
        return Err(ServerError::bad_request(
            "expect to specify primary key query",
        ));
    }
    if !filters.is_empty() {
        let mut exprs = Vec::new();
        for f in filters {
            exprs.push(f.expr);
            params.extend(f.values);
        }
        sql.push_str(" where ");
        sql.push_str(&exprs.join(" and "));
    }

    if preference.return_method == ReturnMethod::Representation {
        sql.push_str(" returning *");
    }

    Ok(CompiledQuery::new(sql, params))
}

pub fn compile_update_single(
    table: &str,
    uri: &Uri,
    row: &Map<String, JsonValue>,
    preference: Preference,
) -> AppResult<CompiledQuery> {
    compile_update(table, uri, row, true, preference)
}

pub fn compile_delete(table: &str, uri: &Uri, preference: Preference) -> AppResult<CompiledQuery> {
    let table_sql = quote_ident(table)?;
    let mut sql = format!("delete from {table_sql}");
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
    if preference.return_method == ReturnMethod::Representation {
        sql.push_str(" returning *");
    }
    Ok(CompiledQuery::new(sql, params))
}

fn on_conflict_columns(uri: &Uri) -> AppResult<Vec<String>> {
    let Some(query) = uri.query() else {
        return Ok(vec![]);
    };
    for (key, value) in decode_query_pairs(query) {
        if key == "on_conflict" {
            // Go gates on `v != ""` before splitting; empty value -> no clause.
            if value.is_empty() {
                return Ok(vec![]);
            }
            return value
                .split(',')
                .map(|s| {
                    let s = s.trim();
                    if s.is_empty() {
                        Err(ServerError::bad_request("empty column in on_conflict list"))
                    } else {
                        Ok(s.to_string())
                    }
                })
                .collect::<AppResult<Vec<_>>>();
        }
    }
    Ok(vec![])
}

fn json_to_sql(value: &JsonValue) -> SqlValue {
    match value {
        JsonValue::Null => SqlValue::Null,
        JsonValue::Bool(v) => SqlValue::Integer(i64::from(*v)),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                SqlValue::Integer(i)
            } else if let Some(f) = n.as_f64() {
                SqlValue::Real(f)
            } else {
                SqlValue::Text(n.to_string())
            }
        }
        JsonValue::String(s) => SqlValue::Text(s.clone()),
        other => SqlValue::Text(other.to_string()),
    }
}
