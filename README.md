# ParallaxDSO

A native Pumpkin lobby plugin starts disposable minigame servers from templates. A Velocity plugin registers the new backends and moves players to them over a loopback TCP bridge. Both plugins run on the same host.

## Build

Install Rust 1.100 or newer, the native linker for the server OS, JDK 21 or newer, and Maven. The Rust plugin pins the SDK revision from Pumpkin 0.3.1 and uses that release's native WIT loader. Build against the matching SDK when changing Pumpkin versions. The bridge compiles against the Velocity 3.4 API. For a Minecraft Java 26.4.1 client with Pumpkin 0.3.1, run Velocity 4.4.1 on Java 25. [Velocity 4.4.1 release notes](https://github.com/PaperMC/Velocity/releases/tag/v4.4.1)

```sh
cargo build --locked --release -p pumpkin-dso -p pumpkin-dso-navigator
mvn -f velocity-dso-bridge/pom.xml package
```

- On Windows 11, copy `pumpkin_dso.dll` and `pumpkin_dso_navigator.dll` from `target/release/` into `lobby-1/plugins/`.
- On Linux, build for the VPS OS and CPU architecture and copy `libpumpkin_dso.so` and `libpumpkin_dso_navigator.so` from `target/release/` into `lobby-1/plugins/`.
- On either platform, copy `velocity-dso-bridge/target/velocity-dso-bridge-0.1.0.jar` into Velocity's `plugins/`.

## Configure

1. Copy [dso-config.toml](dso-config.toml) to `lobby-1/plugins/dso-config.toml`. Set `pumpkin_binary` to the executable's path and `run_directory` to a writable directory for disposable copies. Use `../bin/pumpkin.exe` on Windows or `../bin/pumpkin` on Linux if following the sample layout. Relative paths resolve from the DSO config file. Set `PARALLAX_DSO_CONFIG` on the lobby to use a different location.
2. Give each gamemode a complete Pumpkin working directory with its own `pumpkin.toml`, map, and game plugins. Keep the DSO lobby plugin out of the templates. Use compatible, preconverted worlds so the child can boot unattended. Keep template data and plugin outputs within the copied instance directory when configuring relative paths. The orchestrator sets the copied Java listener to a free loopback port, applies `max_players`, enables piped console commands, and disables Bedrock, query, and management listeners.
3. Configure Velocity modern forwarding in the lobby and each template. In Pumpkin, enable `[networking.proxy]` and `[networking.proxy.velocity]` and set the forwarding secret to match Velocity's. Register the permanent `lobby-1` in Velocity and put it in the proxy's initial-server list. Velocity discovers the disposable backends through the bridge.
4. Set the same private `PARALLAX_DSO_TOKEN` in the lobby and Velocity service environments. Use a separate token of 16–256 bytes for this bridge. Its default address is `127.0.0.1:9001`. If you change the port in TOML, set `PARALLAX_DSO_PORT` on Velocity to match.

[Pumpkin proxy configuration](https://docs.pumpkinmc.org/config/proxy) · [Pumpkin console setup](https://docs.pumpkinmc.org/admin/server-hosters) · [Velocity 3.4 API](https://jd.papermc.io/velocity/3.4.0/)

## Use

In `lobby-1`, players right-click the **Game Menu** compass in hotbar slot 1 to open the chest menu. Game servers use `/lobby` to return players to `lobby-1`. If the compass slot is occupied, the navigator moves the original item to an available inventory slot. A full inventory keeps the original item until space becomes available.

Edit `[menu]` in `dso-config.toml` to change the title, `compass_name`, `compass_slot` (1–9), or number of chest rows (1–6). Edit `[menu.lobby]` and the `label`, `icon`, and optional `menu_slot` in each gamemode to configure the buttons. Chest slots count from zero at the upper-left corner. Unassigned buttons fill available slots. Restart the lobby and let managed instances restart to apply changes.

Players and NPCs can use `/dsojoin <gamemode>`, such as `/dsojoin bridge`. For an NPC click, configure the NPC to execute the command as the interacting player. `/dsojoin lobby` returns the player to `lobby-1`. The navigator accepts the command on Pumpkin as well, so an NPC plugin that dispatches commands locally can forward the request to Velocity.

When an active game disconnects a player, Velocity tries to send them to `lobby-1` and shows the instance name and kick reason in chat. If the connection drops without a kick packet, it shows a short connection-loss message. Keep `failover-on-unexpected-server-disconnect = true` under `[advanced]` in `velocity.toml` so Velocity can recover abrupt connection losses. [Velocity configuration reference](https://docs.papermc.io/velocity/configuration/)

Requests reuse a registered server with room. Concurrent requests queue behind a single boot for that gamemode until the first backend becomes ready. If there are more players than seats, the overflow can then provision another backend.

Velocity reports connected players and outstanding bridge transfers once per second. Once an instance has been empty for `idle_timeout_secs`, Velocity closes it to new connections, returns remaining players to `lobby-1`, and confirms the unregister operation. Pumpkin then sends `stop` to the child console, falls back to a process kill after `stop_grace_secs`, and deletes the disposable server directory after exit. Reaping waits for fresh occupancy data and a Velocity acknowledgement. Use the lobby console's `stop` command to unload the plugin and clean up its children.

The orchestrator uses TCP readiness and occupied slots to decide whether a backend can accept a join. Round or match state inside a gamemode remains the responsibility of that gamemode's plugin. A clean shutdown attempts to drain players first, then stops all managed children. After a hard host kill, check for orphaned processes and run directories before restarting.
