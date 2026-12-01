use clap::{Parser, Subcommand};
use sqlite_rest_rs::config::ServeConfig;
use sqlite_rest_rs::routes;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "sqlite-rest",
    about = "Serve a RESTful API from a SQLite database"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Start database server
    Serve(ServeConfig),
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive("info".parse()?))
        .init();

    match Cli::parse().command {
        Commands::Serve(config) => {
            let app = routes::build_app(config)?;
            app.run().await?;
        }
    }

    Ok(())
}
