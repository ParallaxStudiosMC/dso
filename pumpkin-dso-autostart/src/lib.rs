use pumpkin_plugin_api::{Context, Plugin, PluginMetadata, register_plugin};
use serde::Deserialize;
use std::{
    env, fs,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddrV4, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

struct Autostart {
    owner: Mutex<Option<Owner>>,
}

enum Owner {
    Child(Child),
    Restarted { bridge: SocketAddrV4, token: String },
}

#[derive(Deserialize)]
struct Config {
    bridge: SocketAddrV4,
    lobbies: Vec<Lobby>,
    #[serde(default, rename = "parallax-dso-autostart")]
    autostart: Settings,
}

#[derive(Deserialize)]
struct Lobby {
    name: String,
    directory: PathBuf,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    enabled: bool,
    executable: PathBuf,
    token_file: Option<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            executable: PathBuf::from(format!("pumpkin-dso{}", env::consts::EXE_SUFFIX)),
            token_file: None,
        }
    }
}

impl Plugin for Autostart {
    fn new() -> Self {
        Self {
            owner: Mutex::new(None),
        }
    }

    fn metadata(&self) -> PluginMetadata {
        PluginMetadata {
            name: "parallax-dso-autostart".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            authors: vec!["Parallax Network".into()],
            description: "Starts and stops the standalone ParallaxDSO".into(),
            dependencies: vec![],
            permissions: vec![],
        }
    }

    async fn on_load(&self, _context: Context) -> pumpkin_plugin_api::Result<()> {
        if env::var_os("PARALLAX_DSO_MANAGED").is_some()
            && env::var_os("PARALLAX_DSO_AUTOSTART_OWNER").is_none()
        {
            return Ok(());
        }
        self.start()
            .map_err(|error| format!("ParallaxDSO autostart: {error}"))
    }

    async fn on_unload(&self, _context: Context) -> pumpkin_plugin_api::Result<()> {
        let owner = self
            .owner
            .lock()
            .map_err(|_| "autostart lock failed")?
            .take();
        if let Some(Owner::Child(mut child)) = owner {
            if let Some(stdin) = child.stdin.as_mut() {
                stdin
                    .write_all(b"stop\n")
                    .map_err(|error| error.to_string())?;
            }
            let deadline = Instant::now() + Duration::from_secs(45);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(100))
                    }
                    Ok(None) => return Err("ParallaxDSO shutdown timed out".into()),
                    Err(error) => return Err(error.to_string()),
                }
            }
        } else if let Some(Owner::Restarted { bridge, token }) = owner {
            // The DSO might already be stopping its managed lobby.
            let _ = request(bridge, &token, "stop", "stop-ok");
        }
        Ok(())
    }
}

impl Autostart {
    fn start(&self) -> Result<(), Box<dyn std::error::Error>> {
        let path = env::var_os("PARALLAX_DSO_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("plugins/dso-config.toml"))
            .canonicalize()?;
        let config: Config = toml::from_str(&fs::read_to_string(&path)?)?;
        if !config.autostart.enabled {
            return Ok(());
        }
        if !config.bridge.ip().is_loopback() {
            return Err("bridge must use a loopback address".into());
        }
        let base = path.parent().ok_or("config has no parent")?;
        let cwd = env::current_dir()?.canonicalize()?;
        let lobby = config
            .lobbies
            .iter()
            .find(|lobby| {
                base.join(&lobby.directory)
                    .canonicalize()
                    .is_ok_and(|directory| directory == cwd)
            })
            .ok_or("this Pumpkin directory is not listed in [[lobbies]]")?;
        let token = match env::var("PARALLAX_DSO_TOKEN") {
            Ok(token) => token,
            Err(_) => {
                let file = config
                    .autostart
                    .token_file
                    .as_ref()
                    .ok_or("set PARALLAX_DSO_TOKEN or parallax-dso-autostart.token_file")?;
                fs::read_to_string(base.join(file))?.trim().to_owned()
            }
        };
        if !(16..=256).contains(&token.len()) || token.trim().is_empty() {
            return Err("DSO token must contain 16–256 bytes".into());
        }
        if env::var_os("PARALLAX_DSO_AUTOSTART_OWNER").is_some() {
            *self.owner.lock().map_err(|_| "autostart lock failed")? = Some(Owner::Restarted {
                bridge: config.bridge,
                token,
            });
            return Ok(());
        }
        let lock = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(base.join("parallax-dso-autostart.lock"))?;
        lock.lock()?;
        if probe(config.bridge, &token)? {
            return Ok(());
        }
        let executable = base.join(&config.autostart.executable).canonicalize()?;
        if !Path::new(&executable).is_file() {
            return Err("DSO executable must be a file".into());
        }
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("plugins/parallax-dso-autostart.log")?;
        let mut command = Command::new(executable);
        command
            .current_dir(base)
            .env("PARALLAX_DSO_CONFIG", &path)
            .env("PARALLAX_DSO_TOKEN", &token)
            .env("PARALLAX_DSO_BOOTSTRAP_LOBBY", &lobby.name)
            .env("PARALLAX_DSO_BOOTSTRAP_PID", std::process::id().to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log));
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000 | 0x0000_0200);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn()?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if probe(config.bridge, &token)? {
                *self.owner.lock().map_err(|_| "autostart lock failed")? =
                    Some(Owner::Child(child));
                return Ok(());
            }
            if let Some(status) = child.try_wait()? {
                return Err(format!("DSO exited during startup: {status}").into());
            }
            if Instant::now() >= deadline {
                if let Some(stdin) = child.stdin.as_mut() {
                    let _ = stdin.write_all(b"stop\n");
                }
                return Err("DSO did not start within 10 seconds".into());
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

fn probe(address: SocketAddrV4, token: &str) -> Result<bool, Box<dyn std::error::Error>> {
    request(address, token, "probe", "probe-ok")
}

fn request(
    address: SocketAddrV4,
    token: &str,
    action: &str,
    expected: &str,
) -> Result<bool, Box<dyn std::error::Error>> {
    let mut stream = match TcpStream::connect_timeout(&address.into(), Duration::from_millis(250)) {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::TimedOut
            ) =>
        {
            return Ok(false);
        }
        Err(error) => return Err(error.into()),
    };
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let request = serde_json::json!({ "action": action, "token": token });
    writeln!(stream, "{request}")?;
    let mut response = String::new();
    BufReader::new(stream).take(1024).read_line(&mut response)?;
    let response: serde_json::Value = serde_json::from_str(&response)?;
    if response.get("action").and_then(serde_json::Value::as_str) == Some(expected) {
        Ok(true)
    } else {
        Err("bridge address is not a matching ParallaxDSO".into())
    }
}

register_plugin!(Autostart);
