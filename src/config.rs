use clap::{ArgGroup, Args};
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

/// Flags of the `serve` command. Defaults are the safe choice for a
/// single-user server on a loopback address; each one is documented in the
/// README.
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

    /// SQLite connections kept open at once. Readers and writers share them;
    /// more means more parallel requests, at the cost of memory per connection.
    /// In-memory databases always get one.
    #[arg(long, default_value_t = DEFAULT_DB_POOL_MAX, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..=MAX_DB_POOL as u64))]
    pub db_pool_max: usize,

    /// Path to the HMAC token file (HS256 / HS384 / HS512)
    #[arg(long)]
    pub auth_token_file: Option<PathBuf>,

    /// Disable JWT auth entirely. Local testing only: never default on.
    #[arg(long)]
    pub auth_disabled: bool,

    /// Refuse tokens that carry no `exp` claim. Without it such tokens never
    /// expire (the Go implementation's behaviour).
    #[arg(long)]
    pub require_exp: bool,

    /// Allowed CORS origins (comma-separated). Omit to disable CORS entirely;
    /// use '*' to allow any origin.
    #[arg(long = "cors-origin", value_delimiter = ',', num_args = 0..)]
    pub cors_origin: Vec<String>,

    /// Table or view names that are accessible (read & write)
    #[arg(long = "security-allow-table", value_delimiter = ',', num_args = 0..)]
    pub security_allow_table: Vec<String>,

    /// Largest request body accepted on the write routes, in bytes. Larger
    /// payloads get 413 without being read to the end.
    #[arg(long, default_value_t = DEFAULT_MAX_BODY_BYTES, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..))]
    pub max_body_bytes: usize,

    /// Total time budget for one request, in seconds, body reads and database
    /// work included. A request that outruns it gets 408.
    #[arg(long, default_value_t = DEFAULT_REQUEST_TIMEOUT_SECS, value_parser = clap::value_parser!(u64).range(1..))]
    pub request_timeout_secs: u64,

    /// Enforce `PRAGMA foreign_keys=ON` on every connection. Off by default:
    /// that is SQLite's own default (and Go / the sqlite3 CLI). PostgREST sits
    /// on Postgres, where FKs are always on — we match SQLite, not Postgres.
    /// Insert/update/delete triggers that write related rows often only work
    /// with foreign keys left off.
    #[arg(long, default_value_t = false)]
    pub foreign_keys: bool,
}

/// Connections opened for a writable file database.
pub const DEFAULT_DB_POOL_MAX: usize = 8;
/// Upper bound for `--db-pool-max`: every connection costs a file descriptor
/// and a page cache, and far fewer than this serves any single-user load.
pub const MAX_DB_POOL: usize = 256;
/// Default `--max-body-bytes`: an order of magnitude above the largest insert
/// SQLite's variable limit lets through (32 766 values).
pub const DEFAULT_MAX_BODY_BYTES: usize = 10 * 1024 * 1024;
/// Default `--request-timeout-secs`.
pub const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 30;

impl ServeConfig {
    pub fn allowlist(&self) -> HashSet<String> {
        self.security_allow_table.iter().cloned().collect()
    }

    /// Token file path if auth is enabled; never read when `auth_disabled`.
    pub fn auth_token_file(&self) -> Option<&PathBuf> {
        self.auth_token_file.as_ref()
    }

    /// Total time budget for one request.
    pub fn request_timeout(&self) -> Duration {
        Duration::from_secs(self.request_timeout_secs)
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

    #[test]
    fn limits_have_safe_defaults_and_accept_explicit_values() {
        let config = parse(&["prog", "--db-dsn", "x.db", "--auth-token-file", "tok"]).unwrap();
        assert_eq!(config.db_pool_max, DEFAULT_DB_POOL_MAX);
        assert_eq!(config.max_body_bytes, DEFAULT_MAX_BODY_BYTES);
        assert_eq!(config.request_timeout(), Duration::from_secs(30));
        assert!(!config.require_exp);

        let config = parse(&[
            "prog",
            "--db-dsn",
            "x.db",
            "--auth-token-file",
            "tok",
            "--require-exp",
            "--db-pool-max",
            "3",
            "--max-body-bytes",
            "1024",
            "--request-timeout-secs",
            "7",
        ])
        .unwrap();
        assert!(config.require_exp);
        assert_eq!(config.db_pool_max, 3);
        assert_eq!(config.max_body_bytes, 1024);
        assert_eq!(config.request_timeout(), Duration::from_secs(7));
    }

    #[test]
    fn limits_out_of_range_are_refused() {
        let base = ["prog", "--db-dsn", "x.db", "--auth-token-file", "tok"];
        for (flag, value) in [
            ("--db-pool-max", "0"),
            ("--db-pool-max", &(MAX_DB_POOL + 1).to_string()),
            ("--max-body-bytes", "0"),
            ("--max-body-bytes", "1 MiB"),
            ("--request-timeout-secs", "0"),
        ] {
            let args: Vec<&str> = base.iter().copied().chain([flag, value]).collect();
            let err = parse(&args).unwrap_err();
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::ValueValidation,
                "{flag} {value}"
            );
        }
    }
}
