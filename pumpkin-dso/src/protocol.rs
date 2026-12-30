use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::{net::TcpStream, sync::mpsc, time::timeout};
use tokio_util::codec::{Framed, LinesCodec};
use uuid::Uuid;

const MAX_LINE: usize = 65_536;
const IO_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Incoming {
    Hello { token: String },
    Probe { token: String },
    Stop { token: String },
    Spawn { gamemode: String, uuid: Uuid },
    Registered { name: String, ok: bool },
    Unregistered { name: String, ok: bool },
    Occupancy { name: String, players: usize },
    LobbyRequest,
}

#[derive(Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Outgoing {
    Sync {
        names: Vec<String>,
        request_timeout_ms: u64,
    },
    Lobbies {
        servers: Vec<LobbyStatus>,
    },
    Register {
        name: String,
        gamemode: String,
        port: u16,
    },
    Unregister {
        name: String,
        exited: bool,
    },
    Transfer {
        uuids: Vec<Uuid>,
        target: String,
        timeout_ms: u64,
    },
    Error {
        uuids: Vec<Uuid>,
        message: &'static str,
    },
}

#[derive(Clone, Serialize)]
pub struct LobbyStatus {
    pub name: String,
    pub port: u16,
    pub ready: bool,
}

pub enum BridgeEvent {
    Connected(Uuid, mpsc::Sender<Outgoing>),
    Message(Uuid, Incoming),
    Disconnected(Uuid),
    Stop,
}

pub async fn serve(
    stream: TcpStream,
    token: &str,
    events: &mpsc::Sender<BridgeEvent>,
) -> Result<()> {
    let mut socket = Framed::new(stream, LinesCodec::new_with_max_length(MAX_LINE));
    let hello = timeout(IO_TIMEOUT, socket.next())
        .await?
        .context("bridge closed before hello")??;
    match serde_json::from_str::<Incoming>(&hello)? {
        Incoming::Probe { token: supplied } if supplied == token => {
            timeout(
                IO_TIMEOUT,
                socket.send(r#"{"action":"probe-ok"}"#.to_owned()),
            )
            .await??;
            return Ok(());
        }
        Incoming::Stop { token: supplied } if supplied == token => {
            timeout(
                IO_TIMEOUT,
                socket.send(r#"{"action":"stop-ok"}"#.to_owned()),
            )
            .await??;
            events.send(BridgeEvent::Stop).await?;
            return Ok(());
        }
        Incoming::Hello { token: supplied } if supplied == token => {}
        _ => bail!("bridge authentication failed"),
    }

    let id = Uuid::new_v4();
    let (sender, mut messages) = mpsc::channel(256);
    events.send(BridgeEvent::Connected(id, sender)).await?;
    let result: Result<()> = async {
        loop {
            tokio::select! {
                frame = socket.next() => {
                    let Some(frame) = frame else { break };
                    let message = serde_json::from_str(&frame?)?;
                    events.send(BridgeEvent::Message(id, message)).await?;
                }
                message = messages.recv() => {
                    let Some(message) = message else { break };
                    timeout(IO_TIMEOUT, socket.send(serde_json::to_string(&message)?)).await??;
                }
            }
        }
        Ok(())
    }
    .await;
    let _ = events.send(BridgeEvent::Disconnected(id)).await;
    result
}
