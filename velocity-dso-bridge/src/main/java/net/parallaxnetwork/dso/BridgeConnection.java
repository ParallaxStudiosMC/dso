package net.parallaxnetwork.dso;

import com.google.gson.JsonObject;
import com.google.gson.JsonParser;
import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.function.Consumer;
import org.slf4j.Logger;

final class BridgeConnection implements AutoCloseable {
    private static final int MAX_LINE = 65_536;
    private final int port;
    private final String token;
    private final Consumer<JsonObject> received;
    private final Logger logger;
    private final Thread reader;
    private volatile boolean running = true;
    private volatile Session session;
    private volatile Socket activeSocket;

    BridgeConnection(int port, String token, Consumer<JsonObject> received, Logger logger) {
        this.port = port;
        this.token = token;
        this.received = received;
        this.logger = logger;
        reader = Thread.ofPlatform().daemon().name("dso-bridge-reader").unstarted(this::readLoop);
    }

    void start() {
        reader.start();
    }

    boolean send(JsonObject message) {
        Session current = session;
        if (current == null || current.socket.isClosed()) {
            return false;
        }
        if (current.outgoing.offer(message)) {
            return true;
        }
        current.close();
        return false;
    }

    private void readLoop() {
        long delayMillis = 250;
        while (running) {
            Session current = null;
            try (Socket socket = new Socket()) {
                activeSocket = socket;
                if (!running) {
                    return;
                }
                socket.connect(new InetSocketAddress("127.0.0.1", port), 2_000);
                socket.setSoTimeout(5_000);
                socket.setKeepAlive(true);
                socket.setTcpNoDelay(true);
                current = new Session(socket);
                JsonObject hello = message("hello");
                hello.addProperty("token", token);
                current.outgoing.add(hello);
                var input = new BufferedInputStream(socket.getInputStream());
                String line;
                while (running && (line = readLine(input)) != null) {
                    JsonObject json = JsonParser.parseString(line).getAsJsonObject();
                    if ("sync".equals(json.get("action").getAsString()) && session == null) {
                        session = current;
                        socket.setSoTimeout(0);
                        delayMillis = 250;
                        logger.info("Connected to the Pumpkin DSO");
                    }
                    if (session == current) {
                        received.accept(json);
                    }
                }
            } catch (IOException | RuntimeException error) {
                if (running) {
                    logger.debug("Pumpkin DSO connection ended", error);
                }
            } finally {
                session = null;
                activeSocket = null;
                if (current != null) {
                    current.close();
                }
            }
            if (running) {
                try {
                    Thread.sleep(delayMillis);
                } catch (InterruptedException interrupted) {
                    Thread.currentThread().interrupt();
                    return;
                }
                delayMillis = Math.min(5_000, delayMillis * 2);
            }
        }
    }

    private static String readLine(BufferedInputStream input) throws IOException {
        var line = new ByteArrayOutputStream();
        for (int value; (value = input.read()) != -1;) {
            if (value == '\n') {
                return line.toString(StandardCharsets.UTF_8);
            }
            if (line.size() >= MAX_LINE) {
                throw new IOException("DSO message exceeded the line limit");
            }
            line.write(value);
        }
        return null;
    }

    static JsonObject message(String action) {
        var json = new JsonObject();
        json.addProperty("action", action);
        return json;
    }

    @Override
    public void close() {
        running = false;
        Socket socket = activeSocket;
        if (socket != null) {
            try {
                socket.close();
            } catch (IOException ignored) {
                // Closing ends the reconnect loop.
            }
        }
        reader.interrupt();
    }

    private static final class Session implements AutoCloseable {
        private final Socket socket;
        private final ArrayBlockingQueue<JsonObject> outgoing = new ArrayBlockingQueue<>(256);
        private final Thread writer;

        Session(Socket socket) {
            this.socket = socket;
            writer = Thread.ofPlatform().daemon().name("dso-bridge-writer").start(this::writeLoop);
        }

        private void writeLoop() {
            try (var output = new BufferedOutputStream(socket.getOutputStream())) {
                while (!socket.isClosed()) {
                    byte[] line = outgoing.take().toString().getBytes(StandardCharsets.UTF_8);
                    output.write(line);
                    output.write('\n');
                    output.flush();
                }
            } catch (IOException ignored) {
                // Closing the socket wakes the reader and triggers reconnection.
            } catch (InterruptedException interrupted) {
                Thread.currentThread().interrupt();
            } finally {
                closeSocket();
            }
        }

        private void closeSocket() {
            try {
                socket.close();
            } catch (IOException ignored) {
                // The session is already unusable.
            }
        }

        @Override
        public void close() {
            closeSocket();
            writer.interrupt();
        }
    }
}
