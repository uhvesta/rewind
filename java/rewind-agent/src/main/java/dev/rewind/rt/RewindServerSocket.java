package dev.rewind.rt;

import java.io.IOException;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.SocketAddress;
import java.net.SocketException;

/**
 * ServerSocket subclass that routes constructor binds through {@link RewindHooks#serverSocketCtorBind},
 * flags hardcoded non-zero bind ports when external I/O boundary checks are active,
 * and preserves logical local port visibility when port isolation rewrites bind ports.
 */
public class RewindServerSocket extends ServerSocket {

    private volatile int mappedLogicalLocalPort = -1;

    public RewindServerSocket() throws IOException {
        super();
        RewindHooks.onServerSocketCreated(this);
    }

    public RewindServerSocket(int port) throws IOException {
        this(port, 50, null);
    }

    public RewindServerSocket(int port, int backlog) throws IOException {
        this(port, backlog, null);
    }

    public RewindServerSocket(int port, int backlog, InetAddress bindAddr) throws IOException {
        super();
        try {
            if (port < 0 || port > 65535) {
                throw new IllegalArgumentException("Port value out of range: " + port);
            }
            int effBacklog = backlog < 1 ? 50 : backlog;
            RewindHooks.serverSocketCtorBind(this, bindAddr, port, effBacklog);
        } catch (IOException | RuntimeException | Error e) {
            try {
                super.close();
            } catch (IOException sup) {
                e.addSuppressed(sup);
            }
            throw e;
        }
    }

    public void setMappedLogicalLocalPort(int port) {
        this.mappedLogicalLocalPort = port;
    }

    public int getPhysicalLocalPort() {
        return super.getLocalPort();
    }

    @Override
    public int getLocalPort() {
        int mapped = mappedLogicalLocalPort;
        if (mapped > 0 && isBound()) {
            return mapped;
        }
        return super.getLocalPort();
    }

    @Override
    public SocketAddress getLocalSocketAddress() {
        SocketAddress addr = super.getLocalSocketAddress();
        int mapped = mappedLogicalLocalPort;
        if (mapped > 0 && isBound() && addr instanceof InetSocketAddress) {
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

    @Override
    public void close() throws IOException {
        int phys = super.getLocalPort();
        try {
            super.close();
        } finally {
            RewindHooks.onServerSocketClosed(phys);
            RewindIoReactor.onListenerClosed(this);
        }
    }

    /** Cooperative accept through {@link RewindIoReactor} (NET D-01); accepted sockets are {@link RewindSocket}s. */
    @Override
    public Socket accept() throws IOException {
        return acceptAt("");
    }

    Socket acceptAt(String loc) throws IOException {
        if (isClosed()) {
            throw new SocketException("Socket is closed");
        }
        if (!isBound()) {
            throw new SocketException("Socket is not bound yet");
        }
        return RewindIoReactor.accept(this, this::rawAccept, loc);
    }

    Socket rawAccept() throws IOException {
        RewindSocket s = new RewindSocket();
        try {
            implAccept(s);
        } catch (IOException | RuntimeException | Error e) {
            try {
                s.close();
            } catch (IOException sup) {
                e.addSuppressed(sup);
            }
            throw e;
        }
        return s;
    }
}
