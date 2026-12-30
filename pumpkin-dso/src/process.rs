use crate::config::{Config, Gamemode};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs,
    net::{Ipv4Addr, TcpListener},
    path::Path,
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    io::AsyncWriteExt,
    net::TcpStream,
    process::{Child, Command},
    sync::watch,
    time::{Instant, sleep, timeout},
};
use toml::Value;

pub struct InstanceProcess {
    pub child: Child,
    directory: TempDir,
}

pub async fn launch(
    config: Arc<Config>,
    mode: Gamemode,
    reservation: TcpListener,
    deadline: Instant,
    mut shutdown: watch::Receiver<bool>,
) -> Result<InstanceProcess> {
    let port = reservation.local_addr()?.port();
    let setup = config.clone();
    let directory = tokio::task::spawn_blocking(move || prepare(&setup, &mode, port)).await??;
    ensure!(
        !*shutdown.borrow() && Instant::now() < deadline,
        "boot cancelled or template copy exceeded startup deadline"
    );
    let mut command = Command::new(&config.pumpkin_binary);
    command
        .current_dir(directory.path())
        .env_remove("PARALLAX_DSO_TOKEN")
        .env_remove("PARALLAX_DSO_CONFIG")
        .env_remove("PARALLAX_DSO_BOOTSTRAP_LOBBY")
        .env_remove("PARALLAX_DSO_BOOTSTRAP_PID")
        .env_remove("PARALLAX_DSO_AUTOSTART_OWNER")
        .env("PARALLAX_DSO_MANAGED", "1")
        .stdin(Stdio::piped())
        .kill_on_drop(true);
    drop(reservation);
    let child = command.spawn().context("launching Pumpkin")?;
    let mut process = InstanceProcess { child, directory };
    let readiness = async {
        loop {
            if let Some(status) = process.child.try_wait()? {
                bail!("Pumpkin exited before binding: {status}");
            }
            if matches!(
                timeout(
                    Duration::from_millis(100),
                    TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                )
                .await,
                Ok(Ok(_))
            ) {
                ensure!(
                    process.child.try_wait()?.is_none(),
                    "Pumpkin exited while binding"
                );
                return Ok(());
            }
            sleep(Duration::from_millis(50)).await;
        }
    };
    let result = tokio::select! {
        _ = shutdown.changed() => Err(anyhow::anyhow!("startup cancelled")),
        result = tokio::time::timeout_at(deadline, readiness) =>
            result.context("Pumpkin did not bind before the startup deadline").and_then(|result| result),
    };
    if let Err(error) = result {
        process
            .stop(Duration::from_secs(config.stop_grace_secs))
            .await;
        return Err(error);
    }
    Ok(process)
}

impl InstanceProcess {
    pub async fn stop(mut self, grace: Duration) {
        let graceful = async {
            if let Some(mut stdin) = self.child.stdin.take() {
                stdin.write_all(b"stop\n").await?;
            }
            self.child.wait().await
        };
        if !matches!(timeout(grace, graceful).await, Ok(Ok(_)))
            && let Err(error) = self.child.kill().await
        {
            let directory = self.directory.keep();
            tracing::error!(%error, path = %directory.display(), "Could not stop child; retained run directory");
            return;
        }
        if let Err(error) = self.directory.close() {
            tracing::warn!(%error, "Could not remove run directory");
        }
    }
}

fn prepare(config: &Config, mode: &Gamemode, port: u16) -> Result<TempDir> {
    let directory = tempfile::Builder::new()
        .prefix("parallax-")
        .tempdir_in(&config.run_directory)?;
    copy_tree(&mode.template, directory.path())?;
    let plugins = directory.path().join("plugins");
    fs::create_dir_all(&plugins)?;
    let binary_name = config
        .navigator_binary
        .file_name()
        .context("navigator binary filename")?;
    fs::copy(&config.navigator_binary, plugins.join(binary_name))?;
    fs::write(
        plugins.join("dso-menu.toml"),
        toml::to_string_pretty(&config.navigator())?,
    )?;
    let path = directory.path().join("pumpkin.toml");
    let mut settings: toml::Table = toml::from_str(&fs::read_to_string(&path)?)?;
    let networking = section(&mut settings, "networking")?;
    let java = section(networking, "java")?;
    java.insert("enabled".into(), Value::Boolean(true));
    java.insert(
        "max_players".into(),
        Value::Integer(mode.max_players as i64),
    );
    java.insert("address".into(), Value::String(format!("127.0.0.1:{port}")));
    for listener in ["bedrock", "query", "management"] {
        section(networking, listener)?.insert("enabled".into(), Value::Boolean(false));
    }
    let commands = section(&mut settings, "commands")?;
    commands.insert("use_console".into(), Value::Boolean(true));
    commands.insert("use_tty".into(), Value::Boolean(false));
    fs::write(path, toml::to_string_pretty(&settings)?)?;
    Ok(directory)
}

fn section<'a>(table: &'a mut toml::Table, key: &str) -> Result<&'a mut toml::Table> {
    table
        .entry(key.to_owned())
        .or_insert_with(|| Value::Table(toml::Table::new()))
        .as_table_mut()
        .with_context(|| format!("{key} must be a TOML table"))
}

fn copy_tree(source: &Path, destination: &Path) -> Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        let metadata = fs::symlink_metadata(entry.path())?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            ensure!(
                metadata.file_attributes() & 0x400 == 0,
                "template contains a reparse point: {}",
                entry.path().display()
            );
        }
        if metadata.is_dir() {
            fs::create_dir(&target)?;
            copy_tree(&entry.path(), &target)?;
        } else if metadata.is_file() {
            fs::copy(entry.path(), target)?;
        } else {
            bail!("unsupported template entry: {}", entry.path().display());
        }
    }
    Ok(())
}
