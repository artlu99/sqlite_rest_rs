use crate::error::{AppResult, ServerError};

/// Quote a SQLite identifier and reject anything that is not a simple name.
pub fn quote_ident(name: &str) -> AppResult<String> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        || name.chars().next().is_some_and(|c| c.is_ascii_digit())
    {
        return Err(ServerError::bad_request(format!(
            "invalid identifier: {name}"
        )));
    }
    Ok(format!("\"{name}\""))
}
