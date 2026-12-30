use crate::config::{Config, Lobby};
use anyhow::{Context, Result, bail, ensure};
use std::{env, net::SocketAddrV4, process::Stdio, sync::Arc, time::Duration};
use sysinfo::{Pid, ProcessesToUpdate, System};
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

#[derive(Clone)]
pub struct Bootstrap {
    pub name: String,
    pid: Pid,
    started: u64,
}

impl Bootstrap {
    pub fn from_environment(config: &Config) -> Result<Option<Self>> {
        let name = env::var("PARALLAX_DSO_BOOTSTRAP_LOBBY").ok();
        let pid = env::var("PARALLAX_DSO_BOOTSTRAP_PID").ok();
        let (name, pid) = match (name, pid) {
            (None, None) => return Ok(None),
            (Some(name), Some(pid)) => (name, Pid::from_u32(pid.parse()?)),
            _ => bail!("bootstrap lobby and process ID must both be set"),
        };
        ensure!(
            config.lobbies.iter().any(|lobby| lobby.name == name),
            "bootstrap lobby is not configured"
        );
        let mut system = System::new();
        let own_pid = Pid::from_u32(std::process::id());
        system.refresh_processes(ProcessesToUpdate::Some(&[pid, own_pid]), true);
        ensure!(
            system.process(own_pid).and_then(|process| process.parent()) == Some(pid),
            "bootstrap process must be the parent of ParallaxDSO"
        );
        let process = system
            .process(pid)
            .context("bootstrap lobby process no longer exists")?;
        let executable = process
            .exe()
            .context("bootstrap executable is unavailable")?
            .canonicalize()?;
        ensure!(
            executable == config.pumpkin_binary,
            "bootstrap process is not the configured Pumpkin executable"
        );
        Ok(Some(Self {
            name,
            pid,
            started: process.start_time(),
        }))
    }
}

pub async fn supervise(
    config: Arc<Config>,
    lobby: Lobby,
    config_path: std::path::PathBuf,
    events: mpsc::Sender<LobbyEvent>,
    mut shutdown: watch::Receiver<bool>,
    bootstrap: Option<Bootstrap>,
    token: String,
) {
    let autostart_owner = bootstrap.is_some();
    if let Some(bootstrap) = &bootstrap {
        supervise_bootstrap(&lobby, bootstrap, &events, &mut shutdown).await;
    }
    let mut backoff = Duration::from_millis(500);
    while !*shutdown.borrow() {
        if TcpStream::connect(lobby.address).await.is_ok() {
            eprintln!("{}: address already in use, retrying", lobby.name);
        } else {
            let mut command = Command::new(&config.pumpkin_binary);
            command
                .current_dir(&lobby.directory)
                .env("PARALLAX_DSO_CONFIG", &config_path)
                .env_remove("PARALLAX_DSO_TOKEN")
                .env_remove("PARALLAX_DSO_BOOTSTRAP_LOBBY")
                .env_remove("PARALLAX_DSO_BOOTSTRAP_PID")
                .env("PARALLAX_DSO_MANAGED", "1")
                .stdin(Stdio::piped())
                .kill_on_drop(true);
            if autostart_owner {
                command
                    .env("PARALLAX_DSO_AUTOSTART_OWNER", "1")
                    .env("PARALLAX_DSO_TOKEN", &token);
            } else {
                command.env_remove("PARALLAX_DSO_AUTOSTART_OWNER");
            }
            match command.spawn() {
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

async fn supervise_bootstrap(
    lobby: &Lobby,
    bootstrap: &Bootstrap,
    events: &mpsc::Sender<LobbyEvent>,
    shutdown: &mut watch::Receiver<bool>,
) {
    let mut system = System::new();
    let mut ready = false;
    loop {
        if *shutdown.borrow() {
            break;
        }
        system.refresh_processes(ProcessesToUpdate::Some(&[bootstrap.pid]), true);
        if !system.process(bootstrap.pid).is_some_and(|process| {
            process.start_time() == bootstrap.started
                && process.status() != sysinfo::ProcessStatus::Zombie
        }) {
            break;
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
        tokio::select! {
            _ = sleep(Duration::from_millis(250)) => {}
            _ = shutdown.changed() => break,
        }
    }
    if ready {
        let _ = events
            .send(LobbyEvent::State {
                name: lobby.name.clone(),
                address: lobby.address,
                ready: false,
            })
            .await;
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
