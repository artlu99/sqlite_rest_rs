use clap::{ArgGroup, Args};
use std::collections::HashSet;
use std::path::PathBuf;

#[derive(Debug, Clone, Args)]
#[command(
    group(
        ArgGroup::new("auth")
            .args(&["auth_token_file", "auth_disabled"])
            .required(true)
            .multiple(false)
    )
)]
pub struct ServeConfig {
    /// Server listen address
    #[arg(long, default_value = "127.0.0.1:8080")]
    pub http_addr: String,

    /// Log every request with the HTTP trace layer.
    #[arg(long, default_value = "false")]
    pub verbose: bool,

    /// SQLite database file, or a SQLite `file:` URI (e.g. `file:books.db?mode=ro`)
    #[arg(long)]
    pub db_dsn: String,

    /// Path to the HMAC token file (HS256 / HS384 / HS512)
    #[arg(long)]
    pub auth_token_file: Option<PathBuf>,

    /// Disable JWT auth entirely. Local testing only: never default on.
    #[arg(long)]
    pub auth_disabled: bool,

    /// Allowed CORS origins (comma-separated). Omit to disable CORS entirely;
    /// use '*' to allow any origin.
    #[arg(long = "cors-origin", value_delimiter = ',', num_args = 0..)]
    pub cors_origin: Vec<String>,

    /// Table or view names that are accessible (read & write)
    #[arg(long = "security-allow-table", value_delimiter = ',', num_args = 0..)]
    pub security_allow_table: Vec<String>,
}

impl ServeConfig {
    pub fn allowlist(&self) -> HashSet<String> {
        self.security_allow_table.iter().cloned().collect()
    }

    /// Token file path if auth is enabled; never read when `auth_disabled`.
    pub fn auth_token_file(&self) -> Option<&PathBuf> {
        self.auth_token_file.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::FromArgMatches as _;

    fn parse(args: &[&str]) -> Result<ServeConfig, clap::Error> {
        let matches =
            ServeConfig::augment_args(clap::Command::new("prog")).try_get_matches_from_mut(args)?;
        ServeConfig::from_arg_matches(&matches)
    }

    #[test]
    fn auth_token_file_is_required_without_auth_disabled() {
        assert!(parse(&["prog", "--db-dsn", "x.db"]).is_err());
        let config = parse(&["prog", "--db-dsn", "x.db", "--auth-token-file", "tok"]).unwrap();
        assert!(config.auth_token_file().is_some());
        assert!(!config.auth_disabled);
    }

    #[test]
    fn auth_disabled_is_opt_in_and_conflicts_with_token_file() {
        let config = parse(&["prog", "--db-dsn", "x.db", "--auth-disabled"]).unwrap();
        assert!(config.auth_disabled);
        assert!(config.auth_token_file().is_none());

        assert!(
            parse(&[
                "prog",
                "--db-dsn",
                "x.db",
                "--auth-disabled",
                "--auth-token-file",
                "tok"
            ])
            .is_err()
        );
    }
}
