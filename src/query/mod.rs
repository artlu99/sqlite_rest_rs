mod filter;
mod ident;
mod mutate;
mod select;

pub use filter::{
    CompiledParam, MAX_FILTER_NESTING, RequestQuery, parse_filters_from_query, parse_query_clauses,
};
pub use mutate::{compile_delete, compile_insert, compile_update, compile_update_single};
pub use select::{
    DEFAULT_PAGE_SIZE, LimitOffset, MutationRangeKind, SelectParams, compile_content_range,
    compile_exact_count, compile_select, mutation_content_range,
};

use rusqlite::types::Value as SqlValue;

#[derive(Debug, Clone)]
pub struct CompiledQuery {
    pub sql: String,
    pub params: Vec<SqlValue>,
}

impl CompiledQuery {
    pub fn new(sql: impl Into<String>, params: Vec<SqlValue>) -> Self {
        Self {
            sql: sql.into(),
            params,
        }
    }
}
