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
    /// Set when the request named `return=` explicitly, so the response can
    /// echo it as `Preference-Applied` the way PostgREST does. The default
    /// (absent Prefer) is still minimal, but without that header.
    pub return_explicit: bool,
}

impl Preference {
    /// `Preference-Applied` value naming the preferences that were honored,
    /// PostgREST-style (`return=…`, `count=exact`), or `None` when none were
    /// named on the request.
    pub fn preference_applied(self) -> Option<String> {
        let mut parts = Vec::new();
        if self.return_explicit {
            parts.push(match self.return_method {
                ReturnMethod::Minimal => "return=minimal",
                ReturnMethod::Representation => "return=representation",
            });
        }
        if self.count == CountMethod::Exact {
            parts.push("count=exact");
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(", "))
        }
    }
}

/// Parse the `Prefer` header on every route. Unknown `count`/`resolution`
/// values are client errors (400).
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
        // Go SplitN(part, "=", 2): no extra trimming around '=' and the hint
        // keeps the raw value casing.
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        match key.to_ascii_lowercase().as_str() {
            "count" => match value.to_ascii_lowercase().as_str() {
                "exact" => pref.count = CountMethod::Exact,
                _ => {
                    return Err(ServerError::bad_request(format!(
                        "unsupported count preference: {value}"
                    )));
                }
            },
            "resolution" => match value.to_ascii_lowercase().as_str() {
                "merge-duplicates" => pref.resolution = ResolutionMethod::MergeDuplicates,
                "ignore-duplicates" => pref.resolution = ResolutionMethod::IgnoreDuplicates,
                _ => {
                    return Err(ServerError::bad_request(format!(
                        "unsupported resolution preference: {value}"
                    )));
                }
            },
            // Go has no `return` handling at all (query.go "// TODO: retrun");
            // Rust honors it like PostgREST. Unknown values are ignored the
            // way Go ignores the whole key.
            "return" => match value.to_ascii_lowercase().as_str() {
                "representation" => {
                    pref.return_method = ReturnMethod::Representation;
                    pref.return_explicit = true;
                }
                "minimal" => {
                    pref.return_method = ReturnMethod::Minimal;
                    pref.return_explicit = true;
                }
                _ => {}
            },
            _ => {}
        }
    }

    Ok(pref)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn pref(prefer: &str) -> AppResult<Preference> {
        let mut headers = HeaderMap::new();
        headers.insert("Prefer", HeaderValue::from_str(prefer).unwrap());
        parse_preference(&headers)
    }

    #[test]
    fn unknown_return_values_are_ignored_like_go() {
        let bogus = pref("return=bogus").unwrap();
        assert_eq!(bogus.return_method, ReturnMethod::Minimal);
        assert!(!bogus.return_explicit);

        let rep = pref("return=representation").unwrap();
        assert_eq!(rep.return_method, ReturnMethod::Representation);
        assert!(rep.return_explicit);
        assert_eq!(
            rep.preference_applied().as_deref(),
            Some("return=representation")
        );

        let minimal = pref("return=minimal").unwrap();
        assert!(minimal.return_explicit);
        assert_eq!(
            minimal.preference_applied().as_deref(),
            Some("return=minimal")
        );

        let both = pref("return=representation, count=exact").unwrap();
        assert_eq!(
            both.preference_applied().as_deref(),
            Some("return=representation, count=exact")
        );
    }

    #[test]
    fn spaces_around_eq_make_the_key_unrecognized_like_go() {
        // Go does not trim around '=': "count = exact" is an unknown key.
        let p = pref("count = exact").unwrap();
        assert_eq!(p.count, CountMethod::None);
    }

    #[test]
    fn invalid_values_are_400() {
        let err = pref("count=PLANNED").unwrap_err();
        assert_eq!(err.hint.unwrap(), "unsupported count preference: PLANNED");

        let err = pref("resolution=bogus").unwrap_err();
        assert_eq!(
            err.hint.unwrap(),
            "unsupported resolution preference: bogus"
        );
    }
}
