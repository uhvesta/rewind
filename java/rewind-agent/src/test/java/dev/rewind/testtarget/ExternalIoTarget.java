package dev.rewind.testtarget;

import java.io.IOException;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.URI;
import java.net.URL;
import java.net.URLConnection;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.nio.ByteBuffer;
import java.nio.channels.DatagramChannel;
import java.nio.channels.Selector;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;

/**
 * Helper class in a non-excluded package so RewindClassTransformer instruments its bytecode.
 */
public final class ExternalIoTarget {
    private ExternalIoTarget() {}

    public static void connectSocket(int port) throws IOException {
        try (Socket socket = new Socket()) {
            socket.connect(new InetSocketAddress("127.0.0.1", port));
        }
    }

    public static void connectSocketChannel(int port) throws IOException {
        try (SocketChannel ch = SocketChannel.open()) {
            ch.connect(new InetSocketAddress("127.0.0.1", port));
        }
    }

    public static void acceptServerSocket(ServerSocket server) throws IOException {
        try (Socket accepted = server.accept()) {
            // closed immediately
        }
    }

    public static void acceptServerSocketChannel(ServerSocketChannel server) throws IOException {
        try (SocketChannel accepted = server.accept()) {
            // closed immediately
        }
    }

    public static URLConnection openUrl(String url) throws IOException {
        return new URL(url).openConnection();
    }

    public static HttpResponse<Void> sendHttp(String url) throws IOException, InterruptedException {
        HttpClient client = HttpClient.newHttpClient();
        HttpRequest req = HttpRequest.newBuilder(URI.create(url)).GET().build();
        return client.send(req, HttpResponse.BodyHandlers.discarding());
    }

    public static Process spawnProcessBuilder(String... cmd) throws IOException {
        return new ProcessBuilder(cmd).start();
    }

    public static Process spawnRuntimeExec(String[] cmd) throws IOException {
        return Runtime.getRuntime().exec(cmd);
    }

    public static void useDatagramChannelSendReceive() throws IOException {
        try (DatagramChannel receiver = DatagramChannel.open();
             DatagramChannel sender = DatagramChannel.open()) {
            receiver.bind(new InetSocketAddress("127.0.0.1", 0));
            InetSocketAddress dst = (InetSocketAddress) receiver.getLocalAddress();
            sender.send(ByteBuffer.wrap(new byte[]{42}), dst);
            ByteBuffer buf = ByteBuffer.allocate(8);
            receiver.receive(buf);
        }
    }

    public static void connectDatagramChannel(int port) throws IOException {
        try (DatagramChannel ch = DatagramChannel.open()) {
            ch.connect(new InetSocketAddress("127.0.0.1", port));
        }
    }

    public static int useSelectorSelectNowAndTimed() throws IOException {
        try (Selector sel = Selector.open()) {
            int a = sel.selectNow();
            int b = sel.select(1L);
            return a + b;
        }
    }
}
