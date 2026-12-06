//! `relay-brain` — local fleet brain binary (shared modules with relay-ops).
//!
//! Spot/Rackspace modules were purged; brain itself is disabled (Linode redesign).
//! Keep this binary compiling so Cargo.lock/`cargo test` stay green.

#[path = "../relay-ops/brain.rs"]
mod brain;

use clap::Parser;

#[derive(Parser)]
#[command(
    name = "relay-brain",
    about = "Local Relay fleet brain (probe + scenarios + private feed)"
)]
struct Cli {
    /// Allow auto-run of non-confirm scenarios.
    #[arg(long)]
    execute: bool,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(clap::Subcommand)]
enum Cmd {
    Serve {
        #[arg(long)]
        execute: bool,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let cli = Cli::parse();
    let execute = match cli.cmd {
        Some(Cmd::Serve { execute }) => execute || cli.execute,
        None => cli.execute,
    };
    brain::run_serve(execute).await
}
