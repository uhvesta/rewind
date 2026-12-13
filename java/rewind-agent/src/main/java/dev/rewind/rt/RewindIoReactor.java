package dev.rewind.rt;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.SocketTimeoutException;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.IdentityHashMap;
import java.util.List;
import java.util.Map;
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
    }

    static final class Endpoint {
        final Socket socket;
        final Dir in;
        final Dir out;
        volatile InputStream rawIn;
        Listener countedListener;
        boolean acceptCounted;

        Endpoint(Socket socket, Dir in, Dir out) {
            this.socket = socket;
            this.in = in;
            this.out = out;
        }
    }

    /** Functional raw accept: {@code ServerSocket::accept} or {@code RewindServerSocket::rawAccept}. */
    public interface RawAccept {
        Socket accept() throws IOException;
    }

    static final class Listener {
        final int port;
        final ServerSocket server;
        volatile int pendingConnects;
        volatile boolean closed;
        volatile Socket stashed;
        volatile RawAccept rawAcceptor;
        volatile int waiters;
        /** Registered at accept time rather than at a hooked bind: unhooked clients may connect to it. */
        volatile boolean lazy;
        final BooleanSupplier acceptReady = () -> pendingConnects > 0 || closed || stashed != null;

        Listener(int port, ServerSocket server) {
            this.port = port;
            this.server = server;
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
    }

    static final class Session {
        final RewindScheduler owner;
        final Map<Socket, Endpoint> endpoints = new IdentityHashMap<>();
        final Map<String, Dir> dirs = new HashMap<>();
        final Map<Integer, Listener> listeners = new HashMap<>();
        /**
         * Hooked connects whose model endpoint is not counted through {@link Endpoint#countedListener}: clients
         * that connected before the target listener was known to the session, and SocketChannel clients (whose
         * bytes are not accounted until M2). Keyed by target port, values are the clients' "ip:port".
         */
        final Map<Integer, java.util.Set<String>> announced = new HashMap<>();

        Session(RewindScheduler owner) {
            this.owner = owner;
        }

        synchronized Endpoint endpoint(Socket s) {
            return endpoints.get(s);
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
            if (l != null && l.server != ss) {
                if (!create) {
                    return null;
                }
                l = null;
            }
            if (l == null && create) {
                l = new Listener(port, ss);
                l.lazy = lazy;
                listeners.put(port, l);
                java.util.Set<String> early = announced.get(port);
                if (early != null && !early.isEmpty()) {
                    l.connectDelta(early.size());
                }
            }
            return l;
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

    private static Endpoint endpointOf(Socket s) {
        RewindScheduler sched = activeScheduler();
        if (sched == null) {
            return null;
        }
        return sessionFor(sched).endpoint(s);
    }

    static int physicalLocalPort(ServerSocket ss) {
        return ss instanceof RewindServerSocket ? ((RewindServerSocket) ss).getPhysicalLocalPort() : ss.getLocalPort();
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
        String l = la.getHostAddress() + ":" + lp;
        String r = ra.getHostAddress() + ":" + rp;
        synchronized (s) {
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
            Endpoint ep = new Endpoint(sock, in, out);
            out.writerEp = ep;
            out.writerReg = true;
            in.readerEp = ep;
            in.readerReg = true;
            s.endpoints.put(sock, ep);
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
            java.util.Set<String> set = s.announced.get(targetPort);
            if (set == null) {
                set = new java.util.HashSet<>();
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
    }

    /**
     * SocketChannel connect hook (blocking connect, or a non-blocking connect that completed at once). The
     * channel's bytes are not accounted in M1, so both directions stay untracked; the connection is only
     * announced to the target listener so that a cooperative accept takes it without a deadlock-time probe.
     */
    public static void onChannelConnected(java.nio.channels.SocketChannel ch) {
        RewindScheduler sched = activeScheduler();
        if (sched == null || ch == null || !ch.isConnected()) {
            return;
        }
        try {
            java.net.SocketAddress local = ch.getLocalAddress();
            java.net.SocketAddress remote = ch.getRemoteAddress();
            if (!(local instanceof java.net.InetSocketAddress) || !(remote instanceof java.net.InetSocketAddress)) {
                return;
            }
            java.net.InetSocketAddress li = (java.net.InetSocketAddress) local;
            java.net.InetSocketAddress ri = (java.net.InetSocketAddress) remote;
            if (ri.getAddress() == null || !(ri.getAddress().isLoopbackAddress() || ri.getAddress().equals(li.getAddress()))) {
                return;
            }
            announce(sessionFor(sched), la(li.getAddress(), li.getPort()), ri.getPort());
        } catch (IOException ignored) {
        }
    }

    /** Bind hook: a ServerSocket of this session started listening. */
    public static void onListening(ServerSocket ss) {
        RewindScheduler sched = activeScheduler();
        if (sched == null || ss == null || !ss.isBound()) {
            return;
        }
        sessionFor(sched).listener(ss, true);
    }

    private static void onAccepted(Session s, Listener l, Socket sock) {
        if (l != null && sock != null) {
            boolean wasAnnounced;
            synchronized (s) {
                java.util.Set<String> set = s.announced.get(l.port);
                wasAnnounced = set != null && set.remove(la(sock.getInetAddress(), physicalRemotePort(sock)));
            }
            if (wasAnnounced) {
                l.connectDelta(-1);
            }
        }
        Endpoint ep = register(s, sock, false);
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
        Endpoint ep = endpointOf(sock);
        if (ep == null) {
            return;
        }
        ep.out.writerClosed = true;
        ep.in.readerClosed = true;
        RewindScheduler sched = activeScheduler();
        signal(sched, ep.out, ep.out.waiters);
        signal(sched, ep.in, ep.in.waiters);
    }

    public static void onShutdownOutput(Socket sock) {
        Endpoint ep = endpointOf(sock);
        if (ep == null) {
            return;
        }
        ep.out.writerClosed = true;
        signal(activeScheduler(), ep.out, ep.out.waiters);
    }

    public static void onShutdownInput(Socket sock) {
        Endpoint ep = endpointOf(sock);
        if (ep == null) {
            return;
        }
        ep.in.readerClosed = true;
        signal(activeScheduler(), ep.in, ep.in.waiters);
    }

    /** Close hook for a listening socket. */
    public static void onListenerClosed(ServerSocket ss) {
        RewindScheduler sched = activeScheduler();
        if (sched == null || ss == null) {
            return;
        }
        Listener l = sessionFor(sched).listener(ss, false);
        if (l == null) {
            return;
        }
        l.closed = true;
        signal(sched, l, l.waiters);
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
            Endpoint ep = sched != null ? sessionFor(sched).endpoint(socket) : null;
            Dir d = ep != null ? ep.in : null;
            if (sched == null || !sched.isIoManagedThread()) {
                int n = raw.read(b, off, len);
                if (d != null && n > 0) {
                    d.consumed(n);
                    signal(sched, d, d.waiters);
                }
                return n;
            }
            if (d == null || socket.isClosed() || d.readerClosed || !d.readerTracked()) {
                return untrackedRead(sched, socket, raw, d, b, off, len, loc);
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
                }
                return got;
            }
            if (d.writerClosed) {
                int n = raw.read(b, off, len);
                if (n > 0) {
                    d.consumed(n);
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
            RewindScheduler sched, Socket socket, InputStream raw, Dir d, byte[] b, int off, int len, String loc)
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
        Endpoint ep = sched != null ? sessionFor(sched).endpoint(socket) : null;
        Dir d = ep != null ? ep.out : null;
        if (sched == null || !sched.isIoManagedThread()) {
            raw.write(b, off, len);
            if (d != null) {
                d.produced(len);
                signal(sched, d, d.waiters);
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
                    return;
                }
                continue;
            }
            int n = (int) Math.min(len, room);
            raw.write(b, off, n);
            d.produced(n);
            signal(sched, d, d.waiters);
            off += n;
            len -= n;
        }
        sched.checkStep(loc, "socket.write");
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
    // Deadlock-time soundness probe (called by the scheduler under its lock)

    /**
     * Re-checks real readiness for virtual I/O waits before the scheduler declares a deadlock. A key is ready
     * when the model was wrong: bytes, EOF or a close arrived through a path the hooks did not see (the
     * direction is marked drifted), or a connection is queued that no hooked client announced (it is accepted
     * and stashed for the waiter). Bounded by a few tens of milliseconds of wall time.
     */
    static List<Object> probeRealReadiness(List<Object> keys) {
        List<Object> ready = new ArrayList<>();
        long deadline = System.nanoTime() + PROBE_BUDGET_NS;
        while (true) {
            for (int i = 0; i < keys.size(); i++) {
                Object k = keys.get(i);
                if (!ready.contains(k) && probeOnce(k)) {
                    ready.add(k);
                }
            }
            // A fully hooked world needs one non-sleeping pass; the bounded wall wait (bytes or a connection
            // still in flight) is only worth paying when some key has a peer the hooks did not see.
            if (!ready.isEmpty() || System.nanoTime() >= deadline || !anySuspect(keys)) {
                return ready;
            }
            try {
                Thread.sleep(1L);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                return ready;
            }
        }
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

    private static boolean probeDir(Dir d) throws IOException {
        Endpoint w = d.writerEp;
        Endpoint r = d.readerEp;
        if (w != null && (w.socket.isClosed() || w.socket.isOutputShutdown())) {
            d.writerClosed = true;
            return true;
        }
        if (r != null && (r.socket.isClosed() || r.socket.isInputShutdown())) {
            d.readerClosed = true;
            return true;
        }
        if (r == null) {
            // A writer waits on the window of a connection whose accept never went through the hooks.
            d.drifted = true;
            return true;
        }
        if (d.written - d.consumed <= 0 && rawInputOf(r).available() > 0) {
            // Bytes arrived that no hooked writer accounted for.
            d.drifted = true;
            return true;
        }
        return false;
    }

    private static boolean probeListener(Listener l) throws IOException {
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
