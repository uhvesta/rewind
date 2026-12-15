package dev.rewind.rt;

import java.io.Closeable;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.SocketAddress;
import java.net.SocketTimeoutException;
import java.nio.ByteBuffer;
import java.nio.channels.Channel;
import java.nio.channels.ClosedByInterruptException;
import java.nio.channels.ClosedChannelException;
import java.nio.channels.SelectableChannel;
import java.nio.channels.SelectionKey;
import java.nio.channels.Selector;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.IdentityHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.function.BooleanSupplier;

/**
 * Cooperative loopback sockets (NET D-01 M1).
 *
 * <p>A loopback TCP connection whose two endpoints were both seen by the connect / accept hooks of the
 * current session is <em>tracked</em>: the reactor counts the bytes written into and consumed from each
 * direction. A managed thread that would block on a tracked direction waits <em>virtually</em> in the
 * scheduler ({@link RewindScheduler#awaitIoReady}) until the model says bytes, EOF or close are available,
 * then performs a real read of exactly {@code min(len, pending, cap)} bytes, which completes promptly.
 * No polling and no wall-clock waits are involved, so the same schedule gives the same read sizes and the
 * same eventHash. Anything the model cannot see (an unmanaged or out-of-process peer) is <em>untracked</em>:
 * the thread gives up its turn ({@link RewindScheduler#suspendForExternalIo}) around the real blocking call.
 *
 * <p>Locking: reactor state read by readiness predicates is volatile; predicates never call back into the
 * scheduler; the reactor never holds one of its own locks while calling the scheduler. The scheduler calls
 * {@link #probeRealReadiness} under its own lock, so lock order is schedLock then reactor monitors.
 */
public final class RewindIoReactor {

    /** Un-consumed bytes a tracked writer may have in flight before it waits virtually. */
    static final long WINDOW = 64L * 1024L;
    private static final long PROBE_BUDGET_NS = 20_000_000L;
    private static final long WRITE_PROBE_BUDGET_NS = 250_000_000L;
    /** Global scheduler wait key woken whenever selector-relevant socket/channel state changes. */
    static final Object SELECTORS_KEY = new Object();

    private RewindIoReactor() {
    }

    // ------------------------------------------------------------------------------------------
    // Model

    /** One direction of one loopback connection (keyed by source and destination address:port). */
    static final class Dir {
        final String key;
        volatile long written;
        volatile long consumed;
        volatile boolean writerClosed;
        volatile boolean readerClosed;
        volatile boolean writerReg;
        volatile boolean readerReg;
        /** The writer connected to a listener of this session, so the reader will register at accept. */
        volatile boolean expectReader;
        /** The reader connected to a listener of this session, so the writer will register at accept. */
        volatile boolean expectWriter;
        /** Bytes moved through a path the model does not see; untracked from now on. */
        volatile boolean drifted;
        volatile Endpoint writerEp;
        volatile Endpoint readerEp;
        volatile int waiters;
        volatile int writeWaiters;
        volatile long writeProbeSeq;
        final BooleanSupplier readReady = () -> written > consumed || writerClosed || readerClosed || drifted;
        final BooleanSupplier writeReady = () -> written - consumed < WINDOW || readerClosed || writerClosed || drifted;

        Dir(String key) {
            this.key = key;
        }

        boolean readerTracked() {
            return readerReg && (writerReg || expectWriter) && !drifted;
        }

        boolean writerFlowControlled() {
            return writerReg && (readerReg || expectReader) && !drifted && !readerClosed;
        }

        synchronized void produced(long n) {
            written += n;
        }

        synchronized void consumed(long n) {
            consumed += n;
        }

        synchronized void waiterDelta(int d) {
            waiters += d;
        }

        synchronized void writeWaiterDelta(int d) {
            writeWaiters += d;
        }

        synchronized void markWriteProbeReady() {
            writeProbeSeq++;
        }
    }

    static final class Endpoint {
        final Socket socket;
        final SocketChannel channel;
        final Dir in;
        final Dir out;
        volatile InputStream rawIn;
        Listener countedListener;
        boolean acceptCounted;

        Endpoint(Socket socket, Dir in, Dir out) {
            this.socket = socket;
            this.channel = null;
            this.in = in;
            this.out = out;
        }

        Endpoint(SocketChannel channel, Dir in, Dir out) {
            this.socket = null;
            this.channel = channel;
            this.in = in;
            this.out = out;
        }

        boolean isClosed() {
            return channel != null ? !channel.isOpen() : (socket != null && socket.isClosed());
        }

        boolean isOutputShutdown() {
            if (channel != null) {
                if (!channel.isOpen()) {
                    return true;
                }
                try {
                    Socket s = channel.socket();
                    return s != null && (s.isClosed() || s.isOutputShutdown());
                } catch (Throwable ignored) {
                    return false;
                }
            }
            return socket != null && (socket.isClosed() || socket.isOutputShutdown());
        }

        boolean isInputShutdown() {
            if (channel != null) {
                if (!channel.isOpen()) {
                    return true;
                }
                try {
                    Socket s = channel.socket();
                    return s != null && (s.isClosed() || s.isInputShutdown());
                } catch (Throwable ignored) {
                    return false;
                }
            }
            return socket != null && (socket.isClosed() || socket.isInputShutdown());
        }

        Closeable closeable() {
            return channel != null ? (Closeable) channel : socket;
        }
    }

    /** Functional raw accept: {@code ServerSocket::accept} or {@code RewindServerSocket::rawAccept}. */
    public interface RawAccept {
        Socket accept() throws IOException;
    }

    static final class Listener {
        final int port;
        final ServerSocket server;
        final ServerSocketChannel serverChannel;
        volatile int pendingConnects;
        volatile boolean closed;
        volatile Socket stashed;
        volatile SocketChannel stashedChannel;
        volatile RawAccept rawAcceptor;
        volatile int waiters;
        /** Registered at accept time rather than at a hooked bind: unhooked clients may connect to it. */
        volatile boolean lazy;
        final BooleanSupplier acceptReady = () -> pendingConnects > 0 || closed || stashed != null || stashedChannel != null;

        Listener(int port, ServerSocket server) {
            this.port = port;
            this.server = server;
            this.serverChannel = null;
        }

        Listener(int port, ServerSocketChannel serverChannel) {
            this.port = port;
            this.server = null;
            this.serverChannel = serverChannel;
        }

        synchronized void connectDelta(int d) {
            pendingConnects = Math.max(0, pendingConnects + d);
        }

        synchronized void waiterDelta(int d) {
            waiters += d;
        }

        synchronized Socket takeStashed() {
            Socket s = stashed;
            stashed = null;
            return s;
        }

        synchronized SocketChannel takeStashedChannel() {
            SocketChannel sc = stashedChannel;
            stashedChannel = null;
            return sc;
        }
    }

    static final class ChannelWriteLock {
        volatile Thread owner;
        int depth;
        volatile int waiters;
        final BooleanSupplier unlocked = () -> owner == null;

        synchronized boolean tryAcquire(Thread me) {
            if (owner == null || owner == me) {
                owner = me;
                depth++;
                return true;
            }
            return false;
        }

        synchronized void release(Thread me) {
            if (owner == me && --depth <= 0) {
                owner = null;
                depth = 0;
                notifyAll();
            }
        }

        synchronized void waiterDelta(int d) {
            waiters += d;
        }
    }

    static final class Session {
        final RewindScheduler owner;
        final Map<Socket, Endpoint> endpoints = new IdentityHashMap<>();
        final Map<SocketChannel, Endpoint> channelEndpoints = new IdentityHashMap<>();
        final Map<SocketChannel, ChannelWriteLock> channelWriteLocks = new IdentityHashMap<>();
        final Map<SocketChannel, Integer> activeChannelReads = new IdentityHashMap<>();
        final Map<SocketChannel, Integer> activeChannelWrites = new IdentityHashMap<>();
        final Map<SocketChannel, Integer> connectingChannels = new IdentityHashMap<>();
        final Map<String, Dir> dirs = new HashMap<>();
        final Map<Integer, Listener> listeners = new HashMap<>();
        /**
         * Hooked connects whose model endpoint is not counted through {@link Endpoint#countedListener}: clients
         * that connected before the target listener was known to the session. Keyed by target port, values are
         * the clients' "ip:port".
         */
        final Map<Integer, Set<String>> announced = new HashMap<>();
        volatile int selectorWaiters;

        Session(RewindScheduler owner) {
            this.owner = owner;
        }

        synchronized void selectorWaiterDelta(int d) {
            selectorWaiters = Math.max(0, selectorWaiters + d);
        }

        synchronized Endpoint endpoint(Socket s) {
            if (s == null) {
                return null;
            }
            Endpoint ep = endpoints.get(s);
            if (ep == null) {
                SocketChannel ch = s.getChannel();
                if (ch != null) {
                    ep = channelEndpoints.get(ch);
                }
            }
            return ep;
        }

        synchronized Endpoint endpointByChannel(SocketChannel ch) {
            if (ch == null) {
                return null;
            }
            Endpoint ep = channelEndpoints.get(ch);
            if (ep != null) {
                return ep;
            }
            if (!endpoints.isEmpty()) {
                for (Map.Entry<Socket, Endpoint> e : endpoints.entrySet()) {
                    if (e.getKey().getChannel() == ch) {
                        return e.getValue();
                    }
                }
            }
            if (ch.isOpen()) {
                try {
                    SocketAddress local = ch.getLocalAddress();
                    SocketAddress remote = ch.getRemoteAddress();
                    if (local instanceof InetSocketAddress && remote instanceof InetSocketAddress) {
                        InetSocketAddress li = (InetSocketAddress) local;
                        InetSocketAddress ri = (InetSocketAddress) remote;
                        String l = la(li.getAddress(), li.getPort());
                        String r = la(ri.getAddress(), ri.getPort());
                        if (l != null && r != null) {
                            Dir out = dirs.get(l + ">" + r);
                            if (out != null && out.writerEp != null && !out.writerEp.isClosed()) {
                                return out.writerEp;
                            }
                            Dir in = dirs.get(r + ">" + l);
                            if (in != null && in.readerEp != null && !in.readerEp.isClosed()) {
                                return in.readerEp;
                            }
                        }
                    }
                } catch (IOException ignored) {
                }
            }
            return null;
        }

        synchronized boolean isConnectPending(SocketChannel ch) {
            return connectingChannels.containsKey(ch);
        }

        synchronized ChannelWriteLock writeLockFor(SocketChannel ch) {
            ChannelWriteLock lock = channelWriteLocks.get(ch);
            if (lock == null) {
                lock = new ChannelWriteLock();
                channelWriteLocks.put(ch, lock);
            }
            return lock;
        }

        synchronized void channelReadDelta(SocketChannel ch, int delta) {
            if (ch == null || delta == 0) {
                return;
            }
            int next = (activeChannelReads.getOrDefault(ch, 0)) + delta;
            if (next <= 0) {
                activeChannelReads.remove(ch);
            } else {
                activeChannelReads.put(ch, next);
            }
        }

        synchronized boolean hasActiveChannelRead(SocketChannel ch) {
            return ch != null && activeChannelReads.getOrDefault(ch, 0) > 0;
        }

        synchronized void channelWriteDelta(SocketChannel ch, int delta) {
            if (ch == null || delta == 0) {
                return;
            }
            int next = (activeChannelWrites.getOrDefault(ch, 0)) + delta;
            if (next <= 0) {
                activeChannelWrites.remove(ch);
            } else {
                activeChannelWrites.put(ch, next);
            }
        }

        synchronized boolean hasActiveChannelWrite(SocketChannel ch) {
            return ch != null && activeChannelWrites.getOrDefault(ch, 0) > 0;
        }

        synchronized Listener listener(ServerSocket ss, boolean create) {
            return listener(ss, create, false);
        }

        synchronized Listener listener(ServerSocket ss, boolean create, boolean lazy) {
            int port = physicalLocalPort(ss);
            if (port <= 0) {
                return null;
            }
            Listener l = listeners.get(port);
            if (l != null && l.server != ss && (l.serverChannel == null || ss.getChannel() != l.serverChannel)) {
                if (!create) {
                    return null;
                }
                l = null;
            }
            if (l == null && create) {
                l = new Listener(port, ss);
                l.lazy = lazy;
                listeners.put(port, l);
                Set<String> early = announced.get(port);
                if (early != null && !early.isEmpty()) {
                    l.connectDelta(early.size());
                }
            }
            return l;
        }

        synchronized Listener listener(ServerSocketChannel ssc, boolean create, boolean lazy) {
            int port = physicalLocalPort(ssc);
            if (port <= 0) {
                return create ? null : listenerForChannel(ssc);
            }
            Listener l = listeners.get(port);
            if (l != null && l.serverChannel != ssc && (l.server == null || l.server.getChannel() != ssc)) {
                if (!create) {
                    return null;
                }
                l = null;
            }
            if (l == null && create) {
                l = new Listener(port, ssc);
                l.lazy = lazy;
                listeners.put(port, l);
                Set<String> early = announced.get(port);
                if (early != null && !early.isEmpty()) {
                    l.connectDelta(early.size());
                }
            }
            return l;
        }

        synchronized Listener listenerForChannel(ServerSocketChannel ssc) {
            if (ssc == null) {
                return null;
            }
            int port = physicalLocalPort(ssc);
            if (port > 0) {
                Listener l = listeners.get(port);
                if (l != null && (l.serverChannel == ssc || l.server == ssc.socket())) {
                    return l;
                }
                return null;
            }
            for (Listener l : listeners.values()) {
                if (l.serverChannel == ssc || (l.server != null && l.server.getChannel() == ssc)) {
                    return l;
                }
            }
            return null;
        }

        synchronized Listener listenerForPort(int port) {
            Listener l = listeners.get(port);
            return l != null && !l.closed ? l : null;
        }
    }

    private static volatile Session session;

    /** Session of the given scheduler; reset whenever the owning scheduler instance changes. */
    private static Session sessionFor(RewindScheduler sched) {
        Session s = session;
        if (s != null && s.owner == sched) {
            return s;
        }
        synchronized (RewindIoReactor.class) {
            s = session;
            if (s == null || s.owner != sched) {
                s = new Session(sched);
                session = s;
            }
            return s;
        }
    }

    /** Running scheduler, or null when no session is active. */
    private static RewindScheduler activeScheduler() {
        if (!RewindScheduler.isActive()) {
            return null;
        }
        return RewindScheduler.current();
    }

    static int physicalLocalPort(ServerSocket ss) {
        return ss instanceof RewindServerSocket ? ((RewindServerSocket) ss).getPhysicalLocalPort() : ss.getLocalPort();
    }

    private static int physicalLocalPort(ServerSocketChannel ssc) {
        if (ssc == null) {
            return -1;
        }
        try {
            SocketAddress addr = ssc.getLocalAddress();
            if (addr instanceof InetSocketAddress) {
                return ((InetSocketAddress) addr).getPort();
            }
        } catch (IOException ignored) {
        }
        return -1;
    }

    private static int physicalRemotePort(Socket s) {
        return s instanceof RewindSocket ? ((RewindSocket) s).getPhysicalPort() : s.getPort();
    }

    private static InputStream rawInputOf(Endpoint ep) throws IOException {
        InputStream in = ep.rawIn;
        if (in == null) {
            in = ep.socket instanceof RewindSocket
                    ? ((RewindSocket) ep.socket).rawInputStream()
                    : ep.socket.getInputStream();
            ep.rawIn = in;
        }
        return in;
    }

    private static void signal(RewindScheduler sched, Object key, int waiters) {
        if (waiters > 0 && sched != null) {
            sched.signalIo(key);
        }
    }

    private static void signalSelectors(RewindScheduler sched, Session s) {
        if (sched != null && s != null && s.selectorWaiters > 0) {
            sched.signalIo(SELECTORS_KEY);
        }
    }

    static void onSelectorWaitStart(RewindScheduler sched) {
        if (sched != null) {
            sessionFor(sched).selectorWaiterDelta(1);
        }
    }

    static void onSelectorWaitEnd(RewindScheduler sched) {
        if (sched != null) {
            sessionFor(sched).selectorWaiterDelta(-1);
        }
    }

    public static void onSelectorWakeup(RewindScheduler sched, Selector sel) {
        if (sched != null) {
            sched.signalIo(SELECTORS_KEY);
        }
    }

    // ------------------------------------------------------------------------------------------
    // Registration (connect / accept / listen / close)

    /**
     * Registers both directions of a connected loopback socket. {@code client} sockets create fresh directions;
     * accepted sockets join the directions their (already registered) client created.
     */
    private static Endpoint register(Session s, Socket sock, boolean client) {
        if (sock == null || sock instanceof javax.net.ssl.SSLSocket) {
            return null;
        }
        InetAddress la = sock.getLocalAddress();
        InetAddress ra = sock.getInetAddress();
        int lp = sock.getLocalPort();
        int rp = physicalRemotePort(sock);
        if (la == null || ra == null || lp <= 0 || rp <= 0) {
            return null;
        }
        if (!ra.isLoopbackAddress() && !ra.equals(la)) {
            return null;
        }
        return registerLoopback(s, sock, null, la.getHostAddress() + ":" + lp, ra.getHostAddress() + ":" + rp, client);
    }

    /** Registers both directions of a connected loopback {@link SocketChannel}. */
    private static Endpoint registerChannel(Session s, SocketChannel ch, boolean client) {
        if (s == null || ch == null || !ch.isOpen()) {
            return null;
        }
        SocketAddress local;
        SocketAddress remote;
        try {
            local = ch.getLocalAddress();
            remote = ch.getRemoteAddress();
        } catch (IOException e) {
            return null;
        }
        if (!(local instanceof InetSocketAddress) || !(remote instanceof InetSocketAddress)) {
            return null;
        }
        InetSocketAddress li = (InetSocketAddress) local;
        InetSocketAddress ri = (InetSocketAddress) remote;
        InetAddress la = li.getAddress();
        InetAddress ra = ri.getAddress();
        int lp = li.getPort();
        int rp = ri.getPort();
        if (la == null || ra == null || lp <= 0 || rp <= 0) {
            return null;
        }
        if (!ra.isLoopbackAddress() && !ra.equals(la)) {
            return null;
        }
        return registerLoopback(s, null, ch, la.getHostAddress() + ":" + lp, ra.getHostAddress() + ":" + rp, client);
    }

    private static Endpoint registerLoopback(
            Session s, Socket sock, SocketChannel ch, String l, String r, boolean client) {
        synchronized (s) {
            if (ch != null) {
                Endpoint existing = s.channelEndpoints.get(ch);
                if (existing != null) {
                    return existing;
                }
            }
            Dir out = client ? null : s.dirs.get(l + ">" + r);
            if (out == null || out.writerEp != null || out.readerEp == null) {
                out = new Dir(l + ">" + r);
                s.dirs.put(out.key, out);
            }
            Dir in = client ? null : s.dirs.get(r + ">" + l);
            if (in == null || in.readerEp != null || in.writerEp == null) {
                in = new Dir(r + ">" + l);
                s.dirs.put(in.key, in);
            }
            Endpoint ep = ch != null ? new Endpoint(ch, in, out) : new Endpoint(sock, in, out);
            out.writerEp = ep;
            out.writerReg = true;
            in.readerEp = ep;
            in.readerReg = true;
            if (ch != null) {
                s.channelEndpoints.put(ch, ep);
            } else {
                s.endpoints.put(sock, ep);
            }
            return ep;
        }
    }

    /** Connect hook: called after a successful real connect. */
    public static void onConnected(Socket sock) {
        RewindScheduler sched = activeScheduler();
        if (sched == null || sock == null || !sock.isConnected()) {
            return;
        }
        Session s = sessionFor(sched);
        Endpoint ep = register(s, sock, true);
        if (ep == null) {
            return;
        }
        Listener l = s.listenerForPort(physicalRemotePort(sock));
        if (l == null) {
            announce(s, la(sock.getLocalAddress(), sock.getLocalPort()), physicalRemotePort(sock));
            return;
        }
        synchronized (s) {
            ep.countedListener = l;
            ep.out.expectReader = true;
            ep.in.expectWriter = true;
        }
        l.connectDelta(1);
        signal(sched, l, l.waiters);
        signalSelectors(sched, s);
    }

    private static String la(InetAddress a, int port) {
        return a == null || port <= 0 ? null : a.getHostAddress() + ":" + port;
    }

    /** Records a hooked connect the model does not count via an endpoint; feeds the listener's pendingConnects. */
    private static void announce(Session s, String client, int targetPort) {
        if (client == null || targetPort <= 0) {
            return;
        }
        Listener l;
        synchronized (s) {
            Set<String> set = s.announced.get(targetPort);
            if (set == null) {
                set = new HashSet<>();
                s.announced.put(targetPort, set);
            }
            if (!set.add(client)) {
                return;
            }
            l = s.listenerForPort(targetPort);
        }
        if (l != null) {
            l.connectDelta(1);
            signal(s.owner, l, l.waiters);
        }
        signalSelectors(s.owner, s);
    }

    /** SocketChannel connect hook (blocking connect, immediate non-blocking connect, or finishConnect). */
    public static void onChannelConnected(SocketChannel ch) {
        RewindScheduler sched = activeScheduler();
        if (sched == null || ch == null || !ch.isConnected()) {
            return;
        }
        Session s = sessionFor(sched);
        synchronized (s) {
            s.connectingChannels.remove(ch);
            if (s.channelEndpoints.containsKey(ch)) {
                return;
            }
        }
        Endpoint ep = registerChannel(s, ch, true);
        if (ep == null) {
            return;
        }
        InetAddress localAddr = null;
        int localPort = -1;
        int remotePort = -1;
        try {
            SocketAddress local = ch.getLocalAddress();
            SocketAddress remote = ch.getRemoteAddress();
            if (local instanceof InetSocketAddress && remote instanceof InetSocketAddress) {
                localAddr = ((InetSocketAddress) local).getAddress();
                localPort = ((InetSocketAddress) local).getPort();
                remotePort = ((InetSocketAddress) remote).getPort();
            }
        } catch (IOException ignored) {
        }
        if (remotePort <= 0) {
            return;
        }
        Listener l = s.listenerForPort(remotePort);
        if (l == null) {
            announce(s, la(localAddr, localPort), remotePort);
            signalSelectors(sched, s);
            return;
        }
        synchronized (s) {
            ep.countedListener = l;
            ep.out.expectReader = true;
            ep.in.expectWriter = true;
        }
        l.connectDelta(1);
        signal(sched, l, l.waiters);
        signalSelectors(sched, s);
    }

    /** Records a non-blocking {@link SocketChannel} connect that is in progress. */
    public static void onChannelConnectPending(SocketChannel ch, SocketAddress remote) {
        RewindScheduler sched = activeScheduler();
        if (sched == null || ch == null || !(remote instanceof InetSocketAddress)) {
            return;
        }
        InetSocketAddress ri = (InetSocketAddress) remote;
        InetAddress ra = ri.getAddress();
        int port = ri.getPort();
        if (ra == null || port <= 0) {
            return;
        }
        boolean local = ra.isLoopbackAddress() || ra.isAnyLocalAddress();
        if (!local) {
            try {
                SocketAddress la = ch.getLocalAddress();
                if (la instanceof InetSocketAddress) {
                    local = ra.equals(((InetSocketAddress) la).getAddress());
                }
            } catch (IOException ignored) {
            }
        }
        if (!local) {
            return;
        }
        Session s = sessionFor(sched);
        synchronized (s) {
            s.connectingChannels.put(ch, port);
        }
        signalSelectors(sched, s);
    }

    /** Bind hook: a ServerSocket of this session started listening. */
    public static void onListening(ServerSocket ss) {
        RewindScheduler sched = activeScheduler();
        if (sched == null || ss == null || !ss.isBound()) {
            return;
        }
        sessionFor(sched).listener(ss, true);
    }

    /** Bind hook: a ServerSocketChannel of this session started listening. */
    public static void onChannelListening(ServerSocketChannel ssc) {
        RewindScheduler sched = activeScheduler();
        if (sched == null || ssc == null) {
            return;
        }
        try {
            if (ssc.getLocalAddress() == null) {
                return;
            }
        } catch (IOException e) {
            return;
        }
        sessionFor(sched).listener(ssc, true, false);
    }

    private static void onAccepted(Session s, Listener l, Socket sock) {
        if (l != null && sock != null) {
            boolean wasAnnounced;
            synchronized (s) {
                Set<String> set = s.announced.get(l.port);
                wasAnnounced = set != null && set.remove(la(sock.getInetAddress(), physicalRemotePort(sock)));
            }
            if (wasAnnounced) {
                l.connectDelta(-1);
            }
        }
        completeAcceptCount(s, l, register(s, sock, false));
    }

    private static void onChannelAccepted(Session s, Listener l, SocketChannel sc) {
        if (s == null || sc == null) {
            return;
        }
        if (l != null) {
            boolean wasAnnounced = false;
            try {
                SocketAddress remote = sc.getRemoteAddress();
                if (remote instanceof InetSocketAddress) {
                    InetSocketAddress ri = (InetSocketAddress) remote;
                    synchronized (s) {
                        Set<String> set = s.announced.get(l.port);
                        wasAnnounced = set != null && set.remove(la(ri.getAddress(), ri.getPort()));
                    }
                }
            } catch (IOException ignored) {
            }
            if (wasAnnounced) {
                l.connectDelta(-1);
            }
        }
        completeAcceptCount(s, l, registerChannel(s, sc, false));
    }

    private static void completeAcceptCount(Session s, Listener l, Endpoint ep) {
        if (ep == null || l == null) {
            return;
        }
        boolean counted = false;
        synchronized (s) {
            Endpoint client = ep.in.writerEp;
            if (client != null && client.countedListener == l && !client.acceptCounted) {
                client.acceptCounted = true;
                counted = true;
            }
        }
        if (counted) {
            l.connectDelta(-1);
        }
    }

    /** Close hook for a socket (also used by {@link RewindSocket#close()}). */
    public static void onSocketClosed(Socket sock) {
        RewindScheduler sched = activeScheduler();
        if (sched == null || sock == null) {
            return;
        }
        Session s = sessionFor(sched);
        Endpoint ep = s.endpoint(sock);
        if (ep != null) {
            ep.out.writerClosed = true;
            ep.in.readerClosed = true;
            signal(sched, ep.out, ep.out.waiters);
            signal(sched, ep.in, ep.in.waiters);
        }
        signalSelectors(sched, s);
    }

    public static void onShutdownOutput(Socket sock) {
        RewindScheduler sched = activeScheduler();
        if (sched == null || sock == null) {
            return;
        }
        Session s = sessionFor(sched);
        Endpoint ep = s.endpoint(sock);
        if (ep != null) {
            ep.out.writerClosed = true;
            signal(sched, ep.out, ep.out.waiters);
        }
        signalSelectors(sched, s);
    }

    public static void onShutdownInput(Socket sock) {
        RewindScheduler sched = activeScheduler();
        if (sched == null || sock == null) {
            return;
        }
        Session s = sessionFor(sched);
        Endpoint ep = s.endpoint(sock);
        if (ep != null) {
            ep.in.readerClosed = true;
            signal(sched, ep.in, ep.in.waiters);
        }
        signalSelectors(sched, s);
    }

    /** Close hook for a listening socket. */
    public static void onListenerClosed(ServerSocket ss) {
        RewindScheduler sched = activeScheduler();
        if (sched == null || ss == null) {
            return;
        }
        Session s = sessionFor(sched);
        Listener l = s.listener(ss, false);
        if (l != null) {
            l.closed = true;
            signal(sched, l, l.waiters);
        }
        signalSelectors(sched, s);
    }

    /** Close hook for a {@link SocketChannel} or {@link ServerSocketChannel}. */
    public static void onChannelClosed(Channel ch) {
        RewindScheduler sched = activeScheduler();
        if (sched == null || ch == null) {
            return;
        }
        Session s = sessionFor(sched);
        if (ch instanceof ServerSocketChannel) {
            Listener l = s.listenerForChannel((ServerSocketChannel) ch);
            if (l != null) {
                l.closed = true;
                signal(sched, l, l.waiters);
            }
            signalSelectors(sched, s);
            return;
        }
        if (ch instanceof SocketChannel) {
            SocketChannel sc = (SocketChannel) ch;
            Endpoint ep;
            synchronized (s) {
                s.connectingChannels.remove(sc);
                ep = s.endpointByChannel(sc);
            }
            if (ep != null) {
                ep.out.writerClosed = true;
                ep.in.readerClosed = true;
                signal(sched, ep.out, ep.out.waiters);
                signal(sched, ep.in, ep.in.waiters);
            }
            signalSelectors(sched, s);
        }
    }

    public static void onChannelShutdownOutput(SocketChannel ch) {
        RewindScheduler sched = activeScheduler();
        if (sched == null || ch == null) {
            return;
        }
        Session s = sessionFor(sched);
        Endpoint ep = s.endpointByChannel(ch);
        if (ep != null) {
            ep.out.writerClosed = true;
            signal(sched, ep.out, ep.out.waiters);
        }
        signalSelectors(sched, s);
    }

    public static void onChannelShutdownInput(SocketChannel ch) {
        RewindScheduler sched = activeScheduler();
        if (sched == null || ch == null) {
            return;
        }
        Session s = sessionFor(sched);
        Endpoint ep = s.endpointByChannel(ch);
        if (ep != null) {
            ep.in.readerClosed = true;
            signal(sched, ep.in, ep.in.waiters);
        }
        signalSelectors(sched, s);
    }

    // ------------------------------------------------------------------------------------------
    // Streams

    /** Wraps a socket input stream so reads cooperate with the scheduler; raw stream when no session is active. */
    public static InputStream wrapInput(Socket sock, InputStream raw, String loc) {
        if (raw == null || !RewindScheduler.isActive() || raw instanceof CoopInputStream) {
            return raw;
        }
        return new CoopInputStream(sock, raw, loc != null ? loc : "");
    }

    /** Wraps a socket output stream so writes are counted and flow-controlled; raw stream when inactive. */
    public static OutputStream wrapOutput(Socket sock, OutputStream raw, String loc) {
        if (raw == null || !RewindScheduler.isActive() || raw instanceof CoopOutputStream) {
            return raw;
        }
        return new CoopOutputStream(sock, raw, loc != null ? loc : "");
    }

    static final class CoopInputStream extends InputStream {
        private final Socket socket;
        private final InputStream raw;
        private final String loc;

        CoopInputStream(Socket socket, InputStream raw, String loc) {
            this.socket = socket;
            this.raw = raw;
            this.loc = loc;
        }

        @Override
        public int read() throws IOException {
            byte[] one = new byte[1];
            int n = read(one, 0, 1);
            return n <= 0 ? -1 : (one[0] & 0xff);
        }

        @Override
        public int read(byte[] b, int off, int len) throws IOException {
            if (b == null) {
                throw new NullPointerException();
            }
            if (off < 0 || len < 0 || len > b.length - off) {
                throw new IndexOutOfBoundsException();
            }
            if (len == 0) {
                return 0;
            }
            return readImpl(socket, raw, b, off, len, loc);
        }

        @Override
        public int available() throws IOException {
            RewindScheduler sched = activeScheduler();
            Endpoint ep = sched != null ? sessionFor(sched).endpoint(socket) : null;
            if (ep != null && ep.in.readerTracked() && !ep.in.readerClosed && !socket.isClosed()) {
                long pending = ep.in.written - ep.in.consumed;
                if (pending > 0) {
                    return (int) Math.min(Integer.MAX_VALUE, pending);
                }
                if (!ep.in.writerClosed) {
                    return 0;
                }
            }
            return raw.available();
        }

        @Override
        public void close() throws IOException {
            try {
                raw.close();
            } finally {
                onSocketClosed(socket);
            }
        }
    }

    static final class CoopOutputStream extends OutputStream {
        private final Socket socket;
        private final OutputStream raw;
        private final String loc;

        CoopOutputStream(Socket socket, OutputStream raw, String loc) {
            this.socket = socket;
            this.raw = raw;
            this.loc = loc;
        }

        @Override
        public void write(int b) throws IOException {
            write(new byte[]{(byte) b}, 0, 1);
        }

        @Override
        public void write(byte[] b, int off, int len) throws IOException {
            if (b == null) {
                throw new NullPointerException();
            }
            if (off < 0 || len < 0 || len > b.length - off) {
                throw new IndexOutOfBoundsException();
            }
            writeImpl(socket, raw, b, off, len, loc);
        }

        @Override
        public void flush() throws IOException {
            raw.flush();
        }

        @Override
        public void close() throws IOException {
            try {
                raw.close();
            } finally {
                onSocketClosed(socket);
            }
        }
    }

    private static int soTimeoutMs(Socket s) {
        try {
            return s.getSoTimeout();
        } catch (IOException e) {
            return 0;
        }
    }

    private static int readImpl(Socket socket, InputStream raw, byte[] b, int off, int len, String loc)
            throws IOException {
        while (true) {
            RewindScheduler sched = activeScheduler();
            Session s = sched != null ? sessionFor(sched) : null;
            Endpoint ep = s != null ? s.endpoint(socket) : null;
            Dir d = ep != null ? ep.in : null;
            if (sched == null || !sched.isIoManagedThread()) {
                int n = raw.read(b, off, len);
                if (d != null && n > 0) {
                    d.consumed(n);
                    signal(sched, d, d.waiters);
                    signalSelectors(sched, s);
                }
                return n;
            }
            if (d == null || socket.isClosed() || d.readerClosed || !d.readerTracked()) {
                return untrackedRead(sched, s, socket, raw, d, b, off, len, loc);
            }
            long pending = d.written - d.consumed;
            if (pending > 0) {
                int n = (int) Math.min(len, pending);
                if (n > 1 && sched.isTcpPartialReadEnabled()) {
                    n = Math.max(1, Math.min(n, sched.choosePartialReadCap(n, loc)));
                }
                int got = readFully(sched, socket, raw, b, off, n);
                if (got > 0) {
                    d.consumed(got);
                    signal(sched, d, d.waiters);
                    signalSelectors(sched, s);
                }
                return got;
            }
            if (d.writerClosed) {
                int n = raw.read(b, off, len);
                if (n > 0) {
                    d.consumed(n);
                    signal(sched, d, d.waiters);
                    signalSelectors(sched, s);
                }
                return n;
            }
            int timeoutMs = soTimeoutMs(socket);
            boolean ok;
            d.waiterDelta(1);
            try {
                ok = sched.awaitIoReady(d, d.readReady, timeoutMs > 0 ? timeoutMs * 1_000_000L : 0L, "socket.read", loc);
            } finally {
                d.waiterDelta(-1);
            }
            if (!ok) {
                throw new SocketTimeoutException("Read timed out");
            }
        }
    }

    /** Reads exactly {@code n} bytes the model guarantees are on their way (or fewer at EOF). */
    private static int readFully(RewindScheduler sched, Socket socket, InputStream raw, byte[] b, int off, int n)
            throws IOException {
        int got = 0;
        Object cancel = null;
        try {
            while (got < n) {
                int r = raw.read(b, off + got, n - got);
                if (r < 0) {
                    break;
                }
                got += r;
                if (got < n && cancel == null) {
                    cancel = sched.registerIoCancel(socket);
                }
            }
        } finally {
            if (cancel != null) {
                sched.unregisterIoCancel(cancel);
            }
        }
        return got == 0 && n > 0 ? -1 : got;
    }

    private static int untrackedRead(
            RewindScheduler sched, Session s, Socket socket, InputStream raw, Dir d, byte[] b, int off, int len, String loc)
            throws IOException {
        int want = len;
        if (want > 1 && sched.isTcpPartialReadEnabled()) {
            want = Math.max(1, Math.min(want, sched.choosePartialReadCap(want, loc)));
        }
        boolean ready;
        try {
            ready = raw.available() > 0;
        } catch (IOException e) {
            ready = true;
        }
        int n;
        if (ready) {
            n = raw.read(b, off, want);
        } else {
            Object tok = sched.suspendForExternalIo("socket.read", loc, socket);
            try {
                n = raw.read(b, off, want);
            } finally {
                sched.resumeFromExternalIo(tok);
            }
        }
        if (d != null && n > 0) {
            d.consumed(n);
            signal(sched, d, d.waiters);
            signalSelectors(sched, s);
        }
        return n;
    }

    private static void writeImpl(Socket socket, OutputStream raw, byte[] b, int off, int len, String loc)
            throws IOException {
        if (len == 0) {
            raw.write(b, off, 0);
            return;
        }
        RewindScheduler sched = activeScheduler();
        Session s = sched != null ? sessionFor(sched) : null;
        Endpoint ep = s != null ? s.endpoint(socket) : null;
        Dir d = ep != null ? ep.out : null;
        if (sched == null || !sched.isIoManagedThread()) {
            raw.write(b, off, len);
            if (d != null) {
                d.produced(len);
                signal(sched, d, d.waiters);
                signalSelectors(sched, s);
            }
            return;
        }
        while (len > 0) {
            if (d == null || socket.isClosed() || d.writerClosed || !d.writerFlowControlled()) {
                if (len > WINDOW) {
                    Object tok = sched.suspendForExternalIo("socket.write", loc, socket);
                    try {
                        raw.write(b, off, len);
                    } finally {
                        sched.resumeFromExternalIo(tok);
                    }
                } else {
                    raw.write(b, off, len);
                }
                if (d != null) {
                    d.produced(len);
                    signal(sched, d, d.waiters);
                    signalSelectors(sched, s);
                }
                break;
            }
            long room = WINDOW - (d.written - d.consumed);
            if (room <= 0) {
                d.waiterDelta(1);
                try {
                    sched.awaitIoReady(d, d.writeReady, 0L, "socket.write.window", loc);
                } finally {
                    d.waiterDelta(-1);
                }
                if (!sched.isIoManagedThread()) {
                    raw.write(b, off, len);
                    d.produced(len);
                    signal(sched, d, d.waiters);
                    signalSelectors(sched, s);
                    return;
                }
                continue;
            }
            int n = (int) Math.min(len, room);
            raw.write(b, off, n);
            d.produced(n);
            signal(sched, d, d.waiters);
            signalSelectors(sched, s);
            off += n;
            len -= n;
        }
        sched.checkStep(loc, "socket.write");
    }

    // ------------------------------------------------------------------------------------------
    // NIO Channels

    private static ClosedByInterruptException closeByInterrupt(Channel ch) {
        if (ch != null) {
            try {
                ch.close();
            } catch (IOException ignored) {
            }
            onChannelClosed(ch);
        }
        Thread.currentThread().interrupt();
        return new ClosedByInterruptException();
    }

    public static boolean connectChannel(SocketChannel ch, SocketAddress target, String loc) throws IOException {
        if (!ch.isBlocking()) {
            boolean connected = ch.connect(target);
            if (connected) {
                onChannelConnected(ch);
            } else {
                onChannelConnectPending(ch, target);
            }
            return connected;
        }
        RewindScheduler sched = activeScheduler();
        boolean managed = sched != null && sched.isIoManagedThread();
        boolean external = false;
        if (managed && target instanceof InetSocketAddress) {
            InetAddress addr = ((InetSocketAddress) target).getAddress();
            if (addr != null && !addr.isLoopbackAddress() && !addr.isAnyLocalAddress()) {
                external = true;
            }
        }
        boolean connected;
        if (external) {
            Object tok = sched.suspendForExternalIo("socket.connect", loc, ch);
            try {
                connected = ch.connect(target);
            } catch (ClosedByInterruptException e) {
                onChannelClosed(ch);
                throw e;
            } finally {
                sched.resumeFromExternalIo(tok);
            }
        } else {
            Object cancel = sched != null ? sched.registerIoCancel(ch) : null;
            try {
                connected = ch.connect(target);
            } catch (ClosedByInterruptException e) {
                onChannelClosed(ch);
                throw e;
            } finally {
                if (cancel != null) {
                    sched.unregisterIoCancel(cancel);
                }
            }
        }
        if (connected) {
            onChannelConnected(ch);
        }
        return connected;
    }

    public static boolean finishConnectChannel(SocketChannel ch, String loc) throws IOException {
        boolean done;
        try {
            done = ch.finishConnect();
        } catch (IOException e) {
            RewindScheduler sched = activeScheduler();
            if (sched != null && ch != null) {
                Session s = sessionFor(sched);
                synchronized (s) {
                    s.connectingChannels.remove(ch);
                }
                signalSelectors(sched, s);
            }
            throw e;
        }
        if (done) {
            onChannelConnected(ch);
        }
        return done;
    }

    public static SocketChannel acceptChannel(ServerSocketChannel ssc, String loc) throws IOException {
        if (!ssc.isBlocking()) {
            RewindScheduler sched = activeScheduler();
            Session s = sched != null ? sessionFor(sched) : null;
            Listener l = s != null ? s.listener(ssc, false, false) : null;
            if (l != null) {
                SocketChannel stashed = l.takeStashedChannel();
                if (stashed != null) {
                    onChannelAccepted(s, l, stashed);
                    return stashed;
                }
            }
            SocketChannel sc = ssc.accept();
            if (sc != null && s != null) {
                onChannelAccepted(s, l, sc);
            }
            return sc;
        }
        while (true) {
            RewindScheduler sched = activeScheduler();
            Session s = sched != null ? sessionFor(sched) : null;
            if (sched == null || !sched.isIoManagedThread()) {
                SocketChannel sc = ssc.accept();
                if (s != null && sc != null) {
                    onChannelAccepted(s, s.listener(ssc, false, false), sc);
                }
                return sc;
            }
            Listener l = s.listener(ssc, true, true);
            if (l == null) {
                return ssc.accept();
            }
            SocketChannel stashed = l.takeStashedChannel();
            if (stashed != null) {
                onChannelAccepted(s, l, stashed);
                return stashed;
            }
            if (!ssc.isOpen() || l.closed) {
                return ssc.accept();
            }
            if (l.pendingConnects > 0) {
                if (Thread.currentThread().isInterrupted()) {
                    throw closeByInterrupt(ssc);
                }
                Object cancel = sched.registerIoCancel(ssc);
                SocketChannel sc;
                try {
                    sc = ssc.accept();
                } catch (ClosedByInterruptException e) {
                    onChannelClosed(ssc);
                    throw e;
                } finally {
                    if (cancel != null) {
                        sched.unregisterIoCancel(cancel);
                    }
                }
                if (sc != null) {
                    onChannelAccepted(s, l, sc);
                }
                return sc;
            }
            if (Thread.currentThread().isInterrupted()) {
                throw closeByInterrupt(ssc);
            }
            if (sched.liveThreadCount <= 1) {
                SocketChannel immediate = null;
                synchronized (ssc.blockingLock()) {
                    boolean wasBlocking = ssc.isBlocking();
                    try {
                        if (wasBlocking) {
                            ssc.configureBlocking(false);
                        }
                        immediate = ssc.accept();
                    } finally {
                        if (wasBlocking && ssc.isOpen()) {
                            try {
                                ssc.configureBlocking(true);
                            } catch (IOException ignored) {
                            }
                        }
                    }
                }
                if (immediate != null) {
                    onChannelAccepted(s, l, immediate);
                    return immediate;
                }
            }
            l.waiterDelta(1);
            try {
                sched.awaitIoReadyInterruptible(l, l.acceptReady, 0L, "socket.accept", loc);
            } catch (InterruptedException ie) {
                throw closeByInterrupt(ssc);
            } finally {
                l.waiterDelta(-1);
            }
        }
    }

    public static int readChannel(SocketChannel ch, ByteBuffer dst, String loc) throws IOException {
        if (dst == null) {
            return ch.read(dst);
        }
        if (dst.isReadOnly() || !dst.hasRemaining()) {
            return (int) passthroughRead(ch, dst, null, 0, 0, loc);
        }
        if (!ch.isBlocking()) {
            RewindScheduler sched = activeScheduler();
            Session s = sched != null ? sessionFor(sched) : null;
            Endpoint ep = s != null ? s.endpointByChannel(ch) : null;
            Dir d = ep != null ? ep.in : null;
            int oldLimit = dst.limit();
            int rem = dst.remaining();
            if (rem > 1 && sched != null && sched.isTcpPartialReadEnabled()) {
                int cap = Math.max(1, Math.min(rem, sched.choosePartialReadCap(rem, loc)));
                if (cap < rem) {
                    dst.limit(dst.position() + cap);
                }
            }
            int n;
            try {
                n = ch.read(dst);
            } finally {
                dst.limit(oldLimit);
            }
            if (d != null) {
                if (n > 0) {
                    d.consumed(n);
                    signal(sched, d, d.waiters);
                    signalSelectors(sched, s);
                } else if (n < 0) {
                    d.writerClosed = true;
                    signal(sched, d, d.waiters);
                    signalSelectors(sched, s);
                }
            }
            return n;
        }
        while (true) {
            RewindScheduler sched = activeScheduler();
            Session s = sched != null ? sessionFor(sched) : null;
            Endpoint ep = s != null ? s.endpointByChannel(ch) : null;
            Dir d = ep != null ? ep.in : null;
            if (sched == null || !sched.isIoManagedThread()) {
                int n;
                if (s != null) {
                    s.channelReadDelta(ch, 1);
                    try {
                        n = ch.read(dst);
                    } finally {
                        s.channelReadDelta(ch, -1);
                    }
                } else {
                    n = ch.read(dst);
                }
                if (d != null) {
                    if (n > 0) {
                        d.consumed(n);
                        signal(sched, d, d.waiters);
                        signalSelectors(sched, s);
                    } else if (n < 0) {
                        d.writerClosed = true;
                        signal(sched, d, d.waiters);
                        signalSelectors(sched, s);
                    }
                }
                return n;
            }
            if (Thread.currentThread().isInterrupted()) {
                throw closeByInterrupt(ch);
            }
            if (!ch.isOpen()) {
                return (int) passthroughRead(ch, dst, null, 0, 0, loc);
            }
            if (d == null || d.readerClosed || !d.readerTracked() || s.hasActiveChannelWrite(ch)) {
                return untrackedChannelRead(sched, s, ch, d, dst, loc);
            }
            long pending = d.written - d.consumed;
            if (pending > 0) {
                int want = (int) Math.min(dst.remaining(), pending);
                if (want > 1 && sched.isTcpPartialReadEnabled()) {
                    want = Math.max(1, Math.min(want, sched.choosePartialReadCap(want, loc)));
                }
                int got = 0;
                boolean eof = false;
                boolean interrupted = false;
                int oldLimit = dst.limit();
                synchronized (ch.blockingLock()) {
                    boolean wasBlocking = ch.isBlocking();
                    if (wasBlocking) {
                        ch.configureBlocking(false);
                    }
                    dst.limit(dst.position() + want);
                    try {
                        long deadline = System.nanoTime() + PROBE_BUDGET_NS;
                        while (got < want) {
                            int r = ch.read(dst);
                            if (r > 0) {
                                got += r;
                                if (got >= want) {
                                    break;
                                }
                            } else if (r < 0) {
                                eof = true;
                                break;
                            } else {
                                if (System.nanoTime() >= deadline) {
                                    break;
                                }
                                try {
                                    Thread.sleep(1L);
                                } catch (InterruptedException ie) {
                                    interrupted = true;
                                    break;
                                }
                            }
                        }
                    } finally {
                        dst.limit(oldLimit);
                        if (wasBlocking && ch.isOpen()) {
                            ch.configureBlocking(true);
                        }
                    }
                }
                if (interrupted) {
                    if (got > 0) {
                        d.consumed(got);
                        signal(sched, d, d.waiters);
                        signalSelectors(sched, s);
                    }
                    throw closeByInterrupt(ch);
                }
                if (got > 0) {
                    d.consumed(got);
                    if (got < want && !eof) {
                        d.drifted = true;
                    }
                    if (eof) {
                        d.writerClosed = true;
                    }
                    signal(sched, d, d.waiters);
                    signalSelectors(sched, s);
                    return got;
                }
                if (eof) {
                    d.writerClosed = true;
                    signal(sched, d, d.waiters);
                    signalSelectors(sched, s);
                    return -1;
                }
                d.drifted = true;
                continue;
            }
            if (d.writerClosed) {
                int r = 0;
                boolean interrupted = false;
                int oldLimit = dst.limit();
                int rem = dst.remaining();
                synchronized (ch.blockingLock()) {
                    boolean wasBlocking = ch.isBlocking();
                    if (wasBlocking) {
                        ch.configureBlocking(false);
                    }
                    if (rem > 1 && sched.isTcpPartialReadEnabled()) {
                        int cap = Math.max(1, Math.min(rem, sched.choosePartialReadCap(rem, loc)));
                        if (cap < rem) {
                            dst.limit(dst.position() + cap);
                        }
                    }
                    try {
                        long deadline = System.nanoTime() + PROBE_BUDGET_NS;
                        while (true) {
                            r = ch.read(dst);
                            if (r != 0 || System.nanoTime() >= deadline) {
                                break;
                            }
                            try {
                                Thread.sleep(1L);
                            } catch (InterruptedException ie) {
                                interrupted = true;
                                break;
                            }
                        }
                    } finally {
                        dst.limit(oldLimit);
                        if (wasBlocking && ch.isOpen()) {
                            ch.configureBlocking(true);
                        }
                    }
                }
                if (interrupted) {
                    throw closeByInterrupt(ch);
                }
                if (r > 0) {
                    d.consumed(r);
                    signal(sched, d, d.waiters);
                    signalSelectors(sched, s);
                    return r;
                }
                if (r < 0) {
                    signal(sched, d, d.waiters);
                    signalSelectors(sched, s);
                    return -1;
                }
                d.drifted = true;
                continue;
            }
            d.waiterDelta(1);
            try {
                sched.awaitIoReadyInterruptible(d, d.readReady, 0L, "socket.read", loc);
            } catch (InterruptedException ie) {
                throw closeByInterrupt(ch);
            } finally {
                d.waiterDelta(-1);
            }
        }
    }

    private static int untrackedChannelRead(
            RewindScheduler sched, Session s, SocketChannel ch, Dir d, ByteBuffer dst, String loc)
            throws IOException {
        if (Thread.currentThread().isInterrupted()) {
            throw closeByInterrupt(ch);
        }
        int oldLimit = dst.limit();
        int rem = dst.remaining();
        if (rem > 1 && sched.isTcpPartialReadEnabled()) {
            int cap = Math.max(1, Math.min(rem, sched.choosePartialReadCap(rem, loc)));
            if (cap < rem) {
                dst.limit(dst.position() + cap);
            }
        }
        int n;
        if (s != null) {
            s.channelReadDelta(ch, 1);
        }
        try {
            Object tok = sched.suspendForExternalIo("socket.read", loc, ch);
            try {
                n = ch.read(dst);
            } catch (ClosedByInterruptException e) {
                onChannelClosed(ch);
                throw e;
            } finally {
                dst.limit(oldLimit);
                sched.resumeFromExternalIo(tok);
            }
        } finally {
            if (s != null) {
                s.channelReadDelta(ch, -1);
            }
        }
        if (d != null) {
            if (n > 0) {
                d.consumed(n);
                signal(sched, d, d.waiters);
                signalSelectors(sched, s);
            } else if (n < 0) {
                d.writerClosed = true;
                signal(sched, d, d.waiters);
                signalSelectors(sched, s);
            }
        }
        return n;
    }

    public static long readChannel(
            SocketChannel ch, ByteBuffer[] dsts, int offset, int length, String loc) throws IOException {
        if (dsts == null || offset < 0 || length < 0 || offset > dsts.length - length) {
            return ch.read(dsts, offset, length);
        }
        long totalRemaining = 0L;
        for (int i = offset; i < offset + length; i++) {
            if (dsts[i] == null || dsts[i].isReadOnly()) {
                return passthroughRead(ch, null, dsts, offset, length, loc);
            }
            totalRemaining += dsts[i].remaining();
        }
        if (!ch.isBlocking()) {
            RewindScheduler sched = activeScheduler();
            int[] oldLimits = null;
            if (totalRemaining > 1L && sched != null && sched.isTcpPartialReadEnabled()) {
                int boundedTotal = (int) Math.min(totalRemaining, Integer.MAX_VALUE);
                int cap = Math.max(1, Math.min(boundedTotal, sched.choosePartialReadCap(boundedTotal, loc)));
                if (cap < totalRemaining) {
                    oldLimits = new int[length];
                    int budget = cap;
                    for (int i = 0; i < length; i++) {
                        ByteBuffer buf = dsts[offset + i];
                        oldLimits[i] = buf.limit();
                        int rem = buf.remaining();
                        if (budget <= 0) {
                            buf.limit(buf.position());
                        } else if (rem > budget) {
                            buf.limit(buf.position() + budget);
                            budget = 0;
                        } else {
                            budget -= rem;
                        }
                    }
                }
            }
            long n;
            try {
                n = ch.read(dsts, offset, length);
            } finally {
                if (oldLimits != null) {
                    for (int i = 0; i < length; i++) {
                        dsts[offset + i].limit(oldLimits[i]);
                    }
                }
            }
            if (sched != null) {
                Session s = sessionFor(sched);
                Endpoint ep = s.endpointByChannel(ch);
                Dir d = ep != null ? ep.in : null;
                if (d != null) {
                    if (n > 0) {
                        d.consumed(n);
                        signal(sched, d, d.waiters);
                        signalSelectors(sched, s);
                    } else if (n < 0) {
                        d.writerClosed = true;
                        signal(sched, d, d.waiters);
                        signalSelectors(sched, s);
                    }
                }
            }
            return n;
        }
        for (int i = offset; i < offset + length; i++) {
            if (dsts[i].hasRemaining()) {
                return readChannel(ch, dsts[i], loc);
            }
        }
        return passthroughRead(ch, null, dsts, offset, length, loc);
    }

    private static long passthroughRead(
            SocketChannel ch, ByteBuffer dst, ByteBuffer[] dsts, int offset, int length, String loc)
            throws IOException {
        RewindScheduler sched = activeScheduler();
        Session s = sched != null ? sessionFor(sched) : null;
        if (sched == null || s == null) {
            return dst != null ? ch.read(dst) : ch.read(dsts, offset, length);
        }
        if (!sched.isIoManagedThread()) {
            s.channelReadDelta(ch, 1);
            try {
                return dst != null ? ch.read(dst) : ch.read(dsts, offset, length);
            } finally {
                s.channelReadDelta(ch, -1);
            }
        }
        if (s.hasActiveChannelRead(ch)) {
            // JDK SocketChannelImpl.read() acquires readLock before checking remaining() == 0; suspend
            // the turn so waiting on another active reader's readLock cannot deadlock the scheduler.
            s.channelReadDelta(ch, 1);
            try {
                Object tok = sched.suspendForExternalIo("socket.read", loc, ch);
                try {
                    return dst != null ? ch.read(dst) : ch.read(dsts, offset, length);
                } catch (ClosedByInterruptException e) {
                    onChannelClosed(ch);
                    throw e;
                } finally {
                    sched.resumeFromExternalIo(tok);
                }
            } finally {
                s.channelReadDelta(ch, -1);
            }
        }
        try {
            return dst != null ? ch.read(dst) : ch.read(dsts, offset, length);
        } catch (ClosedByInterruptException e) {
            onChannelClosed(ch);
            throw e;
        }
    }

    private static void acquireWriteLock(
            RewindScheduler sched, SocketChannel ch, ChannelWriteLock wlock, String loc) throws IOException {
        if (sched == null || wlock == null) {
            return;
        }
        Thread me = Thread.currentThread();
        if (!sched.isIoManagedThread()) {
            acquireWriteLockUnmanaged(ch, wlock, me);
            return;
        }
        boolean blocking = ch.isBlocking();
        while (true) {
            if (blocking && Thread.currentThread().isInterrupted()) {
                throw closeByInterrupt(ch);
            }
            if (wlock.tryAcquire(me)) {
                return;
            }
            wlock.waiterDelta(1);
            try {
                if (blocking) {
                    sched.awaitIoReadyInterruptible(wlock, wlock.unlocked, 0L, "socket.write.lock", loc);
                } else {
                    sched.awaitIoReady(wlock, wlock.unlocked, 0L, "socket.write.lock", loc);
                }
            } catch (InterruptedException ie) {
                if (ch.isBlocking()) {
                    throw closeByInterrupt(ch);
                }
                Thread.currentThread().interrupt();
            } finally {
                wlock.waiterDelta(-1);
            }
            blocking = ch.isBlocking();
            if (!sched.isIoManagedThread()) {
                acquireWriteLockUnmanaged(ch, wlock, me);
                return;
            }
        }
    }

    private static void acquireWriteLockUnmanaged(
            SocketChannel ch, ChannelWriteLock wlock, Thread me) throws IOException {
        boolean interrupted = false;
        synchronized (wlock) {
            try {
                while (wlock.owner != null && wlock.owner != me) {
                    if (ch.isBlocking() && Thread.currentThread().isInterrupted()) {
                        throw closeByInterrupt(ch);
                    }
                    try {
                        wlock.wait();
                    } catch (InterruptedException ie) {
                        if (ch.isBlocking()) {
                            throw closeByInterrupt(ch);
                        }
                        interrupted = true;
                    }
                }
                wlock.owner = me;
                wlock.depth++;
            } finally {
                if (interrupted) {
                    Thread.currentThread().interrupt();
                }
            }
        }
    }

    private static void releaseWriteLock(RewindScheduler sched, ChannelWriteLock wlock) {
        if (wlock == null) {
            return;
        }
        wlock.release(Thread.currentThread());
        signal(sched, wlock, wlock.waiters);
    }

    public static int writeChannel(SocketChannel ch, ByteBuffer src, String loc) throws IOException {
        if (src == null || !src.hasRemaining()) {
            return ch.write(src);
        }
        RewindScheduler sched = activeScheduler();
        if (sched == null) {
            return ch.write(src);
        }
        Session s = sessionFor(sched);
        ChannelWriteLock wlock = s.writeLockFor(ch);
        acquireWriteLock(sched, ch, wlock, loc);
        try {
            return writeSingleBufferLocked(sched, s, ch, src, loc);
        } finally {
            releaseWriteLock(sched, wlock);
        }
    }

    private static int writeChannelNonBlockingOnce(
            SocketChannel ch, ByteBuffer src, int maxChunk) throws IOException {
        synchronized (ch.blockingLock()) {
            if (!ch.isOpen()) {
                return ch.write(src);
            }
            boolean wasBlocking = ch.isBlocking();
            if (wasBlocking) {
                ch.configureBlocking(false);
            }
            int oldLimit = src.limit();
            if (maxChunk > 0 && src.remaining() > maxChunk) {
                src.limit(src.position() + maxChunk);
            }
            try {
                return ch.write(src);
            } catch (ClosedByInterruptException e) {
                onChannelClosed(ch);
                throw e;
            } finally {
                src.limit(oldLimit);
                if (wasBlocking && ch.isOpen()) {
                    try {
                        ch.configureBlocking(true);
                    } catch (ClosedChannelException ignored) {
                    }
                }
            }
        }
    }

    private static int waitUntrackedChannelWrite(
            RewindScheduler sched, Session s, SocketChannel ch, Dir d, ByteBuffer src, String loc)
            throws IOException {
        Object tok = sched.suspendForExternalIo("socket.write", loc, ch);
        boolean handedOff = sched.isExternalIoHandedOff(tok);
        int wrote = 0;
        try {
            if (handedOff) {
                while (src.hasRemaining() && ch.isOpen() && !sched.isAbortedOrFinished()) {
                    if (Thread.currentThread().isInterrupted()) {
                        throw closeByInterrupt(ch);
                    }
                    int n;
                    if (s.hasActiveChannelRead(ch)) {
                        s.channelWriteDelta(ch, 1);
                        try {
                            n = ch.write(src);
                        } catch (ClosedByInterruptException e) {
                            onChannelClosed(ch);
                            throw e;
                        } finally {
                            s.channelWriteDelta(ch, -1);
                        }
                    } else {
                        n = writeChannelNonBlockingOnce(ch, src, 0);
                    }
                    if (n > 0) {
                        wrote += n;
                        if (d != null) {
                            d.produced(n);
                            signal(sched, d, d.waiters);
                            signalSelectors(sched, s);
                        }
                        break;
                    }
                    if (!ch.isBlocking()) {
                        break;
                    }
                    try {
                        Thread.sleep(1L);
                    } catch (InterruptedException ie) {
                        throw closeByInterrupt(ch);
                    }
                }
            }
        } finally {
            sched.resumeFromExternalIo(tok);
        }
        if (!handedOff && src.hasRemaining() && ch.isOpen() && ch.isBlocking() && sched.isIoManagedThread()) {
            try {
                Thread.sleep(1L);
            } catch (InterruptedException ie) {
                throw closeByInterrupt(ch);
            }
            sched.yieldForBlockingIo("socket.write", loc);
        }
        return wrote;
    }

    private static int writeSingleBufferLocked(
            RewindScheduler sched, Session s, SocketChannel ch, ByteBuffer src, String loc) throws IOException {
        if (!ch.isBlocking()) {
            int n = ch.write(src);
            if (n > 0) {
                Endpoint ep = s.endpointByChannel(ch);
                Dir d = ep != null ? ep.out : null;
                if (d != null) {
                    d.produced(n);
                    signal(sched, d, d.waiters);
                    signalSelectors(sched, s);
                }
            }
            return n;
        }
        if (!sched.isIoManagedThread()) {
            int n;
            s.channelWriteDelta(ch, 1);
            try {
                n = ch.write(src);
            } finally {
                s.channelWriteDelta(ch, -1);
            }
            if (n > 0) {
                Endpoint ep = s.endpointByChannel(ch);
                Dir d = ep != null ? ep.out : null;
                if (d != null) {
                    d.produced(n);
                    signal(sched, d, d.waiters);
                    signalSelectors(sched, s);
                }
            }
            return n;
        }
        if (Thread.currentThread().isInterrupted()) {
            throw closeByInterrupt(ch);
        }
        Endpoint ep = s.endpointByChannel(ch);
        Dir d = ep != null ? ep.out : null;
        if (!ch.isOpen()) {
            return ch.write(src);
        }
        int total = 0;
        while (src.hasRemaining()) {
            if (!ch.isOpen()) {
                int n = ch.write(src);
                if (n > 0) {
                    total += n;
                }
                break;
            }
            if (!ch.isBlocking() || !sched.isIoManagedThread()) {
                int n = ch.write(src);
                if (n > 0) {
                    total += n;
                    if (d != null) {
                        d.produced(n);
                        signal(sched, d, d.waiters);
                        signalSelectors(sched, s);
                    }
                }
                if (!ch.isBlocking() || n <= 0) {
                    break;
                }
                continue;
            }
            if (Thread.currentThread().isInterrupted()) {
                throw closeByInterrupt(ch);
            }
            boolean flowControlled = d != null && !d.writerClosed && d.writerFlowControlled();
            int maxChunk = 0;
            if (flowControlled) {
                long room = WINDOW - (d.written - d.consumed);
                if (room <= 0) {
                    d.waiterDelta(1);
                    try {
                        sched.awaitIoReadyInterruptible(d, d.writeReady, 0L, "socket.write.window", loc);
                    } catch (InterruptedException ie) {
                        throw closeByInterrupt(ch);
                    } finally {
                        d.waiterDelta(-1);
                    }
                    continue;
                }
                maxChunk = (int) Math.min(src.remaining(), room);
            }
            boolean canToggleBlocking = !s.hasActiveChannelRead(ch);
            if (!canToggleBlocking) {
                // Never call configureBlocking(false) while another thread is actively in a blocking
                // read on the same channel: JDK SocketChannelImpl.implConfigureBlocking acquires readLock
                // and deadlocks against an active blocking read in SocketDispatcher.read0 (X-JVM-01).
                int oldLimit = src.limit();
                if (maxChunk > 0 && src.remaining() > maxChunk) {
                    src.limit(src.position() + maxChunk);
                }
                int n;
                s.channelWriteDelta(ch, 1);
                try {
                    Object tok = sched.suspendForExternalIo("socket.write", loc, ch);
                    try {
                        n = ch.write(src);
                    } catch (ClosedByInterruptException e) {
                        onChannelClosed(ch);
                        throw e;
                    } finally {
                        src.limit(oldLimit);
                        sched.resumeFromExternalIo(tok);
                    }
                } finally {
                    s.channelWriteDelta(ch, -1);
                }
                if (n > 0) {
                    total += n;
                    if (d != null) {
                        d.produced(n);
                        signal(sched, d, d.waiters);
                        signalSelectors(sched, s);
                    }
                    if (!src.hasRemaining()) {
                        break;
                    }
                    continue;
                }
                if (!ch.isOpen() || !ch.isBlocking() || !sched.isIoManagedThread()) {
                    break;
                }
                sched.yieldForBlockingIo("socket.write", loc);
                continue;
            }
            int n = writeChannelNonBlockingOnce(ch, src, maxChunk);
            if (n > 0) {
                total += n;
                if (d != null) {
                    d.produced(n);
                    signal(sched, d, d.waiters);
                    signalSelectors(sched, s);
                }
                continue;
            }
            if (Thread.currentThread().isInterrupted()) {
                throw closeByInterrupt(ch);
            }
            if (!ch.isOpen() || !ch.isBlocking() || !sched.isIoManagedThread()) {
                continue;
            }
            if (d != null && d.readerEp != null && !d.writerClosed && !d.readerClosed) {
                final long prevConsumed = d.consumed;
                final long prevProbeSeq = d.writeProbeSeq;
                BooleanSupplier spaceReady = d.drifted
                        ? () -> d.consumed > prevConsumed || d.writeProbeSeq != prevProbeSeq
                                || d.readerClosed || d.writerClosed
                        : () -> d.consumed > prevConsumed || d.writeProbeSeq != prevProbeSeq
                                || d.readerClosed || d.writerClosed || d.drifted;
                d.writeWaiterDelta(1);
                d.waiterDelta(1);
                try {
                    sched.awaitIoReadyInterruptible(d, spaceReady, 0L, "socket.write.window", loc);
                } catch (InterruptedException ie) {
                    throw closeByInterrupt(ch);
                } finally {
                    d.waiterDelta(-1);
                    d.writeWaiterDelta(-1);
                }
                continue;
            }
            total += waitUntrackedChannelWrite(sched, s, ch, d, src, loc);
        }
        sched.checkStep(loc, "socket.write");
        return total;
    }

    public static long writeChannel(
            SocketChannel ch, ByteBuffer[] srcs, int offset, int length, String loc) throws IOException {
        if (srcs == null) {
            throw new NullPointerException();
        }
        if (offset < 0 || length < 0 || offset > srcs.length - length) {
            throw new IndexOutOfBoundsException();
        }
        boolean anyRemaining = false;
        for (int i = offset; i < offset + length; i++) {
            if (srcs[i] == null) {
                throw new NullPointerException();
            }
            if (srcs[i].hasRemaining()) {
                anyRemaining = true;
            }
        }
        if (!anyRemaining) {
            return ch.write(srcs, offset, length);
        }
        RewindScheduler sched = activeScheduler();
        if (sched == null) {
            return ch.write(srcs, offset, length);
        }
        Session s = sessionFor(sched);
        ChannelWriteLock wlock = s.writeLockFor(ch);
        acquireWriteLock(sched, ch, wlock, loc);
        try {
            if (!ch.isBlocking() || !sched.isIoManagedThread()) {
                long n;
                if (ch.isBlocking()) {
                    s.channelWriteDelta(ch, 1);
                    try {
                        n = ch.write(srcs, offset, length);
                    } finally {
                        s.channelWriteDelta(ch, -1);
                    }
                } else {
                    n = ch.write(srcs, offset, length);
                }
                if (n > 0) {
                    Endpoint ep = s.endpointByChannel(ch);
                    Dir d = ep != null ? ep.out : null;
                    if (d != null) {
                        d.produced(n);
                        signal(sched, d, d.waiters);
                        signalSelectors(sched, s);
                    }
                }
                return n;
            }
            long total = 0L;
            for (int i = offset; i < offset + length; i++) {
                if (srcs[i].hasRemaining()) {
                    total += writeSingleBufferLocked(sched, s, ch, srcs[i], loc);
                    if (srcs[i].hasRemaining()) {
                        break;
                    }
                }
            }
            return total;
        } finally {
            releaseWriteLock(sched, wlock);
        }
    }

    // ------------------------------------------------------------------------------------------
    // Selector readiness & drift helpers (used by RewindScheduler.cooperativeSelect)

    static boolean hasAlreadySelectedReadyKey(Selector sel) {
        if (sel == null) {
            return false;
        }
        try {
            if (!sel.isOpen()) {
                return false;
            }
            for (SelectionKey key : sel.selectedKeys()) {
                if (key != null && key.isValid() && (key.readyOps() & key.interestOps()) != 0) {
                    return true;
                }
            }
            return false;
        } catch (Throwable ignored) {
            return false;
        }
    }

    static boolean isSelectorModelReady(RewindScheduler sched, Selector sel) {
        if (sched == null || sel == null) {
            return true;
        }
        try {
            if (!sel.isOpen()) {
                return true;
            }
            Session s = sessionFor(sched);
            for (SelectionKey key : sel.keys()) {
                if (!key.isValid()) {
                    continue;
                }
                int ops = key.interestOps();
                SelectableChannel ch = key.channel();
                if ((ops & SelectionKey.OP_ACCEPT) != 0 && ch instanceof ServerSocketChannel) {
                    Listener l = s.listenerForChannel((ServerSocketChannel) ch);
                    if (l != null && (l.pendingConnects > 0 || l.closed || l.stashedChannel != null)) {
                        return true;
                    }
                }
                if (ch instanceof SocketChannel) {
                    SocketChannel sc = (SocketChannel) ch;
                    if ((ops & SelectionKey.OP_CONNECT) != 0) {
                        if (s.isConnectPending(sc)) {
                            return true;
                        }
                    }
                    Endpoint ep = s.endpointByChannel(sc);
                    if ((ops & SelectionKey.OP_READ) != 0) {
                        if (ep != null && ep.in.readerTracked()
                                && (ep.in.written > ep.in.consumed || ep.in.writerClosed || ep.in.readerClosed)) {
                            return true;
                        }
                    }
                    if ((ops & SelectionKey.OP_WRITE) != 0) {
                        if (ep != null && !ep.out.drifted && (!ep.out.writerFlowControlled()
                                || (ep.out.written - ep.out.consumed < WINDOW)
                                || ep.out.readerClosed || ep.out.writerClosed)) {
                            return true;
                        }
                    }
                }
            }
            return false;
        } catch (Throwable t) {
            return true;
        }
    }

    static boolean hasUntrackedSelectorChannels(RewindScheduler sched, Selector sel) {
        if (sched == null || sel == null) {
            return true;
        }
        try {
            if (!sel.isOpen()) {
                return true;
            }
            Session s = sessionFor(sched);
            for (SelectionKey key : sel.keys()) {
                if (!key.isValid()) {
                    continue;
                }
                SelectableChannel ch = key.channel();
                if (ch instanceof ServerSocketChannel) {
                    Listener l = s.listenerForChannel((ServerSocketChannel) ch);
                    if (l == null || l.lazy) {
                        return true;
                    }
                } else if (ch instanceof SocketChannel) {
                    Endpoint ep = s.endpointByChannel((SocketChannel) ch);
                    if (ep == null || !ep.in.readerTracked()) {
                        return true;
                    }
                } else {
                    return true;
                }
            }
            return false;
        } catch (Throwable t) {
            return true;
        }
    }

    static void markReadySelectorChannelsDrifted(RewindScheduler sched, Selector sel) {
        if (sched == null || sel == null) {
            return;
        }
        try {
            if (!sel.isOpen()) {
                return;
            }
            Session s = sessionFor(sched);
            for (SelectionKey key : sel.keys()) {
                if (!key.isValid()) {
                    continue;
                }
                int ops = key.interestOps();
                SelectableChannel ch = key.channel();
                if ((ops & SelectionKey.OP_ACCEPT) != 0 && ch instanceof ServerSocketChannel) {
                    Listener l = s.listenerForChannel((ServerSocketChannel) ch);
                    if (l != null && l.pendingConnects > 0) {
                        synchronized (l) {
                            l.pendingConnects = 0;
                        }
                    }
                }
                if (ch instanceof SocketChannel) {
                    SocketChannel sc = (SocketChannel) ch;
                    if ((ops & SelectionKey.OP_CONNECT) != 0 && s.isConnectPending(sc)) {
                        synchronized (s) {
                            s.connectingChannels.remove(sc);
                        }
                    }
                    Endpoint ep = s.endpointByChannel(sc);
                    if (ep != null) {
                        if ((ops & SelectionKey.OP_READ) != 0 && ep.in.readerTracked()
                                && (ep.in.written > ep.in.consumed || ep.in.writerClosed || ep.in.readerClosed)) {
                            ep.in.drifted = true;
                        }
                        if ((ops & SelectionKey.OP_WRITE) != 0 && !ep.out.drifted
                                && (!ep.out.writerFlowControlled()
                                || (ep.out.written - ep.out.consumed < WINDOW)
                                || ep.out.readerClosed || ep.out.writerClosed)) {
                            ep.out.drifted = true;
                        }
                    }
                }
            }
        } catch (Throwable ignored) {
        }
    }

    // ------------------------------------------------------------------------------------------
    // Accept

    /**
     * Cooperative accept. Accepts for real only when a connection is known to be queued (a tracked client
     * connected, or the deadlock-time probe found one), otherwise waits virtually; an application SO_TIMEOUT
     * is a virtual deadline. Never mutates SO_TIMEOUT outside the deadlock-time probe.
     */
    public static Socket accept(ServerSocket ss, RawAccept raw, String loc) throws IOException {
        while (true) {
            RewindScheduler sched = activeScheduler();
            Session s = sched != null ? sessionFor(sched) : null;
            if (sched == null || !sched.isIoManagedThread()) {
                Socket sock = raw.accept();
                if (s != null) {
                    onAccepted(s, s.listener(ss, false), sock);
                }
                return sock;
            }
            Listener l = s.listener(ss, true, true);
            if (l == null) {
                return raw.accept();
            }
            Socket stashed = l.takeStashed();
            if (stashed != null) {
                onAccepted(s, l, stashed);
                return stashed;
            }
            if (ss.isClosed() || l.closed || l.pendingConnects > 0) {
                Socket sock = raw.accept();
                onAccepted(s, l, sock);
                return sock;
            }
            int timeoutMs;
            try {
                timeoutMs = ss.getSoTimeout();
            } catch (IOException e) {
                timeoutMs = 0;
            }
            boolean ok;
            l.rawAcceptor = raw;
            l.waiterDelta(1);
            try {
                ok = sched.awaitIoReady(l, l.acceptReady, timeoutMs > 0 ? timeoutMs * 1_000_000L : 0L, "socket.accept", loc);
            } finally {
                l.waiterDelta(-1);
            }
            if (!ok) {
                throw new SocketTimeoutException("Accept timed out");
            }
        }
    }

    // ------------------------------------------------------------------------------------------
    // Abort cleanup (F-NET-02)

    static void closeAllForAbort(RewindScheduler sched) {
        Session s = session;
        if (sched == null || s == null || s.owner != sched) {
            return;
        }
        List<Closeable> toClose = new ArrayList<>();
        synchronized (s) {
            for (Socket sock : s.endpoints.keySet()) {
                if (sock != null && !sock.isClosed()) {
                    toClose.add(sock);
                }
            }
            for (SocketChannel ch : s.channelEndpoints.keySet()) {
                if (ch != null && ch.isOpen()) {
                    toClose.add(ch);
                }
            }
            for (SocketChannel ch : s.connectingChannels.keySet()) {
                if (ch != null && ch.isOpen()) {
                    toClose.add(ch);
                }
            }
            for (Listener l : s.listeners.values()) {
                if (l.server != null && !l.server.isClosed()) {
                    toClose.add(l.server);
                }
                if (l.serverChannel != null && l.serverChannel.isOpen()) {
                    toClose.add(l.serverChannel);
                }
                if (l.stashed != null && !l.stashed.isClosed()) {
                    toClose.add(l.stashed);
                }
                if (l.stashedChannel != null && l.stashedChannel.isOpen()) {
                    toClose.add(l.stashedChannel);
                }
            }
        }
        for (int i = 0; i < toClose.size(); i++) {
            try {
                toClose.get(i).close();
            } catch (Throwable ignored) {
            }
        }
    }

    // ------------------------------------------------------------------------------------------
    // Deadlock-time soundness probe (called by the scheduler under its lock)

    /**
     * Re-checks real readiness for virtual I/O waits before the scheduler declares a deadlock. A key is ready
     * when the model was wrong: bytes, EOF or a close arrived through a path the hooks did not see (the
     * direction is marked drifted), or a connection is queued that no hooked client announced (it is accepted
     * and stashed for the waiter). Bounded by a few tens of milliseconds of wall time.
     */
    static List<Object> probeRealReadiness(List<Object> keys) {
        List<Object> ready = new ArrayList<>();
        boolean suspect = anySuspect(keys);
        boolean writeProbeWait = hasPendingWriteProbe(keys);
        long budgetNs = writeProbeWait ? WRITE_PROBE_BUDGET_NS : PROBE_BUDGET_NS;
        long deadline = System.nanoTime() + budgetNs;
        int pass = 0;
        while (true) {
            for (int i = 0; i < keys.size(); i++) {
                Object k = keys.get(i);
                if (!ready.contains(k) && probeOnce(k)) {
                    ready.add(k);
                }
            }
            // A fully hooked world needs one non-sleeping pass; the bounded wall wait (bytes or a connection
            // still in flight, or Linux delayed ACK freeing OP_WRITE when model buffer is empty) is only paid
            // when a key has an unhooked peer or a writer waiting on OP_WRITE with a reader waiting on the dir.
            if (!ready.isEmpty() || System.nanoTime() >= deadline || (!suspect && !writeProbeWait)) {
                return ready;
            }
            if (pass++ == 0 && !suspect) {
                java.util.concurrent.locks.LockSupport.parkNanos(200_000L);
                continue;
            }
            try {
                Thread.sleep(1L);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                return ready;
            }
        }
    }

    private static boolean hasPendingWriteProbe(List<Object> keys) {
        for (int i = 0; i < keys.size(); i++) {
            Object k = keys.get(i);
            if (k instanceof Dir) {
                Dir d = (Dir) k;
                if (d.writeWaiters > 0 && d.written - d.consumed < WINDOW
                        && (d.written <= d.consumed || d.waiters > d.writeWaiters)) {
                    return true;
                }
            }
        }
        return false;
    }

    private static boolean anySuspect(List<Object> keys) {
        for (int i = 0; i < keys.size(); i++) {
            Object k = keys.get(i);
            if (k instanceof Listener && ((Listener) k).lazy) {
                return true;
            }
            if (k instanceof Dir && (((Dir) k).writerEp == null || ((Dir) k).readerEp == null)) {
                return true;
            }
        }
        return false;
    }

    private static boolean probeOnce(Object key) {
        try {
            if (key instanceof Dir) {
                return probeDir((Dir) key);
            }
            if (key instanceof Listener) {
                return probeListener((Listener) key);
            }
        } catch (IOException | RuntimeException ignored) {
            return false;
        }
        return false;
    }

    private static boolean probeChannelReady(SocketChannel ch, int ops) throws IOException {
        Session cur = session;
        if (cur != null && (cur.hasActiveChannelRead(ch) || cur.hasActiveChannelWrite(ch))) {
            return false;
        }
        synchronized (ch.blockingLock()) {
            if (ch.isBlocking()) {
                Selector tempSel = null;
                SelectionKey key = null;
                ch.configureBlocking(false);
                try {
                    tempSel = Selector.open();
                    key = ch.register(tempSel, ops);
                    return tempSel.selectNow() > 0;
                } finally {
                    if (key != null) {
                        key.cancel();
                    }
                    if (tempSel != null) {
                        try {
                            tempSel.close();
                        } catch (IOException ignored) {
                        }
                    }
                    if (ch.isOpen()) {
                        try {
                            ch.configureBlocking(true);
                        } catch (ClosedChannelException ignored) {
                        }
                    }
                }
            }
        }
        return false;
    }

    private static boolean probeDir(Dir d) throws IOException {
        Endpoint w = d.writerEp;
        Endpoint r = d.readerEp;
        if (w != null && w.isOutputShutdown()) {
            d.writerClosed = true;
            return true;
        }
        if (r != null && r.isInputShutdown()) {
            d.readerClosed = true;
            return true;
        }
        if (r == null) {
            // A writer waits on the window of a connection whose accept never went through the hooks.
            d.drifted = true;
            return true;
        }
        if (d.writeWaiters > 0 && d.written - d.consumed < WINDOW && w != null) {
            SocketChannel wch = w.channel != null ? w.channel : (w.socket != null ? w.socket.getChannel() : null);
            if (wch != null && wch.isOpen() && probeChannelReady(wch, SelectionKey.OP_WRITE)) {
                d.markWriteProbeReady();
                return true;
            }
        }
        if (d.written - d.consumed <= 0) {
            if (r.socket != null && r.socket.getChannel() == null && rawInputOf(r).available() > 0) {
                // Bytes arrived that no hooked writer accounted for.
                d.drifted = true;
                return true;
            }
            SocketChannel ch = r.channel != null ? r.channel : (r.socket != null ? r.socket.getChannel() : null);
            if (ch != null && ch.isOpen() && probeChannelReady(ch, SelectionKey.OP_READ)) {
                d.drifted = true;
                return true;
            }
        }
        return false;
    }

    private static boolean probeListener(Listener l) throws IOException {
        if (l.serverChannel != null) {
            if (!l.serverChannel.isOpen()) {
                l.closed = true;
                return true;
            }
            if (l.stashedChannel != null) {
                return true;
            }
            SocketChannel sc = null;
            synchronized (l.serverChannel.blockingLock()) {
                if (l.serverChannel.isBlocking()) {
                    l.serverChannel.configureBlocking(false);
                    try {
                        sc = l.serverChannel.accept();
                    } finally {
                        if (l.serverChannel.isOpen()) {
                            l.serverChannel.configureBlocking(true);
                        }
                    }
                }
            }
            if (sc != null) {
                synchronized (l) {
                    l.stashedChannel = sc;
                }
                return true;
            }
            return false;
        }
        if (l.server == null) {
            return false;
        }
        if (l.server.isClosed()) {
            l.closed = true;
            return true;
        }
        RawAccept raw = l.rawAcceptor;
        if (raw == null || l.stashed != null) {
            return l.stashed != null;
        }
        int old = l.server.getSoTimeout();
        try {
            l.server.setSoTimeout(1);
            Socket s = raw.accept();
            synchronized (l) {
                l.stashed = s;
            }
            return true;
        } catch (SocketTimeoutException e) {
            return false;
        } finally {
            try {
                l.server.setSoTimeout(old);
            } catch (IOException ignored) {
            }
        }
    }
}
