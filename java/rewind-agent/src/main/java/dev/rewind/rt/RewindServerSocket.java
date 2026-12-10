package dev.rewind.rt;

import java.io.IOException;
import java.net.InetAddress;
import java.net.ServerSocket;

/**
 * ServerSocket subclass that flags hardcoded non-zero constructor bind ports
 * when external I/O boundary checks are active.
 */
public class RewindServerSocket extends ServerSocket {

    public RewindServerSocket() throws IOException {
        super();
        RewindHooks.onServerSocketCreated(this);
    }

    public RewindServerSocket(int port) throws IOException {
        super(RewindHooks.auditServerSocketCtorPort(port, null));
        RewindHooks.onServerSocketCreated(this, port);
    }

    public RewindServerSocket(int port, int backlog) throws IOException {
        super(RewindHooks.auditServerSocketCtorPort(port, null), backlog);
        RewindHooks.onServerSocketCreated(this, port);
    }

    public RewindServerSocket(int port, int backlog, InetAddress bindAddr) throws IOException {
        super(RewindHooks.auditServerSocketCtorPort(port, bindAddr), backlog, bindAddr);
        RewindHooks.onServerSocketCreated(this, port);
    }
}
