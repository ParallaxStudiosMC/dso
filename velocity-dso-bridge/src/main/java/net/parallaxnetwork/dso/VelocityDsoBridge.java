package net.parallaxnetwork.dso;

import static net.parallaxnetwork.dso.BridgeConnection.message;

import com.google.gson.JsonElement;
import com.google.gson.JsonObject;
import com.google.inject.Inject;
import com.velocitypowered.api.command.SimpleCommand;
import com.velocitypowered.api.event.Subscribe;
import com.velocitypowered.api.event.EventTask;
import com.velocitypowered.api.event.connection.PluginMessageEvent;
import com.velocitypowered.api.event.player.KickedFromServerEvent;
import com.velocitypowered.api.event.player.ServerPreConnectEvent;
import com.velocitypowered.api.event.proxy.ProxyInitializeEvent;
import com.velocitypowered.api.event.proxy.ProxyShutdownEvent;
import com.velocitypowered.api.plugin.Plugin;
import com.velocitypowered.api.proxy.Player;
import com.velocitypowered.api.proxy.ProxyServer;
import com.velocitypowered.api.proxy.ServerConnection;
import com.velocitypowered.api.proxy.messages.MinecraftChannelIdentifier;
import com.velocitypowered.api.proxy.server.RegisteredServer;
import com.velocitypowered.api.proxy.server.ServerInfo;
import com.velocitypowered.api.scheduler.ScheduledTask;
import java.net.InetSocketAddress;
import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.util.HashSet;
import java.util.List;
import java.util.Set;
import java.util.UUID;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import net.kyori.adventure.text.Component;
import org.slf4j.Logger;

@Plugin(id = "velocity-dso-bridge", name = "Velocity DSO Bridge", version = "0.1.0")
public final class VelocityDsoBridge {
    private static final String LOBBY = "lobby-1";
    private static final MinecraftChannelIdentifier NAVIGATOR =
        MinecraftChannelIdentifier.from("parallax:dso_join");
    private final ProxyServer proxy;
    private final Logger logger;
    private final ConcurrentHashMap<String, Backend> backends = new ConcurrentHashMap<>();
    private final ConcurrentHashMap<String, Lobby> lobbies = new ConcurrentHashMap<>();
    private final ConcurrentHashMap<UUID, Long> queuedCommands = new ConcurrentHashMap<>();
    private final AtomicBoolean stopping = new AtomicBoolean();
    private volatile BridgeConnection bridge;
    private volatile long requestTimeoutMillis = 8_000;
    private ScheduledTask telemetry;

    @Inject
    public VelocityDsoBridge(ProxyServer proxy, Logger logger) {
        this.proxy = proxy;
        this.logger = logger;
    }

    @Subscribe
    public void initialize(ProxyInitializeEvent event) {
        var commands = proxy.getCommandManager();
        commands.register(commands.metaBuilder("lobby").plugin(this).build(), (SimpleCommand) invocation -> {
            if (invocation.source() instanceof Player player && invocation.arguments().length == 0) {
                returnToLobby(player);
            } else {
                invocation.source().sendMessage(Component.text("Usage: /lobby"));
            }
        });
        String token = System.getenv("PARALLAX_DSO_TOKEN");
        int tokenBytes = token == null ? 0 : token.getBytes(StandardCharsets.UTF_8).length;
        if (token == null || token.isBlank() || tokenBytes < 16 || tokenBytes > 256) {
            logger.error("Set PARALLAX_DSO_TOKEN to the token used by the Pumpkin lobby");
            return;
        }
        int port;
        try {
            port = Integer.parseInt(System.getenv().getOrDefault("PARALLAX_DSO_PORT", "9001"));
            if (port < 1 || port > 65535) {
                throw new NumberFormatException("outside the TCP port range");
            }
        } catch (NumberFormatException error) {
            logger.error("PARALLAX_DSO_PORT must be a valid TCP port");
            return;
        }
        bridge = new BridgeConnection(port, token, this::received, logger);
        bridge.start();
        proxy.getChannelRegistrar().register(NAVIGATOR);
        commands.register(commands.metaBuilder("dsojoin").plugin(this).build(), (SimpleCommand) invocation -> {
            if (invocation.source() instanceof Player player && invocation.arguments().length == 1) {
                requestGame(player, invocation.arguments()[0]);
            } else {
                invocation.source().sendMessage(Component.text("Usage: /dsojoin <gamemode|lobby>"));
            }
        });
        telemetry = proxy.getScheduler().buildTask(this, this::reportOccupancy)
            .repeat(Duration.ofSeconds(1)).schedule();
    }

    public void requestGame(Player player, String gamemode) {
        if (!gamemode.matches("[a-z0-9-]{1,24}")) {
            player.sendMessage(Component.text("Enter a valid gamemode ID."));
            return;
        }
        if (gamemode.equals("lobby")) {
            returnToLobby(player);
            return;
        }
        UUID id = player.getUniqueId();
        if (queuedCommands.putIfAbsent(id, System.nanoTime()) != null) {
            player.sendMessage(Component.text("You already have a game request pending."));
            return;
        }
        JsonObject request = message("spawn");
        request.addProperty("gamemode", gamemode);
        request.addProperty("uuid", id.toString());
        if (send(request)) {
            player.sendMessage(Component.text("Looking for a game…"));
        } else {
            queuedCommands.remove(id);
            player.sendMessage(Component.text("The game server bridge is unavailable."));
        }
    }

    @Subscribe
    public void navigatorRequest(PluginMessageEvent event) {
        if (!NAVIGATOR.equals(event.getIdentifier())) {
            return;
        }
        event.setResult(PluginMessageEvent.ForwardResult.handled());
        if (!(event.getSource() instanceof ServerConnection source)
            || source.getPlayer().getCurrentServer().orElse(null) != source
            || event.getData().length == 0 || event.getData().length > 24) {
            return;
        }
        requestGame(source.getPlayer(), new String(event.getData(), StandardCharsets.US_ASCII));
    }

    private void returnToLobby(Player player) {
        if (queuedCommands.containsKey(player.getUniqueId())) {
            player.sendMessage(Component.text("You already have a game request pending."));
            return;
        }
        if (player.getCurrentServer().map(connection ->
            lobbies.containsKey(connection.getServerInfo().getName())).orElse(false)) {
            player.sendMessage(Component.text("You are already in the lobby."));
            return;
        }
        RegisteredServer lobby = availableLobby(null);
        if (lobby == null) {
            player.sendMessage(Component.text("The lobby is unavailable."));
            return;
        }
        connect(player, lobby).completeOnTimeout(false, requestTimeoutMillis, TimeUnit.MILLISECONDS)
            .thenAccept(ok -> {
                if (!ok) {
                    player.sendMessage(Component.text("Could not connect to the lobby. Try again shortly."));
                }
            });
    }

    @Subscribe
    public void preConnect(ServerPreConnectEvent event) {
        Backend target = backends.get(event.getOriginalServer().getServerInfo().getName());
        if (target != null && target.draining.get()) {
            event.setResult(ServerPreConnectEvent.ServerResult.denied());
        }
    }

    @Subscribe
    public EventTask onBackendKick(KickedFromServerEvent event) {
        if (event.kickedDuringServerConnect()) {
            return null;
        }
        String failed = event.getServer().getServerInfo().getName();
        Lobby failedLobby = lobbies.get(failed);
        // A kick packet applies to this player, not the health of the backend.
        // Preserve the supervisor's readiness state for everyone else.
        if (failedLobby != null && event.getServerKickReason().isPresent()) {
            RegisteredServer alternative = availableLobby(failed);
            if (alternative != null) {
                event.setResult(KickedFromServerEvent.RedirectPlayer.create(
                    alternative, event.getServerKickReason().orElse(Component.empty())));
            }
            return null;
        }
        if (failedLobby != null) {
            failedLobby.ready.set(false);
        }
        return EventTask.async(() -> {
            long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(20);
            RegisteredServer lobby;
            do {
                lobby = availableLobby(failedLobby == null ? null : failed);
                if (lobby == null && failedLobby != null && failedLobby.ready.get()) {
                    lobby = availableLobby(null);
                }
                if (lobby != null && (failedLobby == null
                    || !lobby.getServerInfo().getName().equals(failed)
                    || failedLobby.ready.get())) {
                    break;
                }
                try {
                    Thread.sleep(100);
                } catch (InterruptedException interrupted) {
                    Thread.currentThread().interrupt();
                    return;
                }
            } while (!stopping.get() && System.nanoTime() < deadline);
            if (lobby == null || (failedLobby != null && !failedLobby.ready.get()
                && lobby.getServerInfo().getName().equals(failed))) {
                return;
            }
            Component reason = event.getServerKickReason().orElseGet(
                () -> Component.text("The server disconnected unexpectedly."));
            Component message = Component.text("You were kicked from "
                + event.getServer().getServerInfo().getName() + ": ").append(reason);
            event.setResult(KickedFromServerEvent.RedirectPlayer.create(lobby, message));
        });
    }

    private RegisteredServer availableLobby(String excluded) {
        return lobbies.entrySet().stream()
            .filter(entry -> entry.getValue().ready.get() && !entry.getKey().equals(excluded))
            .sorted(java.util.Map.Entry.comparingByKey())
            .map(entry -> entry.getValue().server)
            .findFirst().orElse(null);
    }

    private void received(JsonObject command) {
        if (stopping.get()) {
            return;
        }
        switch (command.get("action").getAsString()) {
            case "sync" -> {
                if (command.has("request_timeout_ms")) {
                    requestTimeoutMillis = Math.clamp(command.get("request_timeout_ms").getAsLong(), 1_000, 60_000);
                }
                Set<String> alive = new HashSet<>();
                command.getAsJsonArray("names").forEach(name -> alive.add(name.getAsString()));
                backends.keySet().stream().filter(name -> !alive.contains(name))
                    .forEach(name -> unregister(name, false));
            }
            case "register" -> register(command.get("name").getAsString(), command.get("port").getAsInt());
            case "lobbies" -> updateLobbies(command);
            case "unregister" -> unregister(command.get("name").getAsString(),
                command.has("exited") && command.get("exited").getAsBoolean());
            case "transfer" -> transfer(command);
            case "error" -> {
                String reason = command.get("message").getAsString();
                for (JsonElement uuid : command.getAsJsonArray("uuids")) {
                    UUID id = UUID.fromString(uuid.getAsString());
                    queuedCommands.remove(id);
                    notifyPlayer(id, reason);
                }
            }
            default -> logger.warn("Unknown DSO bridge action");
        }
    }

    private void updateLobbies(JsonObject command) {
        Set<String> names = new HashSet<>();
        for (JsonElement value : command.getAsJsonArray("servers")) {
            JsonObject info = value.getAsJsonObject();
            String name = info.get("name").getAsString();
            int port = info.get("port").getAsInt();
            if (!name.matches("[a-z0-9-]{1,48}") || port < 1 || port > 65535) {
                continue;
            }
            names.add(name);
            var address = new InetSocketAddress("127.0.0.1", port);
            Lobby known = lobbies.get(name);
            if (known == null) {
                RegisteredServer server = proxy.getServer(name).orElse(null);
                if (server == null) {
                    try {
                        server = proxy.registerServer(new ServerInfo(name, address));
                    } catch (RuntimeException error) {
                        logger.warn("Could not register lobby {}", name, error);
                        continue;
                    }
                }
                if (!server.getServerInfo().getAddress().equals(address)) {
                    logger.error("Lobby {} has a conflicting proxy address", name);
                    continue;
                }
                known = new Lobby(server);
                lobbies.put(name, known);
            }
            known.ready.set(info.get("ready").getAsBoolean());
        }
        lobbies.keySet().removeIf(name -> !names.contains(name));
    }

    private void register(String name, int port) {
        boolean ok = false;
        if (name.matches("dso-[a-z0-9-]{1,57}") && port > 0 && port <= 65535) {
            var address = new InetSocketAddress("127.0.0.1", port);
            Backend existing = backends.get(name);
            if (existing != null) {
                ok = existing.server.getServerInfo().getAddress().equals(address)
                    && proxy.getServer(name).filter(server -> server == existing.server).isPresent();
            } else if (proxy.getServer(name).isEmpty()) {
                try {
                    var server = proxy.registerServer(new ServerInfo(name, address));
                    backends.put(name, new Backend(server));
                    ok = true;
                } catch (RuntimeException error) {
                    logger.warn("Could not register DSO backend {}", name, error);
                }
            }
        }
        acknowledge("registered", name, ok);
    }

    private void transfer(JsonObject command) {
        Backend backend = backends.get(command.get("target").getAsString());
        long timeout = command.has("timeout_ms") ? command.get("timeout_ms").getAsLong() : 8_000;
        long timeoutMillis = Math.clamp(timeout, 100, 60_000);
        for (JsonElement uuid : command.getAsJsonArray("uuids")) {
            UUID id = UUID.fromString(uuid.getAsString());
            queuedCommands.remove(id);
            proxy.getPlayer(id).ifPresent(player -> {
                if (backend == null || backend.draining.get()) {
                    player.sendMessage(Component.text("The game server is no longer accepting players."));
                    return;
                }
                backend.inFlight.incrementAndGet();
                var connection = connect(player, backend.server);
                connection.whenComplete((ok, error) -> backend.inFlight.decrementAndGet());
                connection.copy().completeOnTimeout(false, timeoutMillis, TimeUnit.MILLISECONDS)
                    .whenComplete((ok, error) -> {
                        if (error != null || !Boolean.TRUE.equals(ok)) {
                            player.sendMessage(Component.text("Could not connect to the game server. Try again shortly."));
                        }
                    });
            });
        }
    }

    private void unregister(String name, boolean exited) {
        Backend backend = backends.get(name);
        if (backend == null) {
            acknowledge("unregistered", name, true);
            return;
        }
        // Velocity handles disconnected players through KickedFromServerEvent.
        if (exited) {
            finishDrain(name, backend, true);
            return;
        }
        if (backend.draining.compareAndSet(false, true)) {
            // Let Velocity finish any handoffs already in progress before draining.
            long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(8);
            scheduleEvacuation(name, backend, deadline);
        }
    }

    private void scheduleEvacuation(String name, Backend backend, long deadline) {
        proxy.getScheduler().buildTask(this, () -> evacuate(name, backend, deadline))
            .delay(Duration.ofMillis(200)).schedule();
    }

    private void evacuate(String name, Backend backend, long deadline) {
        if (stopping.get() || backends.get(name) != backend) {
            return;
        }
        if (backend.inFlight.get() != 0) {
            if (System.nanoTime() < deadline) {
                scheduleEvacuation(name, backend, deadline);
            } else {
                finishDrain(name, backend, false);
            }
            return;
        }
        List<Player> players = List.copyOf(backend.server.getPlayersConnected());
        if (players.isEmpty()) {
            finishDrain(name, backend, true);
            return;
        }
        RegisteredServer lobby = availableLobby(null);
        if (lobby == null) {
            logger.warn("Cannot drain {} because {} is unavailable", name, LOBBY);
            finishDrain(name, backend, false);
            return;
        }
        var moves = players.stream()
            .map(player -> connect(player, lobby).completeOnTimeout(false, 8_000, TimeUnit.MILLISECONDS))
            .toList();
        CompletableFuture.allOf(moves.toArray(CompletableFuture[]::new))
            .whenComplete((result, error) -> finishDrain(name, backend,
                error == null && backend.server.getPlayersConnected().isEmpty()));
    }

    private CompletableFuture<Boolean> connect(Player player, RegisteredServer server) {
        try {
            return player.createConnectionRequest(server).connect()
                .thenApply(result -> result.isSuccessful()
                    || player.getCurrentServer().map(connection -> connection.getServer() == server).orElse(false))
                .exceptionally(error -> false);
        } catch (RuntimeException error) {
            return CompletableFuture.completedFuture(false);
        }
    }

    private void finishDrain(String name, Backend backend, boolean evacuated) {
        if (backends.get(name) != backend || stopping.get()) {
            return;
        }
        if (evacuated) {
            try {
                unregisterOwned(name, backend);
                backends.remove(name, backend);
            } catch (RuntimeException error) {
                evacuated = false;
                logger.warn("Could not unregister DSO backend {}", name, error);
            }
        }
        if (!evacuated) {
            backend.draining.set(false);
        }
        acknowledge("unregistered", name, evacuated);
    }

    private void unregisterOwned(String name, Backend backend) {
        if (proxy.getServer(name).filter(server -> server == backend.server).isPresent()) {
            proxy.unregisterServer(backend.server.getServerInfo());
        }
    }

    private void reportOccupancy() {
        backends.forEach((name, backend) -> {
            if (!backend.draining.get()) {
                JsonObject report = message("occupancy");
                report.addProperty("name", name);
                report.addProperty("players", backend.server.getPlayersConnected().size() + backend.inFlight.get());
                send(report);
            }
        });
        long now = System.nanoTime();
        queuedCommands.forEach((id, queuedAt) -> {
            if (now - queuedAt >= TimeUnit.MILLISECONDS.toNanos(requestTimeoutMillis + 2_000)
                && queuedCommands.remove(id, queuedAt)) {
                notifyPlayer(id, "Timed out waiting for the game server.");
            }
        });
    }

    private void acknowledge(String action, String name, boolean ok) {
        JsonObject response = message(action);
        response.addProperty("name", name);
        response.addProperty("ok", ok);
        send(response);
    }

    private boolean send(JsonObject message) {
        BridgeConnection current = bridge;
        return current != null && current.send(message);
    }

    private void notifyPlayer(UUID id, String text) {
        proxy.getPlayer(id).ifPresent(player -> player.sendMessage(Component.text(text)));
    }

    @Subscribe
    public void shutdown(ProxyShutdownEvent event) {
        stopping.set(true);
        proxy.getChannelRegistrar().unregister(NAVIGATOR);
        if (telemetry != null) {
            telemetry.cancel();
        }
        if (bridge != null) {
            bridge.close();
        }
        backends.forEach(this::unregisterOwned);
        backends.clear();
        queuedCommands.clear();
    }

    private static final class Backend {
        private final RegisteredServer server;
        private final AtomicBoolean draining = new AtomicBoolean();
        private final AtomicInteger inFlight = new AtomicInteger();

        Backend(RegisteredServer server) {
            this.server = server;
        }
    }

    private static final class Lobby {
        private final RegisteredServer server;
        private final AtomicBoolean ready = new AtomicBoolean();

        Lobby(RegisteredServer server) {
            this.server = server;
        }
    }
}
