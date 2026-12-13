// semdiff-min-jdk: 16
// A1:BC-01: protected ServerSocket(SocketImpl) exists only on JDK 12+, so the Java 8 replacement RewindServerSocket
// cannot declare it. A subclass using it must keep java.net.ServerSocket as its superclass (the substitution is
// skipped for the whole class) instead of failing with NoSuchMethodError.
import java.io.IOException;
import java.net.ServerSocket;
import java.net.SocketImpl;

public class ServerSocketImplCtor {
    static class ImplServer extends ServerSocket {
        ImplServer(SocketImpl impl) throws IOException {
            super(impl);
        }

        static ServerSocket plain() throws IOException {
            return new ServerSocket();
        }
    }

    public static void main(String[] args) throws Exception {
        String r;
        try {
            ImplServer s = new ImplServer(null);
            r = "ok bound=" + s.isBound();
            s.close();
        } catch (Throwable t) {
            r = "THREW " + t.getClass().getName();
        }
        System.out.println("SEMDIFF serverSocket(SocketImpl) " + r);
        ServerSocket p = ImplServer.plain();
        System.out.println("SEMDIFF same-class plain bound=" + p.isBound() + " isServerSocket=" + (p instanceof ServerSocket));
        p.close();
    }
}
