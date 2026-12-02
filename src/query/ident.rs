use crate::error::{AppResult, ServerError};

/// Reject anything that is not a simple `[A-Za-z0-9_]` name without a leading digit.
pub fn validate_ident(name: &str) -> AppResult<()> {
    if name.is_empty()
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        || name.chars().next().is_some_and(|c| c.is_ascii_digit())
    {
        return Err(ServerError::bad_request(format!(
            "invalid identifier: {name}"
        )));
    }
    Ok(())
}

/// Quote a SQLite identifier and reject anything that is not a simple name.
pub fn quote_ident(name: &str) -> AppResult<String> {
    validate_ident(name)?;
    Ok(format!("\"{name}\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_rejects_unsafe_names() {
        for bad in ["", "1abc", "a-b", "a b", "(x)", "x;drop", "x--"] {
            assert!(validate_ident(bad).is_err(), "{bad}");
        }
        for good in ["a", "A9_", "_x", "books"] {
            assert!(validate_ident(good).is_ok(), "{good}");
        }
    }
}
