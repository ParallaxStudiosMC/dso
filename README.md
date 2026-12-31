# ParallaxDSO

The Rust orchestrator runs independently of Pumpkin, supervises configured lobby processes, and starts disposable minigame servers from templates. A Velocity plugin registers the new backends and moves players to them over a loopback TCP bridge. Run the orchestrator and Velocity on the same host.

## Build

Install Rust 1.100 or newer, the native linker for the server OS, JDK 21 or newer, and Maven. The Rust plugin pins the SDK revision from Pumpkin 0.3.1 and uses that release's native WIT loader. Build against the matching SDK when changing Pumpkin versions. The bridge compiles against the Velocity 3.4 API. For a Minecraft Java 26.4.1 client with Pumpkin 0.3.1, run Velocity 4.4.1 on Java 25. [Velocity 4.4.1 release notes](https://github.com/PaperMC/Velocity/releases/tag/v4.4.1)

```sh
cargo build --locked --release -p pumpkin-dso -p pumpkin-dso-navigator -p pumpkin-dso-autostart
mvn -f velocity-dso-bridge/pom.xml package
```

- On Windows 11, run `target/release/pumpkin-dso.exe` and copy `pumpkin_dso_navigator.dll` into each lobby's `plugins/`.
- On Linux, build for the VPS OS and CPU architecture, run `target/release/pumpkin-dso`, and copy `libpumpkin_dso_navigator.so` into each lobby's `plugins/`.
- On either platform, copy `velocity-dso-bridge/target/velocity-dso-bridge-0.1.0.jar` into Velocity's `plugins/`.

## Draft a release

Push a tag beginning with `v` (for example, `git tag v1.2.0` followed by `git push origin v1.2.0`). GitHub Actions builds x86-64 Windows and Linux archives containing the DSO executable, both Rust plugins, example configuration, and this README. Once both builds succeed, it creates a draft release with GitHub-generated title and notes. Review and publish the draft in GitHub Releases. The Velocity bridge JAR is built separately and is not included in these archives. Push the workflow and desired source changes before tagging; the tag selects the exact revision to build.

## Configure

1. Copy [dso-config.toml](dso-config.toml) to the desired orchestrator config path. Set `pumpkin_binary` to the executable's path and `run_directory` to a writable directory for disposable copies. Relative paths resolve from the DSO config file. Set `PARALLAX_DSO_CONFIG` on the orchestrator when the config is outside its working directory. Set `navigator_binary` to the navigator plugin, which the orchestrator copies to each game.
2. Give each gamemode a complete Pumpkin working directory with its own `pumpkin.toml`, map, and game plugins. Keep the DSO lobby plugin out of the templates. Use compatible, preconverted worlds so the child can boot unattended. Keep template data and plugin outputs within the copied instance directory when configuring relative paths. The orchestrator sets the copied Java listener to a free loopback port, applies `max_players`, enables piped console commands, and disables Bedrock, query, and management listeners.
3. Configure one or more `[[lobbies]]` entries with distinct names, loopback addresses and existing server directories. Each directory needs its own `pumpkin.toml`, world and navigator plugin. Set `[networking.java].address` to the entry's address and configure the piped console with `[commands] use_console = true` and `use_tty = false`. Set up every lobby in Velocity's `[servers]` and `try` list for initial player connections.
4. Configure Velocity modern forwarding in each lobby and game template. Enable `[networking.proxy]` and `[networking.proxy.velocity]` and use Velocity's forwarding secret. Set the same private `PARALLAX_DSO_TOKEN` in the orchestrator and Velocity environments. Use a separate token of 16–256 bytes for this bridge. Its default address is `127.0.0.1:9001`. If you change the port in TOML, set `PARALLAX_DSO_PORT` on Velocity to match.

For a persistent gamemode, use `persistent = true` and `directory = "../servers/survival"` in its gamemode section instead of `template`. The directory must be an existing, stopped Pumpkin server with `pumpkin.toml` and its world. The DSO runs directly in that directory and retains it after idle shutdown, including world and player files. Only one instance of each persistent world can run; when full, further join requests fail until space is available. Do not run that server separately while the DSO manages it. The DSO updates its `pumpkin.toml` listener and console settings and installs its navigator plugin and menu configuration. Stop the server before making a backup or changing its files.

Start the orchestrator once, then start Velocity. The orchestrator starts each configured lobby and restarts it after a crash with increasing delays when it repeatedly fails. Velocity sends players to another ready lobby when available. With one lobby, it waits up to 20 seconds for that lobby to restart. Players already in a game remain there. Type `stop` in the orchestrator console for a graceful shutdown.

## Start the DSO with Pumpkin

To start Pumpkin directly, install the autostart plugin in the lobby's `plugins/` folder. Use `pumpkin_dso_autostart.dll` on Windows and `libpumpkin_dso_autostart.so` on Linux. Set the following in the DSO configuration, with paths relative to that file.

```toml
[parallax-dso-autostart]
enabled = true
executable = "pumpkin-dso.exe"
token_file = "dso-token.txt"
```

Use the Linux executable name on Linux. Put the same private bridge token used by Velocity in the token file, or provide it through `PARALLAX_DSO_TOKEN` when starting Pumpkin. Start Pumpkin from a directory listed in `[[lobbies]]`, with the configuration at `plugins/dso-config.toml`, or set `PARALLAX_DSO_CONFIG` to its path. Autostart is enabled when the section is omitted, and its default executable is beside the config.

When Pumpkin starts, the plugin starts the standalone DSO and hands it the running lobby. The DSO supervises that lobby and restarts it after a crash. A clean shutdown of the Pumpkin process that started the DSO asks the DSO to stop. An already running DSO is reused. Startup errors and DSO output are written to `plugins/parallax-dso-autostart.log`. Set `enabled = false` to start the DSO separately.

[Pumpkin proxy configuration](https://docs.pumpkinmc.org/config/proxy) · [Pumpkin console setup](https://docs.pumpkinmc.org/admin/server-hosters) · [Velocity 3.4 API](https://jd.papermc.io/velocity/3.4.0/)

## Use

In `lobby-1`, players right-click the **Game Menu** compass in hotbar slot 1 to open the chest menu. Game servers use `/lobby` to return players to `lobby-1`. If the compass slot is occupied, the navigator moves the original item to an available inventory slot. A full inventory keeps the original item until space becomes available.

Edit `[menu]` in `dso-config.toml` to change the title, `compass_name`, `compass_slot` (1–9), or number of chest rows (1–6). Edit `[menu.lobby]` and the `label`, `icon`, and optional `menu_slot` in each gamemode to configure the buttons. Chest slots count from zero at the upper-left corner. Unassigned buttons fill available slots. Restart the lobby and let managed instances restart to apply changes.

Set `rows = 3` for a 27-slot single chest or `rows = 6` for a 54-slot double chest. Titles, compass names, and button labels support Minecraft legacy formatting codes with `&`, for example `title = "&bGame &lMenu"` and `label = "&aBridge"`; `&r` resets formatting. Set `enabled = false` under `[menu]` to disable the built-in compass and menu when using another GUI. `/dsojoin` remains available, and previously issued DSO compasses are removed when players join.

Players and NPCs can use `/dsojoin <gamemode>`, such as `/dsojoin bridge`. For an NPC click, configure the NPC to execute the command as the interacting player. `/dsojoin lobby` returns the player to `lobby-1`. The navigator accepts the command on Pumpkin as well, so an NPC plugin that dispatches commands locally can forward the request to Velocity.

When a server disconnects a player, Velocity tries to send them to a healthy lobby and shows the instance name and kick reason in chat. If the connection drops without a kick packet, it shows a short connection-loss message. Keep `failover-on-unexpected-server-disconnect = true` under `[advanced]` in `velocity.toml` so Velocity can recover abrupt connection losses. [Velocity configuration reference](https://docs.papermc.io/velocity/configuration/)

Requests reuse a registered server with room. Concurrent requests queue behind a single boot for that gamemode until the first backend becomes ready. If there are more players than seats, the overflow can then provision another backend.

Velocity reports connected players and outstanding bridge transfers once per second. Once an instance has been empty for `idle_timeout_secs`, Velocity closes it to new connections, returns remaining players to a healthy lobby, and confirms the unregister operation. The orchestrator sends `stop` to the child console, falls back to a process kill after `stop_grace_secs`, and deletes the disposable server directory after exit. Reaping waits for fresh occupancy data and a Velocity acknowledgement.

The orchestrator uses TCP readiness and occupied slots to decide whether a backend can accept a join. Round or match state inside a gamemode remains the responsibility of that gamemode's plugin. A clean shutdown attempts to drain players first, then stops all managed children. After a hard host kill, check for orphaned processes and run directories before restarting.
