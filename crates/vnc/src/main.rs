use anyhow::Result;
use clap::{Parser, Subcommand};
use vvv_vnc::{VncConfig, password};

#[derive(Parser)]
#[command(subcommand_negates_reqs = true)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    server: Option<VncConfig>,
}

#[derive(Subcommand)]
enum Command {
    /// Create an Apple Screen Sharing SRP verifier.
    SetPassword(password::PasswordArgs),
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Some(Command::SetPassword(args)) = cli.command {
        return password::set_password(args);
    }
    let config = cli
        .server
        .ok_or_else(|| anyhow::anyhow!("missing server options; supply --socket PATH"))?;
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let shutdown = async {
        tokio::select! { _ = tokio::signal::ctrl_c() => (), _ = term.recv() => () }
    };
    vvv_vnc::serve(config, shutdown).await
}
