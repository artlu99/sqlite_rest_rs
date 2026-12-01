use clap::Args;
use std::collections::HashSet;
use std::path::PathBuf;

#[derive(Debug, Clone, Args)]
pub struct ServeConfig {
    /// Server listen address
    #[arg(long, default_value = "0.0.0.0:8080")]
    pub http_addr: String,

    /// Database data source name (SQLite path)
    #[arg(long)]
    pub db_dsn: PathBuf,

    /// Path to the HMAC token file (HS256 / HS384 / HS512)
    #[arg(long)]
    pub auth_token_file: PathBuf,

    /// Table or view names that are accessible (read & write)
    #[arg(long = "security-allow-table", value_delimiter = ',', num_args = 0..)]
    pub security_allow_table: Vec<String>,
}

impl ServeConfig {
    pub fn allowlist(&self) -> HashSet<String> {
        self.security_allow_table.iter().cloned().collect()
    }
}
