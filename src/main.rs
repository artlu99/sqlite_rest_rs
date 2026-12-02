use clap::{Parser, Subcommand};
use sqlite_rest_rs::config::ServeConfig;
use sqlite_rest_rs::routes;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "sqlite_rest_rs",
    version,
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
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive("info".parse().unwrap()))
        .init();

    if let Err(err) = run().await {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    match Cli::parse().command {
        Commands::Serve(config) => {
            let app = routes::build_app(config)?;
            app.run().await?;
        }
    }

    Ok(())
}
