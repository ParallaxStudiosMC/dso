use crate::config::{Config, Lobby};
use std::{net::SocketAddrV4, process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    net::TcpStream,
    process::{Child, Command},
    sync::{mpsc, watch},
    time::{Instant, sleep, timeout},
};

pub enum LobbyEvent {
    State {
        name: String,
        address: SocketAddrV4,
        ready: bool,
    },
}

pub async fn supervise(
    config: Arc<Config>,
    lobby: Lobby,
    config_path: std::path::PathBuf,
    events: mpsc::Sender<LobbyEvent>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut backoff = Duration::from_millis(500);
    while !*shutdown.borrow() {
        if TcpStream::connect(lobby.address).await.is_ok() {
            eprintln!("{}: address already in use, retrying", lobby.name);
        } else {
            match Command::new(&config.pumpkin_binary)
                .current_dir(&lobby.directory)
                .env("PARALLAX_DSO_CONFIG", &config_path)
                .env_remove("PARALLAX_DSO_TOKEN")
                .stdin(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
            {
                Ok(mut child) => {
                    eprintln!(
                        "{} started (pid {})",
                        lobby.name,
                        child.id().unwrap_or_default()
                    );
                    let started = Instant::now();
                    let mut ready = false;
                    loop {
                        if *shutdown.borrow() {
                            break;
                        }
                        match child.try_wait() {
                            Ok(Some(status)) => {
                                eprintln!("{} exited: {status}", lobby.name);
                                break;
                            }
                            Err(error) => {
                                eprintln!("{}: unable to check process: {error}", lobby.name);
                                break;
                            }
                            Ok(None) => {}
                        }
                        if !ready
                            && timeout(
                                Duration::from_millis(200),
                                TcpStream::connect(lobby.address),
                            )
                            .await
                            .is_ok_and(|result| result.is_ok())
                        {
                            ready = true;
                            let _ = events
                                .send(LobbyEvent::State {
                                    name: lobby.name.clone(),
                                    address: lobby.address,
                                    ready: true,
                                })
                                .await;
                        }
                        if !ready && started.elapsed() > Duration::from_secs(30) {
                            eprintln!("{} did not become ready", lobby.name);
                            break;
                        }
                        tokio::select! {
                            _ = sleep(Duration::from_millis(250)) => {}
                            _ = shutdown.changed() => { break; }
                        }
                    }
                    let _ = events
                        .send(LobbyEvent::State {
                            name: lobby.name.clone(),
                            address: lobby.address,
                            ready: false,
                        })
                        .await;
                    stop(&mut child, Duration::from_secs(config.stop_grace_secs)).await;
                    if started.elapsed() >= Duration::from_secs(30) {
                        backoff = Duration::from_millis(500);
                    }
                }
                Err(error) => eprintln!("{}: failed to start: {error}", lobby.name),
            }
        }
        tokio::select! {
            _ = sleep(backoff) => {}
            _ = shutdown.changed() => break,
        }
        backoff = (backoff * 2).min(Duration::from_secs(10));
    }
}

async fn stop(child: &mut Child, grace: Duration) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    let graceful = async {
        if let Some(stdin) = &mut child.stdin {
            stdin.write_all(b"stop\n").await?;
        }
        child.wait().await
    };
    if !matches!(timeout(grace, graceful).await, Ok(Ok(_))) {
        let _ = child.kill().await;
    }
}
