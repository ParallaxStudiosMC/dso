use crate::{
    config::Config,
    process::{self, InstanceProcess},
    protocol::{self, BridgeEvent, Incoming, LobbyStatus, Outgoing},
};
use anyhow::Result;
use std::{
    collections::{HashMap, HashSet},
    net::{Ipv4Addr, TcpListener as PortReservation},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::{Mutex, mpsc, oneshot, watch},
    task::JoinSet,
    time::{Instant, interval, timeout},
};
use uuid::Uuid;

const START_FAILED: &str = "The game server could not start.";
const REQUEST_EXPIRED: &str = "Timed out waiting for the game server.";
const UNAVAILABLE: &str = "The game server bridge is unavailable.";
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

struct InstanceInfo {
    name: String,
    gamemode: String,
    port: u16,
    max_players: usize,
    players: usize,
    reserved_occupancy: usize,
    process: Option<InstanceProcess>,
    registered: bool,
    registration_sent: Option<Instant>,
    draining: Option<Instant>,
    empty_since: Option<Instant>,
    last_report: Option<Instant>,
    transfer_until: Instant,
    waiters: HashMap<Uuid, Instant>,
}

type Instances = HashMap<String, InstanceInfo>;

impl InstanceInfo {
    fn available_slots(&self, now: Instant) -> usize {
        let occupied = if now < self.transfer_until {
            self.players.max(self.reserved_occupancy)
        } else {
            self.players
        };
        self.max_players.saturating_sub(occupied)
    }
}

struct Manager {
    config: Arc<Config>,
    bridge: Option<(Uuid, mpsc::Sender<Outgoing>)>,
    boots: JoinSet<(String, Result<InstanceProcess>)>,
    stops: JoinSet<()>,
    shutdown: watch::Sender<bool>,
    lobbies: HashMap<String, LobbyStatus>,
}

pub async fn run(
    listener: TcpListener,
    config: Config,
    config_path: std::path::PathBuf,
    token: String,
    bootstrap: Option<crate::lobby::Bootstrap>,
    mut shutdown: oneshot::Receiver<()>,
) {
    let instances: Arc<Mutex<HashMap<String, InstanceInfo>>> = Arc::default();
    let (events, mut bridge_events) = mpsc::channel(256);
    let (cancel_boots, _) = watch::channel(false);
    let (stop_lobbies, _) = watch::channel(false);
    let config = Arc::new(config);
    let (lobby_sender, mut lobby_events) = mpsc::channel(128);
    let mut lobby_tasks = JoinSet::new();
    let mut lobbies = HashMap::new();
    for lobby in &config.lobbies {
        lobbies.insert(
            lobby.name.clone(),
            LobbyStatus {
                name: lobby.name.clone(),
                port: lobby.address.port(),
                ready: false,
            },
        );
        lobby_tasks.spawn(crate::lobby::supervise(
            config.clone(),
            lobby.clone(),
            config_path.clone(),
            lobby_sender.clone(),
            stop_lobbies.subscribe(),
            bootstrap.clone().filter(|boot| boot.name == lobby.name),
            token.clone(),
        ));
    }
    let mut manager = Manager {
        config,
        bridge: None,
        boots: JoinSet::new(),
        stops: JoinSet::new(),
        shutdown: cancel_boots,
        lobbies,
    };
    let mut connections = JoinSet::new();
    let mut ticker = interval(Duration::from_millis(100));
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            connection = listener.accept() => match connection {
                Ok((socket, _)) if connections.len() < 8 => {
                    let events = events.clone();
                    let token = token.clone();
                    connections.spawn(async move {
                        if let Err(error) = protocol::serve(socket, &token, &events).await {
                            tracing::warn!(%error, "Velocity bridge session ended");
                        }
                    });
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::error!(%error, "Bridge listener failed");
                    break;
                }
            },
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            Some(event) = bridge_events.recv() => match event {
                BridgeEvent::Stop => break,
                event => manager.bridge_event(&mut *instances.lock().await, event),
            },
            Some(crate::lobby::LobbyEvent::State { name, address, ready }) = lobby_events.recv() => {
                manager.lobbies.insert(name.clone(), LobbyStatus { name, port: address.port(), ready });
                manager.send_lobbies();
            },
            result = manager.boots.join_next(), if !manager.boots.is_empty() => match result {
                Some(Ok((mode, result))) => manager.booted(&mut *instances.lock().await, &mode, result),
                Some(Err(error)) => tracing::error!(%error, "Pumpkin startup task ended unexpectedly"),
                None => {}
            },
            Some(_) = manager.stops.join_next(), if !manager.stops.is_empty() => {}
            _ = ticker.tick() => manager.tick(&mut *instances.lock().await),
        }
    }

    drop(listener);
    manager.shutdown.send_replace(true);
    let mut active = std::mem::take(&mut *instances.lock().await);
    let mut awaiting = HashSet::new();
    for instance in active.values_mut() {
        for (uuid, _) in instance.waiters.drain() {
            manager.fail(uuid, UNAVAILABLE);
        }
        if instance.process.is_some()
            && manager.send(Outgoing::Unregister {
                name: instance.name.clone(),
                exited: false,
            })
        {
            awaiting.insert(instance.name.clone());
        }
    }
    let bridge_id = manager.bridge.as_ref().map(|(id, _)| *id);
    let _ = timeout(DRAIN_TIMEOUT, async {
        while !awaiting.is_empty() {
            match bridge_events.recv().await {
                Some(BridgeEvent::Message(id, Incoming::Unregistered { name, ok: true }))
                    if Some(id) == bridge_id =>
                {
                    awaiting.remove(&name);
                }
                Some(BridgeEvent::Disconnected(id)) if Some(id) == bridge_id => break,
                None => break,
                _ => {}
            }
        }
    })
    .await;
    for (_, instance) in active {
        if let Some(process) = instance.process {
            manager.stop(process);
        }
    }
    while let Some(result) = manager.boots.join_next().await {
        if let Ok((_, Ok(process))) = result {
            manager.stop(process);
        }
    }
    while manager.stops.join_next().await.is_some() {}
    stop_lobbies.send_replace(true);
    while lobby_tasks.join_next().await.is_some() {}
}

impl Manager {
    fn enqueue(
        &mut self,
        instances: &mut Instances,
        gamemode: String,
        uuid: Uuid,
        deadline: Instant,
    ) {
        if self.bridge.is_none() {
            self.fail(uuid, UNAVAILABLE);
            return;
        }
        let Some(mode) = self.config.gamemodes.get(&gamemode) else {
            self.fail(uuid, "Unknown gamemode.");
            return;
        };

        let now = Instant::now();
        if now >= deadline {
            self.fail(uuid, REQUEST_EXPIRED);
            return;
        }
        if instances
            .values()
            .any(|instance| instance.waiters.contains_key(&uuid))
        {
            return;
        }
        let ready = instances.values().find(|instance| {
            instance.gamemode == gamemode
                && instance.draining.is_none()
                && instance.registered
                && instance.available_slots(now) > 0
        });
        let starting = || {
            instances.values().find(|instance| {
                instance.gamemode == gamemode && instance.draining.is_none() && !instance.registered
            })
        };
        let name = if let Some(instance) = ready.or_else(starting) {
            instance.name.clone()
        } else {
            if mode.persistent
                && instances
                    .values()
                    .any(|instance| instance.gamemode == gamemode)
            {
                self.fail(
                    uuid,
                    "This persistent world is full or shutting down. Try again shortly.",
                );
                return;
            }
            let [first, last] = self.config.ports;
            let Some((port, reservation)) = (first..=last)
                .filter(|port| !instances.values().any(|instance| instance.port == *port))
                .find_map(|port| {
                    PortReservation::bind((Ipv4Addr::LOCALHOST, port))
                        .ok()
                        .map(|socket| (port, socket))
                })
            else {
                self.fail(uuid, "All game server ports are in use.");
                return;
            };
            let name = format!("dso-{gamemode}-{}", Uuid::new_v4().simple());
            instances.insert(
                name.clone(),
                InstanceInfo {
                    name: name.clone(),
                    gamemode,
                    port,
                    max_players: mode.max_players,
                    players: 0,
                    reserved_occupancy: 0,
                    process: None,
                    registered: false,
                    registration_sent: None,
                    draining: None,
                    empty_since: None,
                    last_report: None,
                    transfer_until: Instant::now(),
                    waiters: HashMap::new(),
                },
            );
            let config = self.config.clone();
            let mode = mode.clone();
            let shutdown = self.shutdown.subscribe();
            let key = name.clone();
            self.boots.spawn(async move {
                let result = process::launch(config, mode, reservation, deadline, shutdown).await;
                (key, result)
            });
            name
        };
        if let Some(instance) = instances.get_mut(&name) {
            if instance.waiters.len() >= 256 {
                self.fail(uuid, "The game queue is full. Try again shortly.");
                return;
            }
            instance.waiters.insert(uuid, deadline);
            self.dispatch(instance);
        }
    }

    fn booted(&mut self, instances: &mut Instances, name: &str, result: Result<InstanceProcess>) {
        match result {
            Ok(process) => {
                if let Some(instance) = instances.get_mut(name) {
                    instance.process = Some(process);
                    self.register(instance);
                } else {
                    self.stop(process);
                }
            }
            Err(error) => {
                tracing::warn!(%name, %error, "Pumpkin startup failed");
                self.remove(instances, name, START_FAILED);
            }
        }
    }

    fn bridge_event(&mut self, instances: &mut Instances, event: BridgeEvent) {
        let current = self.bridge.as_ref().map(|(id, _)| *id);
        match event {
            BridgeEvent::Connected(id, sender) => {
                self.bridge = Some((id, sender));
                self.send(Outgoing::Sync {
                    request_timeout_ms: self.config.request_timeout_secs * 1_000,
                    names: instances
                        .values()
                        .filter(|instance| instance.process.is_some())
                        .map(|instance| instance.name.clone())
                        .collect(),
                });
                self.send_lobbies();
                for instance in instances.values_mut() {
                    instance.registered = false;
                    instance.empty_since = None;
                    instance.last_report = None;
                    if instance.draining.is_some() {
                        instance.draining = Some(Instant::now());
                        self.send(Outgoing::Unregister {
                            name: instance.name.clone(),
                            exited: false,
                        });
                    } else if instance.process.is_some() {
                        self.register(instance);
                    }
                }
            }
            BridgeEvent::Disconnected(id) if Some(id) == current => {
                self.bridge = None;
                for instance in instances.values_mut() {
                    instance.registered = false;
                    instance.empty_since = None;
                    instance.last_report = None;
                }
            }
            BridgeEvent::Message(id, message) if Some(id) == current => match message {
                Incoming::Spawn { gamemode, uuid } => {
                    let deadline =
                        Instant::now() + Duration::from_secs(self.config.request_timeout_secs);
                    self.enqueue(instances, gamemode, uuid, deadline);
                }
                Incoming::Registered { name, ok } => {
                    if !ok {
                        self.remove(
                            instances,
                            &name,
                            "Velocity refused the game server registration.",
                        );
                    } else if let Some(instance) = instances.get_mut(&name)
                        && instance.process.is_some()
                        && instance.draining.is_none()
                    {
                        instance.registered = true;
                        self.dispatch(instance);
                        if self.bridge.is_some() {
                            let mode = instance.gamemode.clone();
                            let remaining = std::mem::take(&mut instance.waiters);
                            for (uuid, deadline) in remaining {
                                self.enqueue(instances, mode.clone(), uuid, deadline);
                            }
                        }
                    }
                }
                Incoming::Unregistered { name, ok } => {
                    if let Some(instance) = instances.get_mut(&name)
                        && instance.draining.is_some()
                    {
                        if ok {
                            self.remove(instances, &name, UNAVAILABLE);
                        } else {
                            instance.draining = None;
                            instance.empty_since = None;
                            self.register(instance);
                        }
                    }
                }
                Incoming::Occupancy { name, players } => {
                    if let Some(instance) = instances.get_mut(&name)
                        && instance.registered
                    {
                        let now = Instant::now();
                        instance.players = players;
                        instance.last_report = Some(now);
                        if players == 0 {
                            instance.empty_since.get_or_insert(now);
                        } else {
                            instance.empty_since = None;
                        }
                    }
                }
                Incoming::Hello { .. } | Incoming::Probe { .. } | Incoming::Stop { .. } => {}
                Incoming::LobbyRequest => self.send_lobbies(),
            },
            _ => {}
        }
    }

    fn send_lobbies(&mut self) {
        let mut servers: Vec<_> = self.lobbies.values().cloned().collect();
        servers.sort_by(|a, b| a.name.cmp(&b.name));
        self.send(Outgoing::Lobbies { servers });
    }

    fn tick(&mut self, instances: &mut Instances) {
        let now = Instant::now();
        let idle = Duration::from_secs(self.config.idle_timeout_secs);
        let mut exited = Vec::new();
        for (mode, instance) in instances.iter_mut() {
            instance.waiters.retain(|uuid, deadline| {
                if *deadline <= now {
                    self.fail(*uuid, REQUEST_EXPIRED);
                    false
                } else {
                    true
                }
            });
            if let Some(process) = &mut instance.process {
                match process.child.try_wait() {
                    Ok(Some(status)) => {
                        tracing::warn!(%mode, %status, "Pumpkin process exited");
                        self.send(Outgoing::Unregister {
                            name: instance.name.clone(),
                            exited: true,
                        });
                        exited.push(mode.clone());
                        continue;
                    }
                    Err(error) => tracing::warn!(%mode, %error, "Could not poll Pumpkin process"),
                    Ok(None) => {}
                }
            }
            if let Some(since) = instance.draining {
                if self.bridge.is_some()
                    && now.duration_since(since) >= DRAIN_TIMEOUT
                    && self.send(Outgoing::Unregister {
                        name: instance.name.clone(),
                        exited: false,
                    })
                {
                    instance.draining = Some(now);
                }
            } else if !instance.registered
                && instance.process.is_some()
                && instance
                    .registration_sent
                    .is_none_or(|sent| now.duration_since(sent) >= Duration::from_secs(3))
            {
                self.register(instance);
            } else if instance.registered
                && now >= instance.transfer_until
                && instance
                    .last_report
                    .is_some_and(|sample| now.duration_since(sample) <= Duration::from_secs(4))
                && instance
                    .empty_since
                    .is_some_and(|since| now.duration_since(since) >= idle)
                && self.send(Outgoing::Unregister {
                    name: instance.name.clone(),
                    exited: false,
                })
            {
                instance.draining = Some(now);
                instance.registered = false;
            }
        }
        for mode in exited {
            self.remove(instances, &mode, "The game server stopped unexpectedly.");
        }
    }

    fn register(&mut self, instance: &mut InstanceInfo) {
        if self.send(Outgoing::Register {
            name: instance.name.clone(),
            gamemode: instance.gamemode.clone(),
            port: instance.port,
        }) {
            instance.registration_sent = Some(Instant::now());
        }
    }

    fn dispatch(&mut self, instance: &mut InstanceInfo) {
        if !instance.registered || instance.draining.is_some() || instance.waiters.is_empty() {
            return;
        }
        let now = Instant::now();
        instance.waiters.retain(|uuid, deadline| {
            if *deadline <= now {
                self.fail(*uuid, REQUEST_EXPIRED);
                false
            } else {
                true
            }
        });
        let available = instance.available_slots(now);
        if instance.waiters.is_empty() || available == 0 {
            return;
        }
        let mut queued: Vec<_> = instance.waiters.iter().collect();
        queued.sort_by_key(|(_, deadline)| **deadline);
        let uuids: Vec<_> = queued
            .into_iter()
            .take(available)
            .map(|(uuid, _)| *uuid)
            .collect();
        let timeout_ms = self.config.request_timeout_secs * 1000;
        if self.send(Outgoing::Transfer {
            uuids: uuids.clone(),
            target: instance.name.clone(),
            timeout_ms,
        }) {
            instance.reserved_occupancy = instance.max_players - available + uuids.len();
            instance.transfer_until = now + Duration::from_millis(timeout_ms);
            instance.empty_since = None;
            for uuid in uuids {
                instance.waiters.remove(&uuid);
            }
        }
    }

    fn remove(&mut self, instances: &mut Instances, mode: &str, message: &'static str) {
        if let Some(instance) = instances.remove(mode) {
            for (uuid, _) in instance.waiters {
                self.fail(uuid, message);
            }
            if let Some(process) = instance.process {
                self.stop(process);
            }
        }
    }

    fn stop(&mut self, process: InstanceProcess) {
        self.stops
            .spawn(process.stop(Duration::from_secs(self.config.stop_grace_secs)));
    }

    fn fail(&mut self, uuid: Uuid, message: &'static str) {
        self.send(Outgoing::Error {
            uuids: vec![uuid],
            message,
        });
    }

    fn send(&mut self, message: Outgoing) -> bool {
        if let Some((_, bridge)) = &self.bridge {
            if bridge.try_send(message).is_ok() {
                return true;
            }
            self.bridge = None;
        }
        false
    }
}
