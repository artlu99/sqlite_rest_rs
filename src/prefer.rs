use crate::error::{AppResult, ServerError};
use axum::http::HeaderMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CountMethod {
    #[default]
    None,
    Exact,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ResolutionMethod {
    #[default]
    None,
    MergeDuplicates,
    IgnoreDuplicates,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReturnMethod {
    #[default]
    Minimal,
    Representation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Preference {
    pub resolution: ResolutionMethod,
    pub count: CountMethod,
    pub return_method: ReturnMethod,
}

pub fn parse_preference(headers: &HeaderMap) -> AppResult<Preference> {
    let mut pref = Preference::default();
    let Some(raw) = headers.get("Prefer").and_then(|v| v.to_str().ok()) else {
        return Ok(pref);
    };

    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        match key.trim().to_ascii_lowercase().as_str() {
            "count" => {
                pref.count = match value.trim().to_ascii_lowercase().as_str() {
                    "exact" => CountMethod::Exact,
                    other => {
                        return Err(ServerError::bad_request(format!(
                            "unsupported count preference: {other}"
                        )));
                    }
                };
            }
            "resolution" => {
                pref.resolution = match value.trim().to_ascii_lowercase().as_str() {
                    "merge-duplicates" => ResolutionMethod::MergeDuplicates,
                    "ignore-duplicates" => ResolutionMethod::IgnoreDuplicates,
                    other => {
                        return Err(ServerError::bad_request(format!(
                            "unsupported resolution preference: {other}"
                        )));
                    }
                };
            }
            "return" => {
                pref.return_method = match value.trim().to_ascii_lowercase().as_str() {
                    "minimal" => ReturnMethod::Minimal,
                    "representation" => ReturnMethod::Representation,
                    other => {
                        return Err(ServerError::bad_request(format!(
                            "unsupported return preference: {other}"
                        )));
                    }
                };
            }
            _ => {}
        }
    }

    Ok(pref)
}
