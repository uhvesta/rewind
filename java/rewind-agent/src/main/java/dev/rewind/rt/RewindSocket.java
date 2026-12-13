package dev.rewind.rt;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.Proxy;
import java.net.Socket;
import java.net.SocketAddress;

/**
 * {@link Socket} subclass that routes connected constructors through {@link RewindHooks#socketConnect}
 * and preserves logical remote port visibility when loopback port isolation rewrites connect ports.
 */
public class RewindSocket extends Socket {

    private volatile int mappedLogicalRemotePort = -1;

    public RewindSocket() {
        super();
    }

    public RewindSocket(Proxy proxy) {
        super(proxy);
    }

    /**
     * Subclasses of {@link Socket} that supply their own (possibly null) {@link java.net.SocketImpl} are rebased
     * onto this class too, so every protected/public {@code Socket} constructor must exist here (A1:BC-01).
     */
    protected RewindSocket(java.net.SocketImpl impl) throws java.net.SocketException {
        super(impl);
    }

    /**
     * Deprecated JDK constructor, kept for constructor parity. It delegates unchanged: {@code stream == false}
     * selects a datagram transport that only this super constructor can create, so this path connects inside the
     * JDK constructor rather than through {@link RewindHooks#socketConnect}.
     */
    @Deprecated
    @SuppressWarnings("deprecation")
    public RewindSocket(String host, int port, boolean stream) throws IOException {
        super(host, port, stream);
    }

    /** Deprecated JDK constructor, kept for constructor parity; see {@link #RewindSocket(String, int, boolean)}. */
    @Deprecated
    @SuppressWarnings("deprecation")
    public RewindSocket(InetAddress host, int port, boolean stream) throws IOException {
        super(host, port, stream);
    }

    public RewindSocket(String host, int port) throws IOException {
        super();
        try {
            validatePort(port);
            InetSocketAddress endpoint = (host == null)
                    ? new InetSocketAddress(InetAddress.getByName(null), port)
                    : new InetSocketAddress(host, port);
            connectEndpoint(endpoint, null, 0, false);
        } catch (IOException | RuntimeException | Error e) {
            closeSuppressing(e);
            throw e;
        }
    }

    public RewindSocket(InetAddress address, int port) throws IOException {
        super();
        try {
            validatePort(port);
            if (address == null) {
                throw new NullPointerException("address");
            }
            connectEndpoint(new InetSocketAddress(address, port), null, 0, false);
        } catch (IOException | RuntimeException | Error e) {
            closeSuppressing(e);
            throw e;
        }
    }

    public RewindSocket(String host, int port, InetAddress localAddr, int localPort) throws IOException {
        super();
        try {
            validatePort(port);
            if (localPort < 0 || localPort > 65535) {
                throw new IllegalArgumentException("port out of range:" + localPort);
            }
            InetSocketAddress endpoint = (host == null)
                    ? new InetSocketAddress(InetAddress.getByName(null), port)
                    : new InetSocketAddress(host, port);
            connectEndpoint(endpoint, localAddr, localPort, true);
        } catch (IOException | RuntimeException | Error e) {
            closeSuppressing(e);
            throw e;
        }
    }

    public RewindSocket(InetAddress host, int port, InetAddress localAddr, int localPort) throws IOException {
        super();
        try {
            validatePort(port);
            if (host == null) {
                throw new NullPointerException("address");
            }
            if (localPort < 0 || localPort > 65535) {
                throw new IllegalArgumentException("port out of range:" + localPort);
            }
            connectEndpoint(new InetSocketAddress(host, port), localAddr, localPort, true);
        } catch (IOException | RuntimeException | Error e) {
            closeSuppressing(e);
            throw e;
        }
    }

    private void connectEndpoint(
            InetSocketAddress endpoint,
            InetAddress localAddr,
            int localPort,
            boolean checkLocalBind) throws IOException {
        if (checkLocalBind && (localAddr != null || localPort > 0)) {
            bind(new InetSocketAddress(localAddr, Math.max(0, localPort)));
        }
        String loc = RewindLoc.consume();
        String sourceFile = "";
        int line = 0;
        if (loc != null && !loc.isEmpty()) {
            int colon = loc.lastIndexOf(':');
            if (colon > 0 && colon < loc.length() - 1) {
                try {
                    int parsedLine = Integer.parseInt(loc.substring(colon + 1));
                    if (parsedLine > 0) {
                        sourceFile = loc.substring(0, colon);
                        line = parsedLine;
                    } else {
                        sourceFile = loc;
                    }
                } catch (NumberFormatException ignored) {
                    sourceFile = loc;
                }
            } else {
                sourceFile = loc;
            }
        }
        RewindHooks.socketConnect(this, endpoint, sourceFile, line);
    }

    private static void validatePort(int port) {
        if (port < 0 || port > 65535) {
            throw new IllegalArgumentException("port out of range:" + port);
        }
    }

    private void closeSuppressing(Throwable primary) {
        try {
            close();
        } catch (IOException suppressed) {
            primary.addSuppressed(suppressed);
        }
    }

    /**
     * Records the logical remote port when port isolation transparently translated the connect target.
     */
    public void setMappedLogicalRemotePort(int port) {
        this.mappedLogicalRemotePort = port;
    }

    /** Physical remote port (ignores the logical port shown when port isolation translated the connect). */
    public int getPhysicalPort() {
        return super.getPort();
    }

    InputStream rawInputStream() throws IOException {
        return super.getInputStream();
    }

    OutputStream rawOutputStream() throws IOException {
        return super.getOutputStream();
    }

    /** Streams go through {@link RewindIoReactor} so sockets handed to JDK code are still accounted (NET D-01). */
    @Override
    public InputStream getInputStream() throws IOException {
        return RewindIoReactor.wrapInput(this, super.getInputStream(), "");
    }

    @Override
    public OutputStream getOutputStream() throws IOException {
        return RewindIoReactor.wrapOutput(this, super.getOutputStream(), "");
    }

    @Override
    public void close() throws IOException {
        try {
            super.close();
        } finally {
            RewindIoReactor.onSocketClosed(this);
        }
    }

    @Override
    public void shutdownOutput() throws IOException {
        super.shutdownOutput();
        RewindIoReactor.onShutdownOutput(this);
    }

    @Override
    public void shutdownInput() throws IOException {
        super.shutdownInput();
        RewindIoReactor.onShutdownInput(this);
    }

    @Override
    public int getPort() {
        int mapped = mappedLogicalRemotePort;
        if (mapped > 0 && isConnected()) {
            return mapped;
        }
        return super.getPort();
    }

    @Override
    public SocketAddress getRemoteSocketAddress() {
        SocketAddress addr = super.getRemoteSocketAddress();
        int mapped = mappedLogicalRemotePort;
        if (mapped > 0 && addr instanceof InetSocketAddress && isConnected()) {
            InetSocketAddress isa = (InetSocketAddress) addr;
            if (isa.getPort() != mapped) {
                if (isa.isUnresolved()) {
                    return InetSocketAddress.createUnresolved(isa.getHostString(), mapped);
                }
                InetAddress inet = isa.getAddress();
                if (inet != null) {
                    return new InetSocketAddress(inet, mapped);
                }
                return InetSocketAddress.createUnresolved(isa.getHostString(), mapped);
            }
        }
        return addr;
    }
}
