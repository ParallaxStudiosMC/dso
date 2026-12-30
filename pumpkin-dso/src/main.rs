mod config;
mod lobby;
mod manager;
mod process;
mod protocol;

use anyhow::{Context, Result, ensure};
use std::{env, path::PathBuf};
use tokio::{net::TcpListener, sync::oneshot};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let path = env::var_os("PARALLAX_DSO_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("dso-config.toml"));
    let path = path.canonicalize().context("config path")?;
    let config = config::Config::load(&path)?;
    let bootstrap = lobby::Bootstrap::from_environment(&config)?;
    let token = env::var("PARALLAX_DSO_TOKEN").context("set PARALLAX_DSO_TOKEN")?;
    ensure!(
        (16..=256).contains(&token.len()) && !token.trim().is_empty(),
        "PARALLAX_DSO_TOKEN must contain 16–256 bytes"
    );
    let listener = TcpListener::bind(config.bridge)
        .await
        .with_context(|| format!("bind {}", config.bridge))?;
    let (shutdown, stopped) = oneshot::channel();
    let mut task = tokio::spawn(manager::run(
        listener, config, path, token, bootstrap, stopped,
    ));
    tokio::select! {
        result = &mut task => {
            result?;
            return Ok(());
        }
        result = tokio::signal::ctrl_c() => { result?; }
        _ = terminate_signal() => {}
        _ = async {
            use tokio::io::{AsyncBufReadExt, BufReader};
            let mut lines = BufReader::new(tokio::io::stdin()).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.trim() == "stop" { return; }
            }
            std::future::pending::<()>().await;
        } => {}
    }
    let _ = shutdown.send(());
    task.await?;
    Ok(())
}

#[cfg(unix)]
async fn terminate_signal() {
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(mut signal) => {
            signal.recv().await;
        }
        Err(error) => eprintln!("Could not listen for SIGTERM: {error}"),
    }
}

#[cfg(not(unix))]
async fn terminate_signal() {
    std::future::pending::<()>().await;
}
