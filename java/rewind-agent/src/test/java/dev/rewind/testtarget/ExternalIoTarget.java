package dev.rewind.testtarget;

import java.io.IOException;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.net.URI;
import java.net.URL;
import java.net.URLConnection;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;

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
}
