use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use shared_proto::menu::{MenuEntry, MenuSettings, NavigatorConfig};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    net::{Ipv4Addr, SocketAddrV4},
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub bridge: SocketAddrV4,
    pub pumpkin_binary: PathBuf,
    #[serde(default = "default_navigator_binary")]
    pub navigator_binary: PathBuf,
    pub run_directory: PathBuf,
    pub ports: [u16; 2],
    pub idle_timeout_secs: u64,
    pub request_timeout_secs: u64,
    pub stop_grace_secs: u64,
    pub lobbies: Vec<Lobby>,
    #[serde(default, rename = "parallax-dso-autostart")]
    _autostart: AutostartSettings,
    pub gamemodes: BTreeMap<String, Gamemode>,
    #[serde(default)]
    pub menu: MenuSettings,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AutostartSettings {
    #[serde(rename = "enabled")]
    _enabled: Option<bool>,
    #[serde(rename = "executable")]
    _executable: Option<PathBuf>,
    #[serde(rename = "token_file")]
    _token_file: Option<PathBuf>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lobby {
    pub name: String,
    pub address: SocketAddrV4,
    pub directory: PathBuf,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Gamemode {
    #[serde(default)]
    pub persistent: bool,
    pub template: Option<PathBuf>,
    pub directory: Option<PathBuf>,
    pub label: String,
    pub icon: String,
    pub menu_slot: Option<u8>,
    pub max_players: usize,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let path = path
            .canonicalize()
            .with_context(|| format!("opening {}", path.display()))?;
        let base = path.parent().context("config must be inside a directory")?;
        let mut config: Self = toml::from_str(&fs::read_to_string(&path)?)?;
        ensure!(
            *config.bridge.ip() == Ipv4Addr::LOCALHOST && config.bridge.port() != 0,
            "bridge must use 127.0.0.1 and a nonzero port"
        );
        let [first, last] = config.ports;
        ensure!(
            first > 0
                && first <= last
                && last - first < 128
                && !(first..=last).contains(&config.bridge.port()),
            "child ports must be a range of 1–128 ports that excludes the bridge port"
        );
        ensure!(
            (1..=600).contains(&config.idle_timeout_secs),
            "idle timeout must be 1–600 seconds"
        );
        ensure!(
            (1..=60).contains(&config.request_timeout_secs),
            "request timeout must be 1–60 seconds"
        );
        ensure!(
            (1..=60).contains(&config.stop_grace_secs),
            "stop grace must be 1–60 seconds"
        );
        ensure!(
            !config.gamemodes.is_empty(),
            "configure at least one gamemode"
        );

        config.pumpkin_binary = base
            .join(&config.pumpkin_binary)
            .canonicalize()
            .context("Pumpkin executable")?;
        ensure!(
            config.pumpkin_binary.is_file(),
            "Pumpkin executable must be a file"
        );
        config.navigator_binary = base
            .join(&config.navigator_binary)
            .canonicalize()
            .context("navigator plugin binary")?;
        ensure!(
            config.navigator_binary.is_file(),
            "navigator binary must be a file"
        );
        ensure!(!config.lobbies.is_empty(), "configure at least one lobby");
        let mut names = HashSet::new();
        let mut addresses = HashSet::new();
        let mut directories = HashSet::new();
        for lobby in &mut config.lobbies {
            ensure!(
                !lobby.name.is_empty()
                    && lobby.name.len() <= 48
                    && lobby
                        .name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                    && names.insert(lobby.name.clone()),
                "invalid or duplicate lobby name"
            );
            let port = lobby.address.port();
            ensure!(
                *lobby.address.ip() == Ipv4Addr::LOCALHOST
                    && port != 0
                    && port != config.bridge.port()
                    && !(first..=last).contains(&port)
                    && addresses.insert(lobby.address),
                "invalid or duplicate lobby address"
            );
            lobby.directory = base
                .join(&lobby.directory)
                .canonicalize()
                .with_context(|| format!("lobby {} directory", lobby.name))?;
            ensure!(
                lobby.directory.is_dir()
                    && lobby.directory.join("pumpkin.toml").is_file()
                    && directories.insert(lobby.directory.clone()),
                "invalid or duplicate lobby directory"
            );
            let settings: toml::Value =
                toml::from_str(&fs::read_to_string(lobby.directory.join("pumpkin.toml"))?)
                    .with_context(|| format!("lobby {} pumpkin.toml", lobby.name))?;
            let configured = settings
                .get("networking")
                .and_then(|value| value.get("java"))
                .and_then(|value| value.get("address"))
                .and_then(toml::Value::as_str)
                .with_context(|| format!("lobby {} needs networking.java.address", lobby.name))?;
            ensure!(
                configured.parse::<SocketAddrV4>().ok() == Some(lobby.address),
                "lobby {} address must match its pumpkin.toml",
                lobby.name
            );
        }
        let run_directory = base.join(&config.run_directory);
        fs::create_dir_all(&run_directory)?;
        config.run_directory = run_directory.canonicalize()?;
        for (name, mode) in &mut config.gamemodes {
            ensure!(
                (1..=256).contains(&mode.max_players),
                "{name}: max_players must be 1–256"
            );
            ensure!(
                !name.is_empty()
                    && name.len() <= 24
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "invalid gamemode ID {name:?}"
            );
            ensure!(
                mode.persistent == mode.directory.is_some()
                    && mode.persistent != mode.template.is_some(),
                "{name}: persistent modes need directory; temporary modes need template"
            );
            let path = if mode.persistent {
                &mut mode.directory
            } else {
                &mut mode.template
            };
            let path = path.as_mut().context("missing gamemode directory")?;
            *path = base
                .join(&*path)
                .canonicalize()
                .with_context(|| format!("server directory for {name}"))?;
            ensure!(
                path.is_dir() && path.join("pumpkin.toml").is_file(),
                "{name} server directory must contain pumpkin.toml"
            );
            ensure!(
                !config.run_directory.starts_with(&*path)
                    && !path.starts_with(&config.run_directory),
                "{name} server directory and run directory must be separate"
            );
            if mode.persistent {
                ensure!(
                    directories
                        .iter()
                        .all(|other| !path.starts_with(other) && !other.starts_with(&*path)),
                    "{name} persistent directory overlaps another server directory"
                );
                directories.insert(path.clone());
            }
        }
        for (name, mode) in &config.gamemodes {
            if let Some(template) = &mode.template {
                ensure!(
                    directories
                        .iter()
                        .all(|other| !template.starts_with(other) && !other.starts_with(template)),
                    "{name} template overlaps a lobby or persistent server directory"
                );
            }
        }
        config.navigator().layout().map_err(anyhow::Error::msg)?;
        Ok(config)
    }

    pub fn navigator(&self) -> NavigatorConfig {
        NavigatorConfig {
            menu: self.menu.clone(),
            gamemodes: self
                .gamemodes
                .iter()
                .map(|(id, mode)| {
                    (
                        id.clone(),
                        MenuEntry {
                            label: mode.label.clone(),
                            icon: mode.icon.clone(),
                            menu_slot: mode.menu_slot,
                        },
                    )
                })
                .collect(),
        }
    }
}

fn default_navigator_binary() -> PathBuf {
    PathBuf::from(format!(
        "{}pumpkin_dso_navigator{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    ))
}
