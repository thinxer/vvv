//! Run with an unused receiver socket and an existing Apple SRP verifier.
use std::path::PathBuf;
use vvv_remote::{ServerConfig, serve};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let socket = PathBuf::from(
        args.next()
            .ok_or_else(|| anyhow::anyhow!("missing frames socket path"))?,
    );
    let verifier = PathBuf::from(
        args.next()
            .ok_or_else(|| anyhow::anyhow!("missing SRP verifier path"))?,
    );
    let mut config = ServerConfig::new(socket);
    config.srp_file = Some(verifier);
    serve(config, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
}
