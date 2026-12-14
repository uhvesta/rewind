package dev.rewind.rt;

import java.io.ByteArrayInputStream;
import java.io.File;
import java.io.FilterInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.lang.reflect.InvocationHandler;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.lang.reflect.Proxy;
import java.net.ConnectException;
import java.net.HttpURLConnection;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.MalformedURLException;
import java.net.SocketAddress;
import java.net.URI;
import java.net.URL;
import java.net.URLConnection;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.InvalidPathException;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.time.Duration;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Base64;
import java.util.Collections;
import java.util.Deque;
import java.util.HashSet;
import java.util.IdentityHashMap;
import java.util.Iterator;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Optional;
import java.util.Set;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.locks.ReentrantLock;
import java.util.function.BiPredicate;

/**
 * Deterministic network boundary runtime for Track C:
 * <ul>
 *   <li>C1: Symmetric loopback port isolation (ephemeral physical bind mapping).</li>
 *   <li>C2: Deterministic HTTP connection-reuse pool &amp; virtual-clock idle cleaner.</li>
 *   <li>C3: Deterministic remote-failure injection ({@code rewind-fault-spec/v1}) and reflective gRPC hooks.</li>
 * </ul>
 *
 * <p>All internal state is guarded by an internal leaf {@link ReentrantLock} ({@code boundaryLock});
 * {@link RuntimeBridge} is never invoked while {@code boundaryLock} is held.</p>
 */
public final class RewindNetworkBoundary {

    /** Default keep-alive idle timeout matching JDK KeepAliveCache (5 seconds in virtual nanoseconds). */
    public static final long DEFAULT_IDLE_TIMEOUT_NS = 5_000_000_000L;

    /** Supported JSON fault specification schema version. */
    public static final String FAULT_SPEC_SCHEMA_VERSION = "rewind-fault-spec/v1";

    private static final int MAX_TELEMETRY_ENTRIES = 64;
    private static final AtomicBoolean SHUTDOWN_HOOK_REGISTERED = new AtomicBoolean(false);

    private static volatile RewindNetworkBoundary currentBoundary;

    private static final ReentrantLock GRPC_CALLS_LOCK = new ReentrantLock();
    private static final Map<Object, GrpcCallInfo> GRPC_CALLS = new IdentityHashMap<>();

    /**
     * Bridge to the active deterministic scheduler for virtual time, seed, and trace emission.
     */
    public interface RuntimeBridge {
        long virtualTimeNs();
        long seed();
        String currentTid();
        void emitStep(String tid, String op, String loc, String res, String detail);
        void emitStepLocked(String tid, String op, String loc, String res, String detail);
        void sleepVirtualMs(long delayMs, String loc) throws IOException;
    }

    /**
     * Canonical trace step event emitted outside {@code boundaryLock}.
     */
    public static final class NetEvent {
        public final String tid;
        public final String op;
        public final String loc;
        public final String res;
        public final String detail;

        public NetEvent(String tid, String op, String loc, String res, String detail) {
            this.tid = tid != null ? tid : "";
            this.op = op != null ? op : "";
            this.loc = loc != null ? loc : "";
            this.res = res != null ? res : "";
            this.detail = detail != null ? detail : "";
        }
    }

    /**
     * Handle representing a checked-out pooled HTTP connection; return/evict is idempotent.
     */
    public static final class HttpCheckout {
        public final String connId;
        public final String authority;
        public final int logicalPort;
        public final int localPort;
        public final boolean reused;
        public final int reuseCount;

        private final PooledConn conn;
        private final AtomicBoolean finished = new AtomicBoolean(false);

        HttpCheckout(PooledConn conn, boolean reused, int reuseCount) {
            this.conn = conn;
            this.connId = conn.connId;
            this.authority = conn.authority;
            this.logicalPort = conn.logicalPort;
            this.localPort = conn.localPort;
            this.reused = reused;
            this.reuseCount = reuseCount;
        }

        public String connId() {
            return connId;
        }

        public String authority() {
            return authority;
        }

        public int logicalPort() {
            return logicalPort;
        }

        public int localPort() {
            return localPort;
        }

        public boolean reused() {
            return reused;
        }

        public int reuseCount() {
            return reuseCount;
        }

        public boolean markFinished() {
            return finished.compareAndSet(false, true);
        }

        public boolean isFinished() {
            return finished.get();
        }
    }

    /**
     * Summary returned by {@link #prepareUrlConnectionSend(URLConnection, URL, String)}.
     */
    public static final class URLConnectionStateInfo {
        public final boolean isNewCheckout;
        public final URL logicalUrl;
        public final String authority;
        public final int logicalPort;
        public final String path;
        public final HttpCheckout checkout;

        URLConnectionStateInfo(
                boolean isNewCheckout,
                URL logicalUrl,
                String authority,
                int logicalPort,
                String path,
                HttpCheckout checkout) {
            this.isNewCheckout = isNewCheckout;
            this.logicalUrl = logicalUrl;
            this.authority = authority;
            this.logicalPort = logicalPort;
            this.path = path;
            this.checkout = checkout;
        }
    }

    /**
     * Target boundary for a {@link FaultRule}.
     */
    public enum FaultBoundary {
        HTTP("http"),
        GRPC("grpc"),
        SOCKET("socket"),
        ANY("any");

        private final String lowerName;

        FaultBoundary(String lowerName) {
            this.lowerName = lowerName;
        }

        public String asLowerName() {
            return lowerName;
        }

        public static FaultBoundary parse(String s) {
            if (s == null) {
                throw new IllegalArgumentException("fault boundary must not be null");
            }
            String norm = s.trim().toLowerCase(Locale.ROOT);
            switch (norm) {
                case "http":
                    return HTTP;
                case "grpc":
                    return GRPC;
                case "socket":
                    return SOCKET;
                case "any":
                case "*":
                    return ANY;
                default:
                    throw new IllegalArgumentException("unsupported fault boundary: " + s);
            }
        }

        static FaultBoundary parseOrNull(String s) {
            if (s == null) {
                return null;
            }
            String norm = s.trim().toLowerCase(Locale.ROOT);
            switch (norm) {
                case "http":
                    return HTTP;
                case "grpc":
                    return GRPC;
                case "socket":
                    return SOCKET;
                case "any":
                case "*":
                    return ANY;
                default:
                    return null;
            }
        }
    }

    /**
     * Action kind injected when a {@link FaultRule} triggers.
     */
    public enum FaultActionKind {
        STREAM_RESET("stream_reset"),
        PROTOCOL_ERROR("protocol_error"),
        STATUS_CODE("status_code"),
        DELAY_MS("delay_ms"),
        CONNECTION_REFUSED("connection_refused"),
        REPLAY_RESPONSE("replay_response");

        private final String lowerName;

        FaultActionKind(String lowerName) {
            this.lowerName = lowerName;
        }

        public String asLowerName() {
            return lowerName;
        }
    }

    /**
     * Immutable deterministic fault injection rule matching outbound network/RPC operations.
     */
    public static final class FaultRule {
        public final FaultBoundary boundary;
        public final String authority;
        public final String pathOrMethod;
        public final Integer nthCall;
        public final Long seed;
        public final FaultActionKind actionKind;
        public final String statusCode;
        public final long delayMs;
        public final Integer httpStatus;
        public final Map<String, String> responseHeaders;
        public final String responseBody;
        public final boolean responseBodyBase64;
        public final String grpcStatus;
        public final String grpcPayload;
        public final boolean grpcPayloadBase64;

        public FaultRule(
                FaultBoundary boundary,
                String authority,
                String pathOrMethod,
                Integer nthCall,
                Long seed,
                FaultActionKind actionKind,
                String statusCode,
                long delayMs) {
            this(
                    boundary,
                    authority,
                    pathOrMethod,
                    nthCall,
                    seed,
                    actionKind,
                    statusCode,
                    delayMs,
                    null,
                    null,
                    null,
                    false,
                    null,
                    null,
                    false);
        }

        public FaultRule(
                FaultBoundary boundary,
                String authority,
                String pathOrMethod,
                Integer nthCall,
                Long seed,
                FaultActionKind actionKind,
                String statusCode,
                long delayMs,
                Integer httpStatus,
                Map<String, String> responseHeaders,
                String responseBody,
                boolean responseBodyBase64,
                String grpcStatus,
                String grpcPayload,
                boolean grpcPayloadBase64) {
            if (boundary == null) {
                throw new IllegalArgumentException("fault rule boundary must not be null");
            }
            if (actionKind == null) {
                throw new IllegalArgumentException("fault rule actionKind must not be null");
            }
            if (nthCall != null && nthCall.intValue() < 1) {
                throw new IllegalArgumentException("fault rule nthCall must be >= 1 (1-based)");
            }
            if (actionKind == FaultActionKind.STATUS_CODE && RewindCompat.isBlank(statusCode)) {
                throw new IllegalArgumentException("status_code action requires a non-empty code");
            }
            if ((actionKind == FaultActionKind.DELAY_MS || actionKind == FaultActionKind.REPLAY_RESPONSE)
                    && delayMs < 0L) {
                throw new IllegalArgumentException("delay_ms action requires delayMs >= 0");
            }
            this.boundary = boundary;
            this.authority = nonEmptyTrimmed(authority);
            this.pathOrMethod = nonEmptyTrimmed(pathOrMethod);
            this.nthCall = nthCall;
            this.seed = seed;
            this.actionKind = actionKind;
            this.statusCode = statusCode != null ? statusCode.trim() : null;
            this.delayMs = delayMs;
            this.httpStatus = httpStatus;
            this.responseHeaders = responseHeaders != null && !responseHeaders.isEmpty()
                    ? Collections.unmodifiableMap(new LinkedHashMap<>(responseHeaders))
                    : Collections.<String, String>emptyMap();
            this.responseBody = responseBody;
            this.responseBodyBase64 = responseBodyBase64;
            this.grpcStatus = nonEmptyTrimmed(grpcStatus);
            this.grpcPayload = grpcPayload;
            this.grpcPayloadBase64 = grpcPayloadBase64;
        }

        public byte[] resolveResponseBodyBytes() {
            if (responseBody == null) {
                return new byte[0];
            }
            if (responseBodyBase64) {
                return Base64.getDecoder().decode(responseBody);
            }
            return responseBody.getBytes(StandardCharsets.UTF_8);
        }

        public byte[] resolveGrpcPayloadBytes() {
            if (grpcPayload == null) {
                return new byte[0];
            }
            if (grpcPayloadBase64) {
                return Base64.getDecoder().decode(grpcPayload);
            }
            return grpcPayload.getBytes(StandardCharsets.UTF_8);
        }

        public String formatAction() {
            switch (actionKind) {
                case STREAM_RESET:
                    return "stream_reset";
                case PROTOCOL_ERROR:
                    return "protocol_error";
                case CONNECTION_REFUSED:
                    return "connection_refused";
                case STATUS_CODE:
                    return "status_code:" + statusCode;
                case DELAY_MS:
                    return "delay_ms:" + delayMs;
                case REPLAY_RESPONSE:
                    if (boundary == FaultBoundary.GRPC && grpcStatus != null) {
                        return "replay_response:" + grpcStatus;
                    }
                    if (httpStatus != null) {
                        return "replay_response:" + httpStatus.intValue();
                    }
                    if (grpcStatus != null) {
                        return "replay_response:" + grpcStatus;
                    }
                    return "replay_response";
                default:
                    return actionKind.asLowerName();
            }
        }

        boolean matchesTarget(
                FaultBoundary targetBoundary,
                String targetAuthority,
                String targetPathOrMethod,
                long sessionSeed) {
            if (boundary != FaultBoundary.ANY && boundary != targetBoundary) {
                return false;
            }
            if (seed != null && seed.longValue() != sessionSeed) {
                return false;
            }
            if (!matchPattern(authority, targetAuthority, true)) {
                return false;
            }
            if (!matchPattern(pathOrMethod, targetPathOrMethod, false)) {
                return false;
            }
            return true;
        }
    }

    /**
     * Result produced when a {@link FaultRule} matches and triggers.
     */
    public static final class FaultMatchResult {
        public final FaultRule rule;
        public final FaultBoundary targetBoundary;
        public final String authority;
        public final String pathOrMethod;
        public final int callIndex;
        private final AtomicBoolean injected = new AtomicBoolean(false);

        FaultMatchResult(
                FaultRule rule,
                FaultBoundary targetBoundary,
                String authority,
                String pathOrMethod,
                int callIndex) {
            this.rule = rule;
            this.targetBoundary = targetBoundary;
            this.authority = authority;
            this.pathOrMethod = pathOrMethod;
            this.callIndex = callIndex;
        }

        public boolean markInjected() {
            return injected.compareAndSet(false, true);
        }
    }

    private static final class PooledConn {
        final String connId;
        final String poolKey;
        final String authority;
        final int logicalPort;
        final int localPort;
        int reuseCount;
        long lastReturnedVirtualNs;
        boolean idle;

        PooledConn(String connId, String poolKey, String authority, int logicalPort, int localPort) {
            this.connId = connId;
            this.poolKey = poolKey;
            this.authority = authority;
            this.logicalPort = logicalPort;
            this.localPort = localPort;
        }
    }

    private static final class UrlConnState {
        URL logicalUrl;
        String authority;
        int logicalPort;
        String path;
        boolean faultChecked;
        boolean checkedOut;
        HttpCheckout checkout;
        boolean finished;
    }

    private static final class GrpcCallInfo {
        final String authority;
        final String methodPath;

        GrpcCallInfo(String authority, String methodPath) {
            this.authority = authority;
            this.methodPath = methodPath;
        }
    }

    private final boolean portIsolation;
    private final Integer portRangeStart;
    private final Integer portRangeEnd;
    private final long idleTimeoutNs;
    private final List<FaultRule> faultRules;
    private final int[] ruleMatchCounts;
    private final RuntimeBridge bridge;

    private final ReentrantLock boundaryLock = new ReentrantLock();

    // C1 state (guarded by boundaryLock)
    private final Map<Integer, Integer> logicalToPhysical = new LinkedHashMap<>();
    private final Map<Integer, Integer> physicalToLogical = new LinkedHashMap<>();
    private final Map<Integer, Integer> ephemeralPhysicalToLogical = new LinkedHashMap<>();
    private final Set<Integer> activeBoundPhysicalPorts = new HashSet<>();
    private int ephemeralAliasSeq = 0;
    private long ephemeralCursor;

    // C2 state (guarded by boundaryLock)
    private final Map<String, Deque<PooledConn>> idleByPoolKey = new LinkedHashMap<>();
    private final IdentityHashMap<URLConnection, UrlConnState> urlConnStates = new IdentityHashMap<>();
    private int connSeq;
    private volatile boolean hasIdleConnections;

    // C3 fault telemetry state (guarded by boundaryLock)
    private boolean targetCallReached;
    private long targetCallCount;
    private boolean faultMatched;
    private long faultMatchCount;
    private boolean faultInjected;
    private long faultInjectCount;
    private final List<String> matchedRules = new ArrayList<>();
    private final List<String> observedCalls = new ArrayList<>();
    private final AtomicBoolean telemetryWritten = new AtomicBoolean(false);

    /**
     * Constructs a network boundary instance for a deterministic session.
     *
     * @param portIsolation whether symmetric loopback port isolation is enabled
     * @param portRangeStart inclusive start of isolated physical bind port range
     * @param portRangeEnd inclusive end of isolated physical bind port range
     * @param idleTimeoutNs virtual idle timeout in nanoseconds ({@code <= 0} disables expiry)
     * @param faultRules fault injection rules (nullable)
     * @param bridge scheduler runtime bridge
     */
    public RewindNetworkBoundary(
            boolean portIsolation,
            Integer portRangeStart,
            Integer portRangeEnd,
            long idleTimeoutNs,
            List<FaultRule> faultRules,
            RuntimeBridge bridge) {
        this.portIsolation = portIsolation;
        this.portRangeStart = portRangeStart;
        this.portRangeEnd = portRangeEnd;
        this.idleTimeoutNs = idleTimeoutNs;
        this.faultRules = faultRules != null
                ? Collections.unmodifiableList(new ArrayList<>(faultRules))
                : Collections.<FaultRule>emptyList();
        this.ruleMatchCounts = new int[this.faultRules.size()];
        this.bridge = bridge;
    }

    /**
     * Sets the active session boundary used by static reflective hooks (such as gRPC).
     */
    public static void setCurrentForSession(RewindNetworkBoundary boundary) {
        RewindNetworkBoundary prev = currentBoundary;
        currentBoundary = boundary;
        if (boundary != null) {
            registerShutdownHookIfNeeded();
        }
        if (boundary == null) {
            if (prev != null && prev.hasConfiguredFaultRules()) {
                try {
                    prev.finishRun();
                } catch (Throwable ignored) {
                    // Never fail session teardown while flushing telemetry.
                }
            }
            GRPC_CALLS_LOCK.lock();
            try {
                GRPC_CALLS.clear();
            } finally {
                GRPC_CALLS_LOCK.unlock();
            }
        }
    }

    private static void registerShutdownHookIfNeeded() {
        if (SHUTDOWN_HOOK_REGISTERED.compareAndSet(false, true)) {
            try {
                Thread telemetryHook = new Thread(new Runnable() {
                    @Override
                    public void run() {
                        RewindNetworkBoundary b = currentBoundary;
                        if (b != null && b.hasConfiguredFaultRules() && !b.telemetryWritten.get()) {
                            b.finishRun();
                        }
                    }
                }, "rewind-fault-telemetry-shutdown");
                RewindScheduler.registerRuntimeInternalThread(telemetryHook);
                Runtime.getRuntime().addShutdownHook(telemetryHook);
            } catch (IllegalStateException | SecurityException ignored) {
                // JVM already shutting down or security policy disallows shutdown hooks.
            }
        }
    }

    /**
     * Returns the currently active session boundary, or {@code null} if none is active.
     */
    public static RewindNetworkBoundary current() {
        return currentBoundary;
    }

    // -------------------------------------------------------------------------
    // C1 — Symmetric Port Isolation
    // -------------------------------------------------------------------------

    public boolean isPortIsolationActive() {
        return portIsolation
                && portRangeStart != null
                && portRangeEnd != null
                && portRangeStart.intValue() > 0
                && portRangeEnd.intValue() >= portRangeStart.intValue()
                && portRangeEnd.intValue() <= 65535;
    }

    public List<Integer> candidateBindPorts(int logicalPort) {
        if (!isPortIsolationActive() || logicalPort < 0) {
            return Collections.singletonList(logicalPort);
        }
        int start = portRangeStart.intValue();
        int end = portRangeEnd.intValue();
        int rangeSize = end - start + 1;
        long seed = bridge != null ? bridge.seed() : 0L;

        boundaryLock.lock();
        try {
            if (logicalPort > 0) {
                Integer existing = logicalToPhysical.get(logicalPort);
                if (existing != null && activeBoundPhysicalPorts.contains(existing)) {
                    // A2:NET-11: the logical port is still bound in this JVM. Offer only its physical port so the
                    // real bind fails with BindException, as it would without isolation.
                    return Collections.singletonList(existing);
                }
                List<Integer> candidates = new ArrayList<>(rangeSize + 1);
                if (existing != null) {
                    candidates.add(existing);
                }
                int base = Math.floorMod(logicalPort, rangeSize);
                List<Integer> tombstones = new ArrayList<>();
                List<Integer> activeFallback = new ArrayList<>();
                for (int i = 0; i < rangeSize; i++) {
                    int p = start + Math.floorMod(base + i, rangeSize);
                    if (existing != null && p == existing.intValue()) {
                        continue;
                    }
                    if (activeBoundPhysicalPorts.contains(p)) {
                        activeFallback.add(p);
                    } else if (isTombstoneForOtherLogicalLocked(p, logicalPort)) {
                        tombstones.add(p);
                    } else {
                        candidates.add(p);
                    }
                }
                candidates.addAll(tombstones);
                candidates.addAll(activeFallback);
                return candidates;
            }

            // Ephemeral bind (logicalPort == 0)
            List<Integer> candidates = new ArrayList<>(rangeSize + 1);
            List<Integer> tombstones = new ArrayList<>();
            int startIdx = Math.floorMod((int) (seed ^ (ephemeralCursor++ * 0x9e3779b9L)), rangeSize);
            for (int i = 0; i < rangeSize; i++) {
                int p = start + Math.floorMod(startIdx + i, rangeSize);
                if (activeBoundPhysicalPorts.contains(p)) {
                    continue;
                }
                if (isTombstoneForOtherLogicalLocked(p, 0)) {
                    tombstones.add(p);
                } else {
                    candidates.add(p);
                }
            }
            candidates.addAll(tombstones);
            candidates.add(0);
            return candidates;
        } finally {
            boundaryLock.unlock();
        }
    }

    public void recordBindSuccess(int logicalPort, int physicalPort) {
        if (physicalPort <= 0) {
            return;
        }
        boundaryLock.lock();
        try {
            boolean wasActive = !activeBoundPhysicalPorts.add(physicalPort);
            Integer staleOwner = physicalToLogical.get(physicalPort);
            if (!wasActive && staleOwner != null && staleOwner.intValue() != logicalPort) {
                // A2:NET-11: this physical port was the closed translation of another logical port. Drop that
                // translation so connects to the closed logical port no longer reach the new listener.
                Integer ownerPhys = logicalToPhysical.get(staleOwner);
                if (ownerPhys != null && ownerPhys.intValue() == physicalPort) {
                    logicalToPhysical.remove(staleOwner);
                }
                physicalToLogical.remove(physicalPort);
            }
            if (logicalPort > 0) {
                ephemeralPhysicalToLogical.remove(physicalPort);
                Integer prevPhys = logicalToPhysical.put(logicalPort, physicalPort);
                if (prevPhys != null && prevPhys.intValue() != physicalPort) {
                    Integer prevLog = physicalToLogical.get(prevPhys);
                    if (prevLog != null && prevLog.intValue() == logicalPort) {
                        physicalToLogical.remove(prevPhys);
                    }
                }
                physicalToLogical.put(physicalPort, logicalPort);
            } else if (!physicalToLogical.containsKey(physicalPort)
                    && !ephemeralPhysicalToLogical.containsKey(physicalPort)) {
                int seq = ++ephemeralAliasSeq;
                int alias = 40000 + ((seq - 1) % 19999) + 1;
                ephemeralPhysicalToLogical.put(physicalPort, alias);
            }
        } finally {
            boundaryLock.unlock();
        }
    }

    /** A closed physical port whose translation still belongs to a different logical port (guarded by boundaryLock). */
    private boolean isTombstoneForOtherLogicalLocked(int physicalPort, int logicalPort) {
        Integer owner = physicalToLogical.get(physicalPort);
        return owner != null && owner.intValue() != logicalPort && !activeBoundPhysicalPorts.contains(physicalPort);
    }

    public void releaseBoundPort(int physicalPort) {
        if (physicalPort <= 0) {
            return;
        }
        boundaryLock.lock();
        try {
            activeBoundPhysicalPorts.remove(physicalPort);
        } finally {
            boundaryLock.unlock();
        }
    }

    public int toLogicalPort(int maybePhysicalPort) {
        if (maybePhysicalPort <= 0) {
            return maybePhysicalPort;
        }
        boundaryLock.lock();
        try {
            Integer logical = physicalToLogical.get(maybePhysicalPort);
            if (logical != null) {
                return logical.intValue();
            }
            Integer ephemeralAlias = ephemeralPhysicalToLogical.get(maybePhysicalPort);
            return ephemeralAlias != null ? ephemeralAlias.intValue() : maybePhysicalPort;
        } finally {
            boundaryLock.unlock();
        }
    }

    public boolean isOwnedPhysicalOrLogicalPort(int port) {
        if (port <= 0) {
            return false;
        }
        boundaryLock.lock();
        try {
            return logicalToPhysical.containsKey(port)
                    || physicalToLogical.containsKey(port)
                    || ephemeralPhysicalToLogical.containsKey(port)
                    || ephemeralPhysicalToLogical.containsValue(port)
                    || activeBoundPhysicalPorts.contains(port);
        } finally {
            boundaryLock.unlock();
        }
    }

    public static boolean isLoopbackHost(String host) {
        if (host == null) {
            return false;
        }
        String trimmed = host.trim();
        if (trimmed.isEmpty()) {
            return false;
        }
        String lower = trimmed.toLowerCase(Locale.ROOT);
        return "localhost".equals(lower)
                || "127.0.0.1".equals(lower)
                || "::1".equals(lower)
                || "[::1]".equals(lower)
                || "0:0:0:0:0:0:0:1".equals(lower)
                || "[0:0:0:0:0:0:0:1]".equals(lower);
    }

    public static boolean isLoopbackEndpoint(InetSocketAddress isa) {
        if (isa == null) {
            return false;
        }
        InetAddress addr = isa.getAddress();
        if (addr != null && addr.isLoopbackAddress()) {
            return true;
        }
        return isLoopbackHost(isa.getHostString());
    }

    public SocketAddress translateBindEndpoint(SocketAddress endpoint, int physicalPort) {
        if (!(endpoint instanceof InetSocketAddress) || physicalPort < 0) {
            return endpoint;
        }
        InetSocketAddress isa = (InetSocketAddress) endpoint;
        if (isa.getPort() == physicalPort) {
            return endpoint;
        }
        return replaceSocketPort(isa, physicalPort);
    }

    public SocketAddress translateConnectEndpoint(SocketAddress endpoint) {
        if (!isPortIsolationActive() || !(endpoint instanceof InetSocketAddress)) {
            return endpoint;
        }
        InetSocketAddress isa = (InetSocketAddress) endpoint;
        if (!isLoopbackEndpoint(isa)) {
            return endpoint;
        }
        int logicalPort = isa.getPort();
        if (logicalPort <= 0) {
            return endpoint;
        }
        Integer phys;
        boundaryLock.lock();
        try {
            phys = logicalToPhysical.get(logicalPort);
        } finally {
            boundaryLock.unlock();
        }
        if (phys == null || phys.intValue() == logicalPort) {
            return endpoint;
        }
        return replaceSocketPort(isa, phys.intValue());
    }

    public SocketAddress toLogicalEndpoint(SocketAddress endpoint) {
        if (!(endpoint instanceof InetSocketAddress)) {
            return endpoint;
        }
        InetSocketAddress isa = (InetSocketAddress) endpoint;
        int logical = toLogicalPort(isa.getPort());
        if (logical == isa.getPort()) {
            return endpoint;
        }
        return replaceSocketPort(isa, logical);
    }

    public URL translateConnectUrl(URL url) {
        if (url == null || !isPortIsolationActive()) {
            return url;
        }
        String protocol = url.getProtocol();
        if (protocol == null || (!"http".equalsIgnoreCase(protocol) && !"https".equalsIgnoreCase(protocol))) {
            return url;
        }
        if (!isLoopbackHost(url.getHost())) {
            return url;
        }
        int port = url.getPort();
        if (port <= 0) {
            return url;
        }
        Integer phys;
        boundaryLock.lock();
        try {
            phys = logicalToPhysical.get(port);
        } finally {
            boundaryLock.unlock();
        }
        if (phys == null || phys.intValue() == port) {
            return url;
        }
        try {
            return new URL(protocol, url.getHost(), phys.intValue(), url.getFile());
        } catch (MalformedURLException ignored) {
            return url;
        }
    }

    public String formatLogicalUrl(URL url) {
        if (url == null) {
            return "null";
        }
        int port = url.getPort();
        if (port <= 0) {
            return url.toString();
        }
        int logical = toLogicalPort(port);
        if (logical == port) {
            return url.toString();
        }
        try {
            return new URL(url.getProtocol(), url.getHost(), logical, url.getFile()).toString();
        } catch (MalformedURLException ignored) {
            return url.toString();
        }
    }

    public String formatLogicalSocketAddress(SocketAddress addr) {
        if (addr == null) {
            return "null";
        }
        return String.valueOf(toLogicalEndpoint(addr));
    }

    @SuppressWarnings("unchecked")
    public Object translateHttpRequest(Object httpRequest) {
        if (httpRequest == null || !isPortIsolationActive()) {
            return httpRequest;
        }
        try {
            ClassLoader cl = httpRequest.getClass().getClassLoader();
            Class<?> reqClass = RewindCompat.loadReflectiveClass("java.net.http.HttpRequest", cl);
            if (!reqClass.isInstance(httpRequest)) {
                return httpRequest;
            }
            URI uri = (URI) reqClass.getMethod("uri").invoke(httpRequest);
            if (uri == null) {
                return httpRequest;
            }
            String scheme = uri.getScheme();
            if (scheme == null || (!"http".equalsIgnoreCase(scheme) && !"https".equalsIgnoreCase(scheme))) {
                return httpRequest;
            }
            if (!isLoopbackHost(uri.getHost())) {
                return httpRequest;
            }
            int port = uri.getPort();
            if (port <= 0) {
                return httpRequest;
            }
            Integer phys;
            boundaryLock.lock();
            try {
                phys = logicalToPhysical.get(port);
            } finally {
                boundaryLock.unlock();
            }
            if (phys == null || phys.intValue() == port) {
                return httpRequest;
            }

            URI newUri = rebuildUriWithPort(uri, phys.intValue());
            Class<?> builderClass = RewindCompat.loadReflectiveClass("java.net.http.HttpRequest$Builder", cl);
            Object builder = reqClass.getMethod("newBuilder", URI.class).invoke(null, newUri);

            String method = (String) reqClass.getMethod("method").invoke(httpRequest);
            Optional<?> bodyOpt = (Optional<?>) reqClass.getMethod("bodyPublisher").invoke(httpRequest);
            Object bodyPublisher;
            if (bodyOpt != null && bodyOpt.isPresent()) {
                bodyPublisher = bodyOpt.get();
            } else {
                Class<?> bodyPublishersClass = RewindCompat.loadReflectiveClass("java.net.http.HttpRequest$BodyPublishers", cl);
                bodyPublisher = bodyPublishersClass.getMethod("noBody").invoke(null);
            }
            Class<?> bodyPublisherIface = RewindCompat.loadReflectiveClass("java.net.http.HttpRequest$BodyPublisher", cl);
            builderClass.getMethod("method", String.class, bodyPublisherIface)
                    .invoke(builder, method, bodyPublisher);

            Object headersObj = reqClass.getMethod("headers").invoke(httpRequest);
            Class<?> headersClass = RewindCompat.loadReflectiveClass("java.net.http.HttpHeaders", cl);
            Map<String, List<String>> headersMap =
                    (Map<String, List<String>>) headersClass.getMethod("map").invoke(headersObj);
            if (headersMap != null) {
                Method headerMethod = builderClass.getMethod("header", String.class, String.class);
                for (Map.Entry<String, List<String>> entry : headersMap.entrySet()) {
                    String name = entry.getKey();
                    List<String> values = entry.getValue();
                    if (name == null || values == null) {
                        continue;
                    }
                    for (int i = 0; i < values.size(); i++) {
                        headerMethod.invoke(builder, name, values.get(i));
                    }
                }
            }

            Optional<?> timeoutOpt = (Optional<?>) reqClass.getMethod("timeout").invoke(httpRequest);
            if (timeoutOpt != null && timeoutOpt.isPresent()) {
                builderClass.getMethod("timeout", Duration.class).invoke(builder, timeoutOpt.get());
            }

            boolean expectContinue = ((Boolean) reqClass.getMethod("expectContinue").invoke(httpRequest))
                    .booleanValue();
            builderClass.getMethod("expectContinue", boolean.class).invoke(builder, expectContinue);

            Optional<?> versionOpt = (Optional<?>) reqClass.getMethod("version").invoke(httpRequest);
            if (versionOpt != null && versionOpt.isPresent()) {
                Class<?> versionClass = RewindCompat.loadReflectiveClass("java.net.http.HttpClient$Version", cl);
                builderClass.getMethod("version", versionClass).invoke(builder, versionOpt.get());
            }

            return builderClass.getMethod("build").invoke(builder);
        } catch (Throwable ignored) {
            return httpRequest;
        }
    }

    public String formatLogicalHttpRequest(Object httpRequest) {
        if (httpRequest == null) {
            return "null";
        }
        try {
            Class<?> reqClass = RewindCompat.loadReflectiveClass(
                    "java.net.http.HttpRequest", httpRequest.getClass().getClassLoader());
            if (reqClass.isInstance(httpRequest)) {
                String method = (String) reqClass.getMethod("method").invoke(httpRequest);
                URI uri = (URI) reqClass.getMethod("uri").invoke(httpRequest);
                if (uri != null) {
                    int port = uri.getPort();
                    if (port > 0) {
                        int logical = toLogicalPort(port);
                        if (logical != port) {
                            uri = rebuildUriWithPort(uri, logical);
                        }
                    }
                }
                return (method != null ? method : "") + " " + String.valueOf(uri);
            }
        } catch (Throwable ignored) {
            // Fall through to String.valueOf
        }
        return String.valueOf(httpRequest);
    }

    private static SocketAddress replaceSocketPort(InetSocketAddress isa, int port) {
        if (isa.isUnresolved()) {
            return InetSocketAddress.createUnresolved(isa.getHostString(), port);
        }
        InetAddress addr = isa.getAddress();
        if (addr != null) {
            return new InetSocketAddress(addr, port);
        }
        return InetSocketAddress.createUnresolved(isa.getHostString(), port);
    }

    private static URI rebuildUriWithPort(URI uri, int port) {
        StringBuilder sb = new StringBuilder();
        if (uri.getScheme() != null) {
            sb.append(uri.getScheme()).append("://");
        }
        if (uri.getRawUserInfo() != null) {
            sb.append(uri.getRawUserInfo()).append('@');
        }
        sb.append(uri.getHost()).append(':').append(port);
        if (uri.getRawPath() != null) {
            sb.append(uri.getRawPath());
        }
        if (uri.getRawQuery() != null) {
            sb.append('?').append(uri.getRawQuery());
        }
        if (uri.getRawFragment() != null) {
            sb.append('#').append(uri.getRawFragment());
        }
        return URI.create(sb.toString());
    }

    // -------------------------------------------------------------------------
    // C2 — Connection-Reuse Model & Virtual-Clock Idle Cleaner
    // -------------------------------------------------------------------------

    private List<NetEvent> drainExpiredIdleEventsLocked(long vtimeNs, String tid) {
        if (idleTimeoutNs <= 0L || idleByPoolKey.isEmpty()) {
            hasIdleConnections = !idleByPoolKey.isEmpty();
            return Collections.emptyList();
        }
        List<NetEvent> expired = null;
        String timeoutDetail = "idle_timeout_ms=" + (idleTimeoutNs / 1_000_000L);

        Iterator<Map.Entry<String, Deque<PooledConn>>> mapIt = idleByPoolKey.entrySet().iterator();
        while (mapIt.hasNext()) {
            Map.Entry<String, Deque<PooledConn>> entry = mapIt.next();
            Deque<PooledConn> deque = entry.getValue();
            Iterator<PooledConn> qIt = deque.iterator();
            while (qIt.hasNext()) {
                PooledConn conn = qIt.next();
                long ageNs = vtimeNs - conn.lastReturnedVirtualNs;
                if (ageNs >= idleTimeoutNs) {
                    qIt.remove();
                    conn.idle = false;
                    long idleAgeMs = Math.max(0L, ageNs / 1_000_000L);
                    String resStr = "conn=" + conn.connId
                            + " authority=" + conn.authority
                            + " logical_port=" + conn.logicalPort
                            + " local_port=" + conn.localPort
                            + " idle_age_ms=" + idleAgeMs;
                    if (expired == null) {
                        expired = new ArrayList<>();
                    }
                    expired.add(new NetEvent(tid, "NET_IDLE_TIMEOUT", "", resStr, timeoutDetail));
                    expired.add(new NetEvent(tid, "NET_CLEANER", "", resStr, "reason=idle_timeout"));
                }
            }
            if (deque.isEmpty()) {
                mapIt.remove();
            }
        }

        hasIdleConnections = !idleByPoolKey.isEmpty();
        return expired != null ? expired : Collections.<NetEvent>emptyList();
    }

    /**
     * Advances the virtual-clock idle cleaner when the scheduler already holds its scheduler lock.
     */
    public void onVirtualTimeAdvancedLocked(long vtimeNs) {
        if (!hasIdleConnections || bridge == null) {
            return;
        }
        String tid = bridge.currentTid();
        List<NetEvent> expired;
        boundaryLock.lock();
        try {
            expired = drainExpiredIdleEventsLocked(vtimeNs, tid);
        } finally {
            boundaryLock.unlock();
        }
        for (int i = 0; i < expired.size(); i++) {
            NetEvent ev = expired.get(i);
            bridge.emitStepLocked(ev.tid, ev.op, ev.loc, ev.res, ev.detail);
        }
    }

    public HttpCheckout checkoutHttpConnection(String authority, int logicalPort, String loc) {
        String safeAuth = !RewindCompat.isBlank(authority) ? authority.trim() : "unknown";
        String safeLoc = loc != null ? loc : "";
        String poolKey = safeAuth + "#" + logicalPort;
        long vtimeNs = bridge != null ? bridge.virtualTimeNs() : 0L;
        String tid = bridge != null ? bridge.currentTid() : "T0";

        List<NetEvent> expired;
        HttpCheckout checkout;
        NetEvent checkoutEv;

        boundaryLock.lock();
        try {
            expired = drainExpiredIdleEventsLocked(vtimeNs, tid);
            Deque<PooledConn> deque = idleByPoolKey.get(poolKey);
            PooledConn conn = deque != null ? deque.pollLast() : null;
            if (deque != null && deque.isEmpty()) {
                idleByPoolKey.remove(poolKey);
            }

            boolean reused;
            long idleAgeMs = 0L;
            if (conn != null) {
                reused = true;
                conn.idle = false;
                conn.reuseCount++;
                idleAgeMs = Math.max(0L, (vtimeNs - conn.lastReturnedVirtualNs) / 1_000_000L);
            } else {
                reused = false;
                int seq = ++connSeq;
                conn = new PooledConn("C" + seq, poolKey, safeAuth, logicalPort, 50000 + seq);
            }

            hasIdleConnections = !idleByPoolKey.isEmpty();
            checkout = new HttpCheckout(conn, reused, conn.reuseCount);
            String res = "conn=" + conn.connId
                    + " authority=" + conn.authority
                    + " logical_port=" + conn.logicalPort
                    + " local_port=" + conn.localPort
                    + " reused=" + reused
                    + " reuse_count=" + conn.reuseCount;
            checkoutEv = new NetEvent(tid, "NET_CHECKOUT", safeLoc, res, "idle_age_ms=" + idleAgeMs);
        } finally {
            boundaryLock.unlock();
        }

        if (bridge != null) {
            for (int i = 0; i < expired.size(); i++) {
                NetEvent ev = expired.get(i);
                bridge.emitStep(ev.tid, ev.op, ev.loc, ev.res, ev.detail);
            }
            bridge.emitStep(checkoutEv.tid, checkoutEv.op, checkoutEv.loc, checkoutEv.res, checkoutEv.detail);
        }
        return checkout;
    }

    public void returnHttpConnection(HttpCheckout checkout, boolean evict, String reason, String loc) {
        if (checkout == null || !checkout.markFinished()) {
            return;
        }
        String safeLoc = loc != null ? loc : "";
        String safeReason = !RewindCompat.isBlank(reason) ? reason.trim() : "closed";
        long vtimeNs = bridge != null ? bridge.virtualTimeNs() : 0L;
        String tid = bridge != null ? bridge.currentTid() : "T0";
        PooledConn conn = checkout.conn;

        NetEvent ev;
        boundaryLock.lock();
        try {
            if (evict) {
                conn.idle = false;
                String res = "conn=" + conn.connId
                        + " authority=" + conn.authority
                        + " logical_port=" + conn.logicalPort
                        + " local_port=" + conn.localPort
                        + " idle_age_ms=0";
                ev = new NetEvent(tid, "NET_EVICT", safeLoc, res, "reason=" + safeReason);
            } else {
                conn.lastReturnedVirtualNs = vtimeNs;
                conn.idle = true;
                Deque<PooledConn> deque = idleByPoolKey.get(conn.poolKey);
                if (deque == null) {
                    deque = new ArrayDeque<>();
                    idleByPoolKey.put(conn.poolKey, deque);
                }
                deque.addLast(conn);
                hasIdleConnections = true;
                String res = "conn=" + conn.connId
                        + " authority=" + conn.authority
                        + " logical_port=" + conn.logicalPort
                        + " local_port=" + conn.localPort
                        + " idle_age_ms=0"
                        + " reuse_count=" + conn.reuseCount;
                ev = new NetEvent(tid, "NET_RETURN", safeLoc, res, "keep_alive=true");
            }
        } finally {
            boundaryLock.unlock();
        }

        if (bridge != null) {
            bridge.emitStep(ev.tid, ev.op, ev.loc, ev.res, ev.detail);
        }
    }

    public void registerUrlConnection(URLConnection conn, URL logicalUrl) {
        if (conn == null) {
            return;
        }
        URL url = logicalUrl != null ? logicalUrl : conn.getURL();
        String authority = authorityOf(url);
        int logicalPort = logicalPortOf(url);
        String path = pathOf(url);

        boundaryLock.lock();
        try {
            UrlConnState state = urlConnStates.get(conn);
            if (state == null) {
                state = new UrlConnState();
                urlConnStates.put(conn, state);
            }
            if (state.logicalUrl == null) {
                state.logicalUrl = url;
                state.authority = authority;
                state.logicalPort = logicalPort;
                state.path = path;
            }
        } finally {
            boundaryLock.unlock();
        }
    }

    public URLConnectionStateInfo prepareUrlConnectionSend(URLConnection conn, URL fallbackUrl, String loc)
            throws IOException {
        if (conn instanceof ReplayedHttpURLConnection) {
            URL effectiveUrl = fallbackUrl != null ? fallbackUrl : conn.getURL();
            return new URLConnectionStateInfo(
                    false,
                    effectiveUrl,
                    authorityOf(effectiveUrl),
                    logicalPortOf(effectiveUrl),
                    pathOf(effectiveUrl),
                    null);
        }
        URL effectiveUrl;
        String authority;
        int logicalPort;
        String path;
        boolean needFaultCheck;

        boundaryLock.lock();
        try {
            UrlConnState state = conn != null ? urlConnStates.get(conn) : null;
            if (state != null && state.checkedOut) {
                return new URLConnectionStateInfo(
                        false,
                        state.logicalUrl,
                        state.authority,
                        state.logicalPort,
                        state.path,
                        state.checkout);
            }
            if (state == null && conn != null) {
                state = new UrlConnState();
                urlConnStates.put(conn, state);
            }
            effectiveUrl = (state != null && state.logicalUrl != null)
                    ? state.logicalUrl
                    : (fallbackUrl != null ? fallbackUrl : (conn != null ? conn.getURL() : null));
            authority = (state != null && !RewindCompat.isBlank(state.authority))
                    ? state.authority
                    : authorityOf(effectiveUrl);
            logicalPort = (state != null && state.logicalPort > 0)
                    ? state.logicalPort
                    : logicalPortOf(effectiveUrl);
            path = (state != null && state.path != null)
                    ? state.path
                    : pathOf(effectiveUrl);

            if (state != null) {
                state.logicalUrl = effectiveUrl;
                state.authority = authority;
                state.logicalPort = logicalPort;
                state.path = path;
                needFaultCheck = !state.faultChecked;
                state.faultChecked = true;
            } else {
                needFaultCheck = true;
            }
        } finally {
            boundaryLock.unlock();
        }

        if (needFaultCheck) {
            checkAndInjectFault("http", authority, path, loc);
        }

        HttpCheckout checkout = checkoutHttpConnection(authority, logicalPort, loc);

        if (conn != null) {
            boundaryLock.lock();
            try {
                UrlConnState state = urlConnStates.get(conn);
                if (state == null) {
                    state = new UrlConnState();
                    state.logicalUrl = effectiveUrl;
                    state.authority = authority;
                    state.logicalPort = logicalPort;
                    state.path = path;
                    state.faultChecked = true;
                    urlConnStates.put(conn, state);
                }
                if (state.checkedOut && state.checkout != null) {
                    // Concurrent send race on same URLConnection: keep the first checkout.
                    checkout.markFinished();
                    return new URLConnectionStateInfo(
                            false,
                            state.logicalUrl,
                            state.authority,
                            state.logicalPort,
                            state.path,
                            state.checkout);
                }
                state.checkedOut = true;
                state.checkout = checkout;
            } finally {
                boundaryLock.unlock();
            }
        }

        return new URLConnectionStateInfo(true, effectiveUrl, authority, logicalPort, path, checkout);
    }

    public InputStream wrapUrlConnectionStream(URLConnection conn, InputStream delegate, String loc) {
        if (delegate == null) {
            return null;
        }
        if (conn == null) {
            return delegate;
        }
        final HttpCheckout checkout;
        boundaryLock.lock();
        try {
            UrlConnState state = urlConnStates.get(conn);
            if (state == null || state.checkout == null || state.finished || state.checkout.isFinished()) {
                return delegate;
            }
            checkout = state.checkout;
        } finally {
            boundaryLock.unlock();
        }

        final String safeLoc = loc != null ? loc : "";
        return new FilterInputStream(delegate) {
            private boolean eofReached;

            @Override
            public int read() throws IOException {
                try {
                    int b = in.read();
                    if (b == -1 && !eofReached) {
                        eofReached = true;
                        finish(false, "eof");
                    }
                    return b;
                } catch (IOException e) {
                    finish(true, "io_error");
                    throw e;
                }
            }

            @Override
            public int read(byte[] b, int off, int len) throws IOException {
                try {
                    int n = in.read(b, off, len);
                    if (n == -1 && !eofReached) {
                        eofReached = true;
                        finish(false, "eof");
                    }
                    return n;
                } catch (IOException e) {
                    finish(true, "io_error");
                    throw e;
                }
            }

            @Override
            public void close() throws IOException {
                try {
                    in.close();
                } finally {
                    finish(false, eofReached ? "eof" : "closed");
                }
            }

            private void finish(boolean evict, String reason) {
                if (!evict && hasConnectionCloseHeader(conn)) {
                    evict = true;
                    reason = "connection_close";
                }
                markUrlConnectionFinished(conn);
                returnHttpConnection(checkout, evict, reason, safeLoc);
            }
        };
    }

    public void finishUrlConnectionNow(URLConnection conn, boolean evict, String reason, String loc) {
        if (conn == null) {
            return;
        }
        if (!evict && hasConnectionCloseHeader(conn)) {
            evict = true;
            reason = "connection_close";
        }
        HttpCheckout checkout = null;
        boundaryLock.lock();
        try {
            UrlConnState state = urlConnStates.get(conn);
            if (state != null && state.checkout != null && !state.finished) {
                state.finished = true;
                checkout = state.checkout;
            }
        } finally {
            boundaryLock.unlock();
        }
        if (checkout != null) {
            returnHttpConnection(checkout, evict, reason, loc);
        }
    }

    private static boolean hasConnectionCloseHeader(URLConnection conn) {
        if (!(conn instanceof HttpURLConnection)) {
            return false;
        }
        try {
            String header = ((HttpURLConnection) conn).getHeaderField("Connection");
            return header != null && "close".equalsIgnoreCase(header.trim());
        } catch (Throwable ignored) {
            return false;
        }
    }

    private void markUrlConnectionFinished(URLConnection conn) {
        boundaryLock.lock();
        try {
            UrlConnState state = urlConnStates.get(conn);
            if (state != null) {
                state.finished = true;
            }
        } finally {
            boundaryLock.unlock();
        }
    }

    public String authorityOf(String host, int port, String scheme) {
        String normHost = !RewindCompat.isBlank(host) ? host.trim().toLowerCase(Locale.ROOT) : "unknown";
        int resolvedPort;
        if (port > 0) {
            resolvedPort = toLogicalPort(port);
        } else if ("https".equalsIgnoreCase(scheme)) {
            resolvedPort = 443;
        } else if ("http".equalsIgnoreCase(scheme)) {
            resolvedPort = 80;
        } else {
            resolvedPort = 0;
        }
        return resolvedPort > 0 ? (normHost + ":" + resolvedPort) : normHost;
    }

    public String authorityOf(URL url) {
        if (url == null) {
            return "unknown";
        }
        return authorityOf(url.getHost(), url.getPort(), url.getProtocol());
    }

    public String authorityOf(URI uri) {
        if (uri == null) {
            return "unknown";
        }
        return authorityOf(uri.getHost(), uri.getPort(), uri.getScheme());
    }

    public int logicalPortOf(URL url) {
        if (url == null) {
            return 0;
        }
        int p = url.getPort();
        if (p > 0) {
            return toLogicalPort(p);
        }
        return "https".equalsIgnoreCase(url.getProtocol()) ? 443 : 80;
    }

    public int logicalPortOf(URI uri) {
        if (uri == null) {
            return 0;
        }
        int p = uri.getPort();
        if (p > 0) {
            return toLogicalPort(p);
        }
        return "https".equalsIgnoreCase(uri.getScheme()) ? 443 : 80;
    }

    private static String pathOf(URL url) {
        if (url == null) {
            return "";
        }
        String p = url.getPath();
        return p != null ? p : "";
    }

    private String toLogicalAuthority(String authority) {
        if (RewindCompat.isBlank(authority)) {
            return authority != null ? authority : "";
        }
        String trimmed = authority.trim();
        int colon = trimmed.lastIndexOf(':');
        if (colon <= 0 || colon >= trimmed.length() - 1) {
            return trimmed;
        }
        // Do not split bare IPv6 without brackets like "::1"
        if (trimmed.indexOf(':') != colon && trimmed.charAt(0) != '[') {
            return trimmed;
        }
        String portStr = trimmed.substring(colon + 1);
        if (!isAsciiDigits(portStr)) {
            return trimmed;
        }
        try {
            int port = Integer.parseInt(portStr);
            int logical = toLogicalPort(port);
            if (logical != port) {
                return trimmed.substring(0, colon + 1) + logical;
            }
        } catch (NumberFormatException ignored) {
            // Keep original
        }
        return trimmed;
    }

    // -------------------------------------------------------------------------
    // C3 — Remote-Failure Injection (FaultRule) & Reflective gRPC Hooks
    // -------------------------------------------------------------------------

    public FaultMatchResult evaluateFaultMatch(String boundaryStr, String authority, String pathOrMethod) {
        return evaluateFaultMatch(boundaryStr, authority, pathOrMethod, "");
    }

    public void observeClientCall(String boundaryStr, String authority, String pathOrMethod) {
        FaultBoundary targetBoundary = FaultBoundary.parseOrNull(boundaryStr);
        if (targetBoundary == null) {
            return;
        }
        String safeAuth = toLogicalAuthority(authority);
        String safePath = pathOrMethod != null ? pathOrMethod : "";
        boundaryLock.lock();
        try {
            recordObservedCallLocked(targetBoundary, safeAuth, safePath);
            if (matchesAnyRuleBoundaryLocked(targetBoundary)) {
                targetCallReached = true;
                targetCallCount++;
            }
        } finally {
            boundaryLock.unlock();
        }
    }

    private void recordObservedCallLocked(FaultBoundary targetBoundary, String safeAuth, String safePath) {
        if (observedCalls.size() < MAX_TELEMETRY_ENTRIES) {
            observedCalls.add(targetBoundary.asLowerName() + "|" + safeAuth + "|" + safePath);
        }
    }

    private boolean matchesAnyRuleBoundaryLocked(FaultBoundary targetBoundary) {
        for (int i = 0; i < faultRules.size(); i++) {
            FaultBoundary b = faultRules.get(i).boundary;
            if (b == FaultBoundary.ANY || b == targetBoundary) {
                return true;
            }
        }
        return false;
    }

    private static String formatMatchedRuleEntry(int ruleIndex, FaultRule rule, int callIdx) {
        String authPart = rule.authority != null ? rule.authority : "*";
        String pathPart = rule.pathOrMethod != null ? rule.pathOrMethod : "*";
        int nthPart = rule.nthCall != null ? rule.nthCall.intValue() : callIdx;
        return "#" + ruleIndex + " " + rule.boundary.asLowerName()
                + ":" + authPart
                + ":" + pathPart
                + ":" + nthPart
                + "=" + rule.formatAction();
    }

    public void recordFaultInjected(FaultMatchResult match) {
        if (match == null || !match.markInjected()) {
            return;
        }
        boundaryLock.lock();
        try {
            faultInjected = true;
            faultInjectCount++;
        } finally {
            boundaryLock.unlock();
        }
    }

    public boolean hasConfiguredFaultRules() {
        return !faultRules.isEmpty();
    }

    public boolean isTargetCallReached() {
        boundaryLock.lock();
        try {
            return targetCallReached;
        } finally {
            boundaryLock.unlock();
        }
    }

    public long getTargetCallCount() {
        boundaryLock.lock();
        try {
            return targetCallCount;
        } finally {
            boundaryLock.unlock();
        }
    }

    public boolean isFaultMatched() {
        boundaryLock.lock();
        try {
            return faultMatched;
        } finally {
            boundaryLock.unlock();
        }
    }

    public long getFaultMatchCount() {
        boundaryLock.lock();
        try {
            return faultMatchCount;
        } finally {
            boundaryLock.unlock();
        }
    }

    public boolean isFaultInjected() {
        boundaryLock.lock();
        try {
            return faultInjected;
        } finally {
            boundaryLock.unlock();
        }
    }

    public long getFaultInjectCount() {
        boundaryLock.lock();
        try {
            return faultInjectCount;
        } finally {
            boundaryLock.unlock();
        }
    }

    public List<String> getMatchedRules() {
        boundaryLock.lock();
        try {
            return Collections.unmodifiableList(new ArrayList<>(matchedRules));
        } finally {
            boundaryLock.unlock();
        }
    }

    public List<String> getObservedCalls() {
        boundaryLock.lock();
        try {
            return Collections.unmodifiableList(new ArrayList<>(observedCalls));
        } finally {
            boundaryLock.unlock();
        }
    }

    public String snapshotFaultTelemetryJson() {
        boolean configured = hasConfiguredFaultRules();
        int ruleCount = faultRules.size();
        boolean reached;
        long reachedCount;
        boolean matched;
        long matchCount;
        boolean injected;
        long injectCount;
        List<String> matchedCopy;
        List<String> observedCopy;

        boundaryLock.lock();
        try {
            reached = targetCallReached;
            reachedCount = targetCallCount;
            matched = faultMatched;
            matchCount = faultMatchCount;
            injected = faultInjected;
            injectCount = faultInjectCount;
            matchedCopy = new ArrayList<>(matchedRules);
            observedCopy = new ArrayList<>(observedCalls);
        } finally {
            boundaryLock.unlock();
        }

        StringBuilder sb = new StringBuilder(256);
        sb.append('{');
        sb.append("\"configured\":").append(configured).append(',');
        sb.append("\"ruleCount\":").append(ruleCount).append(',');
        sb.append("\"targetCallReached\":").append(reached).append(',');
        sb.append("\"targetCallCount\":").append(reachedCount).append(',');
        sb.append("\"faultMatched\":").append(matched).append(',');
        sb.append("\"faultMatchCount\":").append(matchCount).append(',');
        sb.append("\"faultInjected\":").append(injected).append(',');
        sb.append("\"faultInjectCount\":").append(injectCount).append(',');
        sb.append("\"matchedRules\":");
        appendJsonStringArray(sb, matchedCopy);
        sb.append(',');
        sb.append("\"observedCalls\":");
        appendJsonStringArray(sb, observedCopy);
        sb.append('}');
        return sb.toString();
    }

    public static String snapshotCurrentFaultTelemetryJson() {
        RewindNetworkBoundary b = currentBoundary;
        if (b != null) {
            return b.snapshotFaultTelemetryJson();
        }
        return "{\"configured\":false,\"ruleCount\":0,\"targetCallReached\":false,\"targetCallCount\":0,"
                + "\"faultMatched\":false,\"faultMatchCount\":0,\"faultInjected\":false,\"faultInjectCount\":0,"
                + "\"matchedRules\":[],\"observedCalls\":[]}";
    }

    public void writeFaultTelemetry(File runDir) throws IOException {
        if (runDir == null) {
            throw new IllegalArgumentException("runDir must not be null");
        }
        if (!runDir.exists()) {
            Files.createDirectories(runDir.toPath());
        }
        File outFile = new File(runDir, "fault-telemetry.json");
        String json = snapshotFaultTelemetryJson();
        Files.write(outFile.toPath(), json.getBytes(StandardCharsets.UTF_8));
        telemetryWritten.set(true);
    }

    public static void writeCurrentFaultTelemetry(File runDir) throws IOException {
        RewindNetworkBoundary b = currentBoundary;
        if (b != null) {
            b.writeFaultTelemetry(runDir);
            return;
        }
        if (runDir == null) {
            throw new IllegalArgumentException("runDir must not be null");
        }
        if (!runDir.exists()) {
            Files.createDirectories(runDir.toPath());
        }
        File outFile = new File(runDir, "fault-telemetry.json");
        Files.write(outFile.toPath(), snapshotCurrentFaultTelemetryJson().getBytes(StandardCharsets.UTF_8));
    }

    public void finishRun(File runDir) {
        if (!hasConfiguredFaultRules() || runDir == null) {
            return;
        }
        if (!telemetryWritten.compareAndSet(false, true)) {
            return;
        }
        try {
            writeFaultTelemetry(runDir);
        } catch (IOException ignored) {
            // Best-effort flush; never fail session teardown.
        }
    }

    public void finishRun() {
        String dirStr = System.getProperty("rewind.runDir");
        if (RewindCompat.isBlank(dirStr)) {
            dirStr = System.getenv("REWIND_RUN_DIR");
        }
        if (RewindCompat.isBlank(dirStr)) {
            return;
        }
        finishRun(new File(dirStr.trim()));
    }

    private static void appendJsonStringArray(StringBuilder sb, List<String> items) {
        sb.append('[');
        for (int i = 0; i < items.size(); i++) {
            if (i > 0) {
                sb.append(',');
            }
            appendJsonString(sb, items.get(i));
        }
        sb.append(']');
    }

    private static void appendJsonString(StringBuilder sb, String s) {
        sb.append('"');
        if (s != null) {
            for (int i = 0; i < s.length(); i++) {
                char c = s.charAt(i);
                switch (c) {
                    case '"':
                        sb.append("\\\"");
                        break;
                    case '\\':
                        sb.append("\\\\");
                        break;
                    case '\b':
                        sb.append("\\b");
                        break;
                    case '\f':
                        sb.append("\\f");
                        break;
                    case '\n':
                        sb.append("\\n");
                        break;
                    case '\r':
                        sb.append("\\r");
                        break;
                    case '\t':
                        sb.append("\\t");
                        break;
                    default:
                        if (c < 0x20) {
                            sb.append(String.format(Locale.ROOT, "\\u%04x", (int) c));
                        } else {
                            sb.append(c);
                        }
                        break;
                }
            }
        }
        sb.append('"');
    }

    public FaultMatchResult evaluateFaultMatch(
            String boundaryStr, String authority, String pathOrMethod, String loc) {
        if (faultRules.isEmpty()) {
            return null;
        }
        FaultBoundary targetBoundary = FaultBoundary.parseOrNull(boundaryStr);
        if (targetBoundary == null) {
            return null;
        }
        return evaluateFaultMatchInternal(targetBoundary, authority, pathOrMethod, loc, false);
    }

    private FaultMatchResult evaluateFaultMatchInternal(
            FaultBoundary targetBoundary,
            String authority,
            String pathOrMethod,
            String loc,
            boolean replayOnly) {
        if (faultRules.isEmpty() || targetBoundary == null) {
            return null;
        }
        String safeAuth = toLogicalAuthority(authority);
        String safePath = pathOrMethod != null ? pathOrMethod : "";
        String safeLoc = loc != null ? loc : "";
        long sessionSeed = bridge != null ? bridge.seed() : 0L;
        String tid = bridge != null ? bridge.currentTid() : "T0";

        FaultMatchResult matched = null;
        NetEvent injectEv = null;

        boundaryLock.lock();
        try {
            if (replayOnly) {
                FaultActionKind winningKind = null;
                for (int i = 0; i < faultRules.size(); i++) {
                    FaultRule rule = faultRules.get(i);
                    if (!rule.matchesTarget(targetBoundary, safeAuth, safePath, sessionSeed)) {
                        continue;
                    }
                    int nextIdx = ruleMatchCounts[i] + 1;
                    if (rule.nthCall == null || nextIdx == rule.nthCall.intValue()) {
                        winningKind = rule.actionKind;
                        break;
                    }
                }
                if (winningKind != FaultActionKind.REPLAY_RESPONSE) {
                    return null;
                }
            }
            recordObservedCallLocked(targetBoundary, safeAuth, safePath);
            boolean boundaryMatchesAnyRule = false;
            for (int i = 0; i < faultRules.size(); i++) {
                FaultRule rule = faultRules.get(i);
                if (rule.boundary == FaultBoundary.ANY || rule.boundary == targetBoundary) {
                    boundaryMatchesAnyRule = true;
                }
                if (!rule.matchesTarget(targetBoundary, safeAuth, safePath, sessionSeed)) {
                    continue;
                }
                int callIdx = ++ruleMatchCounts[i];
                if (matched == null && (rule.nthCall == null || callIdx == rule.nthCall.intValue())) {
                    matched = new FaultMatchResult(rule, targetBoundary, safeAuth, safePath, callIdx);
                    faultMatched = true;
                    faultMatchCount++;
                    if (matchedRules.size() < MAX_TELEMETRY_ENTRIES) {
                        matchedRules.add(formatMatchedRuleEntry(i, rule, callIdx));
                    }
                    String res = "boundary=" + targetBoundary.asLowerName()
                            + " action=" + rule.formatAction();
                    String detail = "authority=" + safeAuth
                            + " path=" + safePath
                            + " call=" + callIdx;
                    injectEv = new NetEvent(tid, "FAULT_INJECT", safeLoc, res, detail);
                }
            }
            if (boundaryMatchesAnyRule) {
                targetCallReached = true;
                targetCallCount++;
            }
        } finally {
            boundaryLock.unlock();
        }

        if (injectEv != null && bridge != null) {
            bridge.emitStep(injectEv.tid, injectEv.op, injectEv.loc, injectEv.res, injectEv.detail);
        }
        return matched;
    }

    public void checkAndInjectFault(String boundaryStr, String authority, String pathOrMethod, String loc)
            throws IOException {
        FaultMatchResult match = evaluateFaultMatch(boundaryStr, authority, pathOrMethod, loc);
        if (match == null) {
            return;
        }
        executeFaultMatch(match, loc);
    }

    public void executeFaultMatch(FaultMatchResult match, String loc) throws IOException {
        if (match == null) {
            return;
        }
        FaultRule rule = match.rule;
        String safeLoc = loc != null ? loc : "";
        if (rule.actionKind == FaultActionKind.DELAY_MS) {
            if (bridge != null && rule.delayMs > 0L) {
                bridge.sleepVirtualMs(rule.delayMs, safeLoc);
            }
            recordFaultInjected(match);
            return;
        }
        if (rule.actionKind == FaultActionKind.REPLAY_RESPONSE) {
            if (bridge != null && rule.delayMs > 0L) {
                bridge.sleepVirtualMs(rule.delayMs, safeLoc);
            }
            recordFaultInjected(match);
            return;
        }
        Throwable t = buildFaultThrowable(match);
        if (t instanceof IOException) {
            throw (IOException) t;
        }
        if (t instanceof RuntimeException) {
            throw (RuntimeException) t;
        }
        if (t instanceof Error) {
            throw (Error) t;
        }
        throw new IOException(t);
    }

    public Throwable buildFaultThrowable(FaultMatchResult match) {
        recordFaultInjected(match);
        FaultRule rule = match.rule;
        switch (rule.actionKind) {
            case STREAM_RESET:
                return new IOException("HTTP/2 RST_STREAM (injected by Rewind fault-spec)");
            case PROTOCOL_ERROR:
                return new IOException("HTTP/2 PROTOCOL_ERROR (injected by Rewind fault-spec)");
            case CONNECTION_REFUSED:
                return new ConnectException("Connection refused (injected by Rewind fault-spec)");
            case STATUS_CODE:
                if (match.targetBoundary == FaultBoundary.GRPC) {
                    RuntimeException grpcEx = buildReflectiveGrpcStatusRuntimeException(rule.statusCode);
                    if (grpcEx != null) {
                        return grpcEx;
                    }
                    return new IOException(
                            "gRPC StatusRuntimeException: " + rule.statusCode + " (injected by Rewind fault-spec)");
                }
                return new IOException(
                        "Server returned HTTP response code: " + rule.statusCode + " (injected by Rewind fault-spec)");
            case DELAY_MS:
            default:
                return new IOException("Injected fault: " + rule.formatAction());
        }
    }

    // -------------------------------------------------------------------------
    // Deterministic In-Memory HTTP Response Replay (HttpURLConnection & HttpClient)
    // -------------------------------------------------------------------------

    public HttpURLConnection openReplayedUrlConnection(URL url, FaultMatchResult match) throws IOException {
        return openReplayedUrlConnection(url, match, "");
    }

    public HttpURLConnection openReplayedUrlConnection(URL url, FaultMatchResult match, String loc)
            throws IOException {
        if (match == null) {
            throw new IllegalArgumentException("match must not be null");
        }
        FaultRule rule = match.rule;
        String safeLoc = loc != null ? loc : "";
        if (bridge != null && rule.delayMs > 0L) {
            bridge.sleepVirtualMs(rule.delayMs, safeLoc);
        }
        recordFaultInjected(match);
        return new ReplayedHttpURLConnection(url, rule);
    }

    public HttpURLConnection tryReplayUrlConnection(URL url, String loc) throws IOException {
        if (url == null || faultRules.isEmpty()) {
            return null;
        }
        String authority = authorityOf(url);
        String path = pathOf(url);
        FaultMatchResult match = evaluateFaultMatchInternal(FaultBoundary.HTTP, authority, path, loc, true);
        if (match == null) {
            return null;
        }
        return openReplayedUrlConnection(url, match, loc);
    }

    public Object buildReplayedHttpResponse(FaultMatchResult match, Object httpRequest, Object bodyHandler)
            throws IOException {
        return buildReplayedHttpResponse(match, httpRequest, bodyHandler, "");
    }

    public Object buildReplayedHttpResponse(
            FaultMatchResult match, Object httpRequest, Object bodyHandler, String loc) throws IOException {
        java.util.concurrent.CompletableFuture<Object> response =
                buildReplayedHttpResponseAsync(match, httpRequest, bodyHandler, loc);
        try {
            return awaitReplayedHttpResponse(response, loc);
        } catch (InterruptedException ie) {
            Thread.currentThread().interrupt();
            throw new java.io.InterruptedIOException("interrupted awaiting the replayed HttpResponse body");
        }
    }

    /**
     * Waits for a replayed response with the scheduler's cooperative future wait, so a body that another
     * managed thread completes can make progress (A2:NET-15). Body failures surface as an
     * {@link IOException} like {@code HttpClient.send}; {@link RewindAbortError} always propagates.
     */
    public Object awaitReplayedHttpResponse(java.util.concurrent.CompletableFuture<Object> response, String loc)
            throws IOException, InterruptedException {
        String file = loc != null ? loc : "";
        int line = 0;
        int colon = file.lastIndexOf(':');
        if (colon > 0) {
            try {
                line = Integer.parseInt(file.substring(colon + 1));
                file = file.substring(0, colon);
            } catch (NumberFormatException ignored) {
                line = 0;
            }
        }
        try {
            return RewindHooks.cfGet(response, file, line);
        } catch (java.util.concurrent.ExecutionException ee) {
            throw replayedBodyFailure(ee.getCause() != null ? ee.getCause() : ee);
        }
    }

    private static IOException replayedBodyFailure(Throwable t) {
        while (t instanceof java.util.concurrent.CompletionException && t.getCause() != null) {
            t = t.getCause();
        }
        if (t instanceof RewindAbortError) {
            throw (RewindAbortError) t;
        }
        return new IOException(String.valueOf(t.getMessage()), t);
    }

    /**
     * Builds a replayed {@code HttpResponse} whose future completes when the body subscriber's
     * {@code getBody()} stage does; {@code sendAsync} returns it without blocking.
     */
    @SuppressWarnings({"unchecked", "rawtypes"})
    public java.util.concurrent.CompletableFuture<Object> buildReplayedHttpResponseAsync(
            FaultMatchResult match, Object httpRequest, Object bodyHandler, String loc) throws IOException {
        if (match == null) {
            throw new IllegalArgumentException("match must not be null");
        }
        FaultRule rule = match.rule;
        String safeLoc = loc != null ? loc : "";
        if (bridge != null && rule.delayMs > 0L) {
            bridge.sleepVirtualMs(rule.delayMs, safeLoc);
        }
        recordFaultInjected(match);

        final int status = rule.httpStatus != null ? rule.httpStatus.intValue() : 200;
        ClassLoader cl = httpRequest != null
                ? httpRequest.getClass().getClassLoader()
                : (bodyHandler != null ? bodyHandler.getClass().getClassLoader() : null);

        try {
            Class<?> responseCls = RewindCompat.loadReflectiveClass("java.net.http.HttpResponse", cl);
            Class<?> headersCls = RewindCompat.loadReflectiveClass("java.net.http.HttpHeaders", cl);
            Class<?> versionCls = RewindCompat.loadReflectiveClass("java.net.http.HttpClient$Version", cl);

            Map<String, List<String>> headersMap = new LinkedHashMap<>();
            for (Map.Entry<String, String> entry : rule.responseHeaders.entrySet()) {
                headersMap.put(entry.getKey(), Collections.singletonList(entry.getValue()));
            }
            Method headersOf = headersCls.getMethod("of", Map.class, BiPredicate.class);
            final Object httpHeaders = headersOf.invoke(null, headersMap, new BiPredicate<String, String>() {
                @Override
                public boolean test(String k, String v) {
                    return true;
                }
            });

            final Object version = Enum.valueOf((Class) versionCls, "HTTP_1_1");
            URI reqUri = null;
            if (httpRequest != null) {
                try {
                    Class<?> reqCls = RewindCompat.loadReflectiveClass("java.net.http.HttpRequest", cl);
                    if (reqCls.isInstance(httpRequest)) {
                        reqUri = (URI) reqCls.getMethod("uri").invoke(httpRequest);
                    }
                } catch (Throwable ignored) {
                    reqUri = null;
                }
            }
            final URI finalUri = reqUri;
            final Object finalRequest = httpRequest;

            return startReplayedHttpBody(rule, bodyHandler, httpHeaders, status, version, cl)
                    .thenApply(bodyValue -> Proxy.newProxyInstance(
                    responseCls.getClassLoader(),
                    new Class<?>[]{responseCls},
                    new InvocationHandler() {
                        @Override
                        public Object invoke(Object proxy, Method method, Object[] args) throws Throwable {
                            String name = method.getName();
                            if ("statusCode".equals(name)) {
                                return Integer.valueOf(status);
                            }
                            if ("request".equals(name)) {
                                return finalRequest;
                            }
                            if ("previousResponse".equals(name)) {
                                return Optional.empty();
                            }
                            if ("headers".equals(name)) {
                                return httpHeaders;
                            }
                            if ("body".equals(name)) {
                                return bodyValue;
                            }
                            if ("sslSession".equals(name)) {
                                return Optional.empty();
                            }
                            if ("uri".equals(name)) {
                                return finalUri;
                            }
                            if ("version".equals(name)) {
                                return version;
                            }
                            if ("equals".equals(name) && args != null && args.length == 1) {
                                return Boolean.valueOf(proxy == args[0]);
                            }
                            if ("hashCode".equals(name)) {
                                return Integer.valueOf(System.identityHashCode(proxy));
                            }
                            if ("toString".equals(name)) {
                                return "ReplayedHttpResponse[status=" + status + ", uri=" + finalUri + "]";
                            }
                            return null;
                        }
                    }));
        } catch (RewindAbortError abort) {
            throw abort;
        } catch (Throwable t) {
            throw new IOException("Failed to build replayed HttpResponse", t);
        }
    }

    public Object tryReplayHttpRequest(Object httpRequest, Object bodyHandler, String loc) throws IOException {
        if (httpRequest == null || faultRules.isEmpty()) {
            return null;
        }
        URI uri = null;
        try {
            Class<?> reqCls = RewindCompat.loadReflectiveClass(
                    "java.net.http.HttpRequest", httpRequest.getClass().getClassLoader());
            if (reqCls.isInstance(httpRequest)) {
                uri = (URI) reqCls.getMethod("uri").invoke(httpRequest);
            }
        } catch (Throwable ignored) {
            uri = null;
        }
        String authority = authorityOf(uri);
        String path = uri != null && uri.getPath() != null ? uri.getPath() : "";
        FaultMatchResult match = evaluateFaultMatch("http", authority, path, loc);
        if (match == null) {
            return null;
        }
        if (match.rule.actionKind == FaultActionKind.REPLAY_RESPONSE) {
            return buildReplayedHttpResponse(match, httpRequest, bodyHandler, loc);
        }
        executeFaultMatch(match, loc);
        return null;
    }

    /**
     * Feeds the replayed body to the caller's {@code BodyHandler} and returns its {@code getBody()} stage.
     * Delivery honours Flow demand and cancellation (see {@link ReplayedBodySubscription}); a failing
     * handler or subscriber fails the returned future, and {@link RewindAbortError} propagates (A2:NET-15).
     */
    private static java.util.concurrent.CompletableFuture<Object> startReplayedHttpBody(
            FaultRule rule,
            Object bodyHandler,
            final Object httpHeaders,
            final int status,
            final Object version,
            ClassLoader cl) {
        byte[] bodyBytes = rule.resolveResponseBodyBytes();
        try {
            Class<?> bhCls = bodyHandler == null ? null
                    : RewindCompat.loadReflectiveClass("java.net.http.HttpResponse$BodyHandler", cl);
            if (bhCls == null || !bhCls.isInstance(bodyHandler)) {
                return java.util.concurrent.CompletableFuture.completedFuture(
                        (Object) new String(bodyBytes, StandardCharsets.UTF_8));
            }
            Class<?> riCls = RewindCompat.loadReflectiveClass("java.net.http.HttpResponse$ResponseInfo", cl);
            Class<?> flowSubCls = RewindCompat.loadReflectiveClass("java.util.concurrent.Flow$Subscriber", cl);
            Class<?> flowSubscriptionCls = RewindCompat.loadReflectiveClass(
                    "java.util.concurrent.Flow$Subscription", cl);
            Class<?> bodySubCls = RewindCompat.loadReflectiveClass(
                    "java.net.http.HttpResponse$BodySubscriber", cl);
            Object responseInfo = Proxy.newProxyInstance(
                    riCls.getClassLoader(),
                    new Class<?>[]{riCls},
                    new InvocationHandler() {
                        @Override
                        public Object invoke(Object proxy, Method method, Object[] args) {
                            String name = method.getName();
                            if ("statusCode".equals(name)) {
                                return Integer.valueOf(status);
                            }
                            if ("headers".equals(name)) {
                                return httpHeaders;
                            }
                            if ("version".equals(name)) {
                                return version;
                            }
                            return null;
                        }
                    });
            Object subscriber = invokeUnwrapped(bhCls.getMethod("apply", riCls), bodyHandler, responseInfo);
            if (subscriber == null) {
                throw new NullPointerException("BodyHandler.apply returned null");
            }
            Object stage = invokeUnwrapped(bodySubCls.getMethod("getBody"), subscriber);
            if (!(stage instanceof java.util.concurrent.CompletionStage)) {
                throw new IllegalStateException("BodySubscriber.getBody() returned " + stage);
            }
            final java.util.concurrent.CompletableFuture<Object> body = new java.util.concurrent.CompletableFuture<>();
            ((java.util.concurrent.CompletionStage<?>) stage).whenComplete((v, e) -> {
                if (e != null) {
                    body.completeExceptionally(e);
                } else {
                    body.complete(v);
                }
            });
            ReplayedBodySubscription subscription =
                    new ReplayedBodySubscription(subscriber, flowSubCls, flowSubscriptionCls, bodyBytes);
            subscription.start(Proxy.newProxyInstance(
                    flowSubscriptionCls.getClassLoader(), new Class<?>[]{flowSubscriptionCls}, subscription));
            return body;
        } catch (RewindAbortError abort) {
            throw abort;
        } catch (Throwable t) {
            java.util.concurrent.CompletableFuture<Object> failed = new java.util.concurrent.CompletableFuture<>();
            failed.completeExceptionally(t);
            return failed;
        }
    }

    private static Object invokeUnwrapped(Method m, Object target, Object... args) throws Throwable {
        try {
            return m.invoke(target, args);
        } catch (InvocationTargetException ite) {
            throw ite.getCause() != null ? ite.getCause() : ite;
        }
    }

    /**
     * Reactive-Streams-conformant {@code Flow.Subscription} for one replayed body: a single
     * {@code onNext(List<ByteBuffer>)} only once demand is positive, then {@code onComplete} (immediately
     * for an empty body); nothing after {@code cancel}; {@code onError(IllegalArgumentException)} for
     * {@code request(n <= 0)} (rule 3.9). Signals are serialized by a work-in-progress counter that
     * {@link #start} holds until {@code onSubscribe} returns, so re-entrant {@code request} calls never
     * recurse. A subscriber method that throws cancels the subscription and the failure propagates.
     */
    private static final class ReplayedBodySubscription implements InvocationHandler {
        private final Object subscriber;
        private final Method onSubscribe;
        private final Method onNext;
        private final Method onError;
        private final Method onComplete;
        private final byte[] body;
        private final java.util.concurrent.atomic.AtomicLong requested = new java.util.concurrent.atomic.AtomicLong();
        private final java.util.concurrent.atomic.AtomicInteger wip = new java.util.concurrent.atomic.AtomicInteger(1);
        private volatile boolean cancelled;
        private volatile Throwable badRequest;
        private boolean bodySent;   // only touched by the wip owner
        private boolean terminated; // only touched by the wip owner

        ReplayedBodySubscription(Object subscriber, Class<?> flowSubCls, Class<?> subscriptionCls, byte[] body)
                throws NoSuchMethodException {
            this.subscriber = subscriber;
            this.onSubscribe = flowSubCls.getMethod("onSubscribe", subscriptionCls);
            this.onNext = flowSubCls.getMethod("onNext", Object.class);
            this.onError = flowSubCls.getMethod("onError", Throwable.class);
            this.onComplete = flowSubCls.getMethod("onComplete");
            this.body = body;
        }

        void start(Object subscriptionProxy) throws Throwable {
            signal(onSubscribe, subscriptionProxy);
            drain(1);
        }

        @Override
        public Object invoke(Object proxy, Method method, Object[] args) throws Throwable {
            String name = method.getName();
            if ("request".equals(name) && args != null && args.length == 1) {
                request(((Long) args[0]).longValue());
                return null;
            }
            if ("cancel".equals(name)) {
                cancelled = true;
                return null;
            }
            if ("equals".equals(name) && args != null && args.length == 1) {
                return Boolean.valueOf(proxy == args[0]);
            }
            if ("hashCode".equals(name)) {
                return Integer.valueOf(System.identityHashCode(proxy));
            }
            if ("toString".equals(name)) {
                return "ReplayedHttpBodySubscription";
            }
            return null;
        }

        private void request(long n) throws Throwable {
            if (n <= 0L) {
                if (badRequest == null) {
                    badRequest = new IllegalArgumentException(
                            "Flow.Subscription.request(" + n + "): demand must be positive (Reactive Streams 3.9)");
                }
            } else {
                long cur;
                long next;
                do {
                    cur = requested.get();
                    next = cur + n;
                    if (next < 0L) {
                        next = Long.MAX_VALUE;
                    }
                } while (!requested.compareAndSet(cur, next));
            }
            if (wip.getAndIncrement() == 0) {
                drain(1);
            }
        }

        private void drain(int missed) throws Throwable {
            for (;;) {
                if (!terminated) {
                    if (cancelled) {
                        terminated = true;
                    } else if (badRequest != null) {
                        terminated = true;
                        cancelled = true;
                        signal(onError, badRequest);
                    } else {
                        if (!bodySent && body.length == 0) {
                            bodySent = true;
                        }
                        if (!bodySent && requested.get() > 0L) {
                            bodySent = true;
                            requested.decrementAndGet();
                            signal(onNext, Collections.singletonList(ByteBuffer.wrap(body)));
                        }
                        if (bodySent && !cancelled) {
                            terminated = true;
                            signal(onComplete);
                        }
                    }
                }
                missed = wip.addAndGet(-missed);
                if (missed == 0) {
                    return;
                }
            }
        }

        private void signal(Method m, Object... args) throws Throwable {
            try {
                invokeUnwrapped(m, subscriber, args);
            } catch (Throwable t) {
                // Rule 2.13 violation: treat the subscription as cancelled and surface the failure.
                cancelled = true;
                terminated = true;
                throw t;
            }
        }
    }

    private static final class ReplayedHttpURLConnection extends HttpURLConnection {
        private final byte[] bodyBytes;
        private final Map<String, List<String>> headerFields;
        private final Map<String, String> lowerHeaders;
        private final List<String> orderedKeys;
        private final List<String> orderedValues;
        private InputStream inputStream;
        private InputStream errorStream;

        ReplayedHttpURLConnection(URL url, FaultRule rule) {
            super(url);
            int status = rule.httpStatus != null ? rule.httpStatus.intValue() : 200;
            this.responseCode = status;
            this.responseMessage = httpReasonPhrase(status);
            this.bodyBytes = rule.resolveResponseBodyBytes();

            Map<String, List<String>> fields = new LinkedHashMap<>();
            Map<String, String> lower = new LinkedHashMap<>();
            List<String> keys = new ArrayList<>();
            List<String> values = new ArrayList<>();

            String statusLine = "HTTP/1.1 " + status + (responseMessage.isEmpty() ? "" : (" " + responseMessage));
            fields.put(null, Collections.singletonList(statusLine));
            keys.add(null);
            values.add(statusLine);

            for (Map.Entry<String, String> entry : rule.responseHeaders.entrySet()) {
                String k = entry.getKey();
                String v = entry.getValue();
                fields.put(k, Collections.singletonList(v));
                if (k != null) {
                    lower.put(k.toLowerCase(Locale.ROOT), v);
                }
                keys.add(k);
                values.add(v);
            }

            this.headerFields = Collections.unmodifiableMap(fields);
            this.lowerHeaders = Collections.unmodifiableMap(lower);
            this.orderedKeys = Collections.unmodifiableList(keys);
            this.orderedValues = Collections.unmodifiableList(values);
        }

        @Override
        public void connect() throws IOException {
            connected = true;
        }

        @Override
        public void disconnect() {
            connected = false;
        }

        @Override
        public boolean usingProxy() {
            return false;
        }

        @Override
        public int getResponseCode() throws IOException {
            return responseCode;
        }

        @Override
        public String getResponseMessage() throws IOException {
            return responseMessage;
        }

        @Override
        public InputStream getInputStream() throws IOException {
            if (responseCode >= 400) {
                throw new IOException("Server returned HTTP response code: " + responseCode + " for URL: " + url);
            }
            if (inputStream == null) {
                inputStream = new ByteArrayInputStream(bodyBytes);
            }
            return inputStream;
        }

        @Override
        public InputStream getErrorStream() {
            if (responseCode < 400) {
                return null;
            }
            if (errorStream == null) {
                errorStream = new ByteArrayInputStream(bodyBytes);
            }
            return errorStream;
        }

        @Override
        public String getHeaderField(String name) {
            if (name == null) {
                return orderedValues.isEmpty() ? null : orderedValues.get(0);
            }
            return lowerHeaders.get(name.toLowerCase(Locale.ROOT));
        }

        @Override
        public Map<String, List<String>> getHeaderFields() {
            return headerFields;
        }

        @Override
        public String getHeaderFieldKey(int n) {
            if (n < 0 || n >= orderedKeys.size()) {
                return null;
            }
            return orderedKeys.get(n);
        }

        @Override
        public String getHeaderField(int n) {
            if (n < 0 || n >= orderedValues.size()) {
                return null;
            }
            return orderedValues.get(n);
        }

        @Override
        public int getContentLength() {
            long len = getContentLengthLong();
            return len > Integer.MAX_VALUE ? -1 : (int) len;
        }

        @Override
        public long getContentLengthLong() {
            String clHeader = getHeaderField("Content-Length");
            if (clHeader != null) {
                try {
                    return Long.parseLong(clHeader.trim());
                } catch (NumberFormatException ignored) {
                    // Fall back to byte array length
                }
            }
            return bodyBytes.length;
        }
    }

    private static String httpReasonPhrase(int status) {
        switch (status) {
            case 200:
                return "OK";
            case 201:
                return "Created";
            case 202:
                return "Accepted";
            case 204:
                return "No Content";
            case 301:
                return "Moved Permanently";
            case 302:
                return "Found";
            case 304:
                return "Not Modified";
            case 400:
                return "Bad Request";
            case 401:
                return "Unauthorized";
            case 403:
                return "Forbidden";
            case 404:
                return "Not Found";
            case 409:
                return "Conflict";
            case 429:
                return "Too Many Requests";
            case 500:
                return "Internal Server Error";
            case 502:
                return "Bad Gateway";
            case 503:
                return "Service Unavailable";
            case 504:
                return "Gateway Timeout";
            default:
                return "";
        }
    }

    // -------------------------------------------------------------------------
    // Reflective gRPC Hooks (Zero compile-time io.grpc dependency)
    // -------------------------------------------------------------------------

    public static Object grpcChannelNewCall(
            Object channel, Object methodDescriptor, Object callOptions, String sourceFile, int line) {
        if (channel == null) {
            throw new IllegalArgumentException("gRPC channel must not be null");
        }
        Object clientCall = invokeChannelNewCall(channel, methodDescriptor, callOptions);
        if (currentBoundary == null || clientCall == null) {
            return clientCall;
        }
        String chCls = channel.getClass().getName();
        if (chCls.contains("$MockitoMock$") || chCls.contains("$ByteBuddy$")) {
            return clientCall;
        }
        String authority = invokeZeroArgString(channel, "authority");
        String fullMethod = invokeZeroArgString(methodDescriptor, "getFullMethodName");
        String methodPath = "";
        if (!RewindCompat.isBlank(fullMethod)) {
            methodPath = fullMethod.startsWith("/") ? fullMethod : ("/" + fullMethod);
        }

        GRPC_CALLS_LOCK.lock();
        try {
            GRPC_CALLS.put(clientCall, new GrpcCallInfo(authority, methodPath));
        } finally {
            GRPC_CALLS_LOCK.unlock();
        }
        return clientCall;
    }

    public static void grpcClientCallStart(
            Object clientCall, Object listener, Object metadata, String sourceFile, int line) {
        if (clientCall == null) {
            throw new IllegalArgumentException("gRPC clientCall must not be null");
        }
        GrpcCallInfo info;
        GRPC_CALLS_LOCK.lock();
        try {
            info = GRPC_CALLS.remove(clientCall);
        } finally {
            GRPC_CALLS_LOCK.unlock();
        }

        RewindNetworkBoundary boundary = currentBoundary;
        if (boundary != null) {
            String loc = ((sourceFile != null && !sourceFile.isEmpty()) || line > 0)
                    ? RewindLoc.fileLoc(sourceFile, line)
                    : "";
            String authority = info != null ? info.authority : "";
            String methodPath = info != null ? info.methodPath : "";
            FaultMatchResult match = boundary.evaluateFaultMatch("grpc", authority, methodPath, loc);
            if (match != null) {
                ClassLoader grpcLoader = listener != null
                        ? listener.getClass().getClassLoader()
                        : clientCall.getClass().getClassLoader();
                if (match.rule.actionKind == FaultActionKind.REPLAY_RESPONSE) {
                    if (boundary.bridge != null && match.rule.delayMs > 0L) {
                        try {
                            boundary.bridge.sleepVirtualMs(match.rule.delayMs, loc);
                        } catch (IOException e) {
                            Object status = buildReflectiveGrpcStatusForFault(
                                    FaultActionKind.PROTOCOL_ERROR, e.getMessage(), grpcLoader);
                            if (status != null && invokeGrpcListenerOnClose(listener, status, metadata)) {
                                boundary.recordFaultInjected(match);
                                return;
                            }
                            throw new RuntimeException(e);
                        }
                    }
                    boundary.recordFaultInjected(match);
                    String statusCode = !RewindCompat.isBlank(match.rule.grpcStatus)
                            ? match.rule.grpcStatus
                            : "OK";
                    Object status = buildReflectiveGrpcStatus(statusCode, null, grpcLoader);
                    if (status == null) {
                        status = buildReflectiveGrpcStatus("OK", null, grpcLoader);
                    }
                    Object headersMeta = buildReflectiveGrpcMetadata(match.rule.responseHeaders, grpcLoader);
                    invokeGrpcListenerOnHeaders(listener, headersMeta != null ? headersMeta : metadata);
                    if (match.rule.grpcPayload != null) {
                        invokeGrpcListenerOnMessage(listener, match.rule);
                    }
                    Object trailersMeta = buildReflectiveGrpcMetadata(null, grpcLoader);
                    if (status != null && invokeGrpcListenerOnClose(
                            listener, status, trailersMeta != null ? trailersMeta : metadata)) {
                        return;
                    }
                    throw new RuntimeException(
                            "gRPC replay_response failed: unable to invoke listener.onClose");
                }
                if (match.rule.actionKind == FaultActionKind.DELAY_MS) {
                    if (boundary.bridge != null && match.rule.delayMs > 0L) {
                        try {
                            boundary.bridge.sleepVirtualMs(match.rule.delayMs, loc);
                        } catch (IOException e) {
                            Object status = buildReflectiveGrpcStatusForFault(
                                    FaultActionKind.PROTOCOL_ERROR, e.getMessage(), grpcLoader);
                            if (status != null && invokeGrpcListenerOnClose(listener, status, metadata)) {
                                boundary.recordFaultInjected(match);
                                return;
                            }
                            throw new RuntimeException(e);
                        }
                    }
                    boundary.recordFaultInjected(match);
                } else {
                    Object status = buildReflectiveGrpcStatusForFault(
                            match.rule.actionKind,
                            match.rule.statusCode,
                            grpcLoader);
                    boundary.recordFaultInjected(match);
                    if (status != null && invokeGrpcListenerOnClose(listener, status, metadata)) {
                        return;
                    }
                    throw new RuntimeException(
                            "gRPC fault injected: " + match.rule.formatAction());
                }
            }
        }

        invokeClientCallStart(clientCall, listener, metadata);
    }

    private static Object invokeChannelNewCall(Object channel, Object methodDescriptor, Object callOptions) {
        try {
            ClassLoader cl = channel.getClass().getClassLoader();
            Class<?> mdCls = Class.forName("io.grpc.MethodDescriptor", false, cl);
            Class<?> coCls = Class.forName("io.grpc.CallOptions", false, cl);
            Method m = channel.getClass().getMethod("newCall", mdCls, coCls);
            m.setAccessible(true);
            return m.invoke(channel, methodDescriptor, callOptions);
        } catch (InvocationTargetException e) {
            throw unwrapInvocationException(e);
        } catch (ReflectiveOperationException e) {
            Method fallback = findMethodByNameAndArity(channel.getClass(), "newCall", 2);
            if (fallback != null) {
                try {
                    fallback.setAccessible(true);
                    return fallback.invoke(channel, methodDescriptor, callOptions);
                } catch (InvocationTargetException ite) {
                    throw unwrapInvocationException(ite);
                } catch (ReflectiveOperationException inner) {
                    throw new IllegalStateException("Failed to invoke Channel.newCall reflectively", inner);
                }
            }
            throw new IllegalStateException("Failed to resolve Channel.newCall reflectively", e);
        }
    }

    private static void invokeClientCallStart(Object clientCall, Object listener, Object metadata) {
        try {
            ClassLoader cl = clientCall.getClass().getClassLoader();
            Class<?> listenerCls = Class.forName("io.grpc.ClientCall$Listener", false, cl);
            Class<?> metaCls = Class.forName("io.grpc.Metadata", false, cl);
            Method m = clientCall.getClass().getMethod("start", listenerCls, metaCls);
            m.setAccessible(true);
            m.invoke(clientCall, listener, metadata);
        } catch (InvocationTargetException e) {
            throw unwrapInvocationException(e);
        } catch (ReflectiveOperationException e) {
            Method fallback = findMethodByNameAndArity(clientCall.getClass(), "start", 2);
            if (fallback != null) {
                try {
                    fallback.setAccessible(true);
                    fallback.invoke(clientCall, listener, metadata);
                    return;
                } catch (InvocationTargetException ite) {
                    throw unwrapInvocationException(ite);
                } catch (ReflectiveOperationException inner) {
                    throw new IllegalStateException("Failed to invoke ClientCall.start reflectively", inner);
                }
            }
            throw new IllegalStateException("Failed to resolve ClientCall.start reflectively", e);
        }
    }

    private static String invokeZeroArgString(Object target, String methodName) {
        if (target == null) {
            return "";
        }
        try {
            Method m = target.getClass().getMethod(methodName);
            m.setAccessible(true);
            Object res = m.invoke(target);
            return res != null ? String.valueOf(res) : "";
        } catch (Throwable ignored) {
            return "";
        }
    }

    private static RuntimeException buildReflectiveGrpcStatusRuntimeException(String statusCode) {
        try {
            Object status = buildReflectiveGrpcStatus(statusCode, "injected by Rewind fault-spec", null);
            if (status == null) {
                return null;
            }
            Object ex = status.getClass().getMethod("asRuntimeException").invoke(status);
            return ex instanceof RuntimeException ? (RuntimeException) ex : null;
        } catch (Throwable ignored) {
            return null;
        }
    }

    private static Object buildReflectiveGrpcStatusForFault(
            FaultActionKind kind, String statusCode, ClassLoader preferredLoader) {
        switch (kind) {
            case STATUS_CODE:
                return buildReflectiveGrpcStatus(statusCode, "injected by Rewind fault-spec", preferredLoader);
            case CONNECTION_REFUSED:
                return buildReflectiveGrpcStatus("UNAVAILABLE", "Connection refused (injected by Rewind fault-spec)", preferredLoader);
            case STREAM_RESET:
                return buildReflectiveGrpcStatus("UNAVAILABLE", "HTTP/2 RST_STREAM (injected by Rewind fault-spec)", preferredLoader);
            case PROTOCOL_ERROR:
            default:
                return buildReflectiveGrpcStatus("INTERNAL", "HTTP/2 PROTOCOL_ERROR (injected by Rewind fault-spec)", preferredLoader);
        }
    }

    private static Object buildReflectiveGrpcStatus(
            String statusCode, String description, ClassLoader preferredLoader) {
        if (RewindCompat.isBlank(statusCode)) {
            return null;
        }
        try {
            Class<?> statusCls = RewindCompat.loadReflectiveClass("io.grpc.Status", preferredLoader);
            Object status;
            String trimmed = statusCode.trim();
            if (isAsciiDigits(trimmed)) {
                int codeVal = Integer.parseInt(trimmed);
                status = statusCls.getMethod("fromCodeValue", int.class).invoke(null, codeVal);
            } else {
                Class<?> codeCls = RewindCompat.loadReflectiveClass(
                        "io.grpc.Status$Code", statusCls.getClassLoader());
                @SuppressWarnings({"unchecked", "rawtypes"})
                Object enumCode = Enum.valueOf((Class) codeCls, trimmed.toUpperCase(Locale.ROOT));
                status = statusCls.getMethod("fromCode", codeCls).invoke(null, enumCode);
            }
            if (status != null && description != null) {
                status = statusCls.getMethod("withDescription", String.class).invoke(status, description);
            }
            return status;
        } catch (Throwable ignored) {
            return null;
        }
    }

    private static Object buildReflectiveGrpcMetadata(
            Map<String, String> headers, ClassLoader preferredLoader) {
        try {
            Class<?> metaCls = RewindCompat.loadReflectiveClass("io.grpc.Metadata", preferredLoader);
            Object meta = metaCls.getDeclaredConstructor().newInstance();
            if (headers != null && !headers.isEmpty()) {
                try {
                    Class<?> keyCls = RewindCompat.loadReflectiveClass("io.grpc.Metadata$Key", metaCls.getClassLoader());
                    Class<?> marshallerCls = RewindCompat.loadReflectiveClass(
                            "io.grpc.Metadata$AsciiMarshaller", metaCls.getClassLoader());
                    Object asciiMarshaller = metaCls.getField("ASCII_STRING_MARSHALLER").get(null);
                    Method keyOf = keyCls.getMethod("of", String.class, marshallerCls);
                    Method put = metaCls.getMethod("put", keyCls, Object.class);
                    for (Map.Entry<String, String> entry : headers.entrySet()) {
                        if (entry.getKey() != null && entry.getValue() != null) {
                            Object key = keyOf.invoke(null, entry.getKey(), asciiMarshaller);
                            put.invoke(meta, key, entry.getValue());
                        }
                    }
                } catch (Throwable ignored) {
                    // Best-effort header population; stub Metadata implementations may omit Key/ASCII_STRING_MARSHALLER.
                }
            }
            return meta;
        } catch (Throwable ignored) {
            return null;
        }
    }

    private static void invokeGrpcListenerOnHeaders(Object listener, Object metadata) {
        if (listener == null) {
            return;
        }
        try {
            ClassLoader cl = listener.getClass().getClassLoader();
            Class<?> metaCls = Class.forName("io.grpc.Metadata", false, cl);
            Object meta = metadata != null ? metadata : metaCls.getDeclaredConstructor().newInstance();
            Method onHeaders = listener.getClass().getMethod("onHeaders", metaCls);
            onHeaders.setAccessible(true);
            onHeaders.invoke(listener, meta);
        } catch (InvocationTargetException e) {
            throw unwrapInvocationException(e);
        } catch (Throwable ignored) {
            // Best-effort: minimal test listeners may omit onHeaders.
        }
    }

    private static void invokeGrpcListenerOnMessage(Object listener, FaultRule rule) {
        if (listener == null || rule == null || rule.grpcPayload == null) {
            return;
        }
        Method target = null;
        Method[] methods = listener.getClass().getMethods();
        for (int i = 0; i < methods.length; i++) {
            Method m = methods[i];
            if ("onMessage".equals(m.getName()) && m.getParameterCount() == 1 && !m.isBridge()) {
                target = m;
                break;
            }
        }
        if (target == null) {
            target = findMethodByNameAndArity(listener.getClass(), "onMessage", 1);
        }
        if (target == null) {
            return;
        }
        Class<?> paramType = target.getParameterTypes()[0];
        Object payloadArg;
        if (paramType == byte[].class) {
            payloadArg = rule.resolveGrpcPayloadBytes();
        } else if (paramType == String.class) {
            payloadArg = new String(rule.resolveGrpcPayloadBytes(), StandardCharsets.UTF_8);
        } else if (rule.grpcPayloadBase64) {
            payloadArg = rule.resolveGrpcPayloadBytes();
        } else {
            payloadArg = rule.grpcPayload;
        }
        try {
            target.setAccessible(true);
            target.invoke(listener, payloadArg);
        } catch (InvocationTargetException e) {
            throw unwrapInvocationException(e);
        } catch (Throwable ignored) {
            // Best-effort if listener type is incompatible.
        }
    }

    private static boolean invokeGrpcListenerOnClose(Object listener, Object status, Object metadata) {
        if (listener == null || status == null) {
            return false;
        }
        try {
            ClassLoader cl = listener.getClass().getClassLoader();
            Class<?> statusCls = Class.forName("io.grpc.Status", false, cl);
            Class<?> metaCls = Class.forName("io.grpc.Metadata", false, cl);
            Object meta = metadata != null ? metadata : metaCls.getDeclaredConstructor().newInstance();
            Method onClose = listener.getClass().getMethod("onClose", statusCls, metaCls);
            onClose.setAccessible(true);
            onClose.invoke(listener, status, meta);
            return true;
        } catch (InvocationTargetException e) {
            throw unwrapInvocationException(e);
        } catch (Throwable ignored) {
            return false;
        }
    }

    private static Method findMethodByNameAndArity(Class<?> cls, String name, int arity) {
        Method[] methods = cls.getMethods();
        for (int i = 0; i < methods.length; i++) {
            Method m = methods[i];
            if (name.equals(m.getName()) && m.getParameterCount() == arity) {
                return m;
            }
        }
        return null;
    }

    private static RuntimeException unwrapInvocationException(InvocationTargetException e) {
        Throwable cause = e.getCause();
        if (cause instanceof RuntimeException) {
            return (RuntimeException) cause;
        }
        if (cause instanceof Error) {
            throw (Error) cause;
        }
        return new RuntimeException(cause != null ? cause : e);
    }

    // -------------------------------------------------------------------------
    // Fault Rule Parsers (JSON List, JSON/File/Inline String, Inline Shorthand)
    // -------------------------------------------------------------------------

    public static List<FaultRule> parseFaultSpecsFromJsonList(List<?> items) {
        if (items == null || items.isEmpty()) {
            return Collections.emptyList();
        }
        List<FaultRule> out = new ArrayList<>(items.size());
        for (int i = 0; i < items.size(); i++) {
            Object item = items.get(i);
            if (item == null) {
                continue;
            }
            if (item instanceof Map) {
                out.add(parseFaultRuleFromMap((Map<?, ?>) item));
            } else if (item instanceof String) {
                out.addAll(parseFaultSpecString((String) item));
            } else {
                throw new IllegalArgumentException(
                        "unsupported fault spec list item type at index " + i + ": " + item.getClass().getName());
            }
        }
        return out;
    }

    public static List<FaultRule> parseFaultSpecString(String spec) {
        if (RewindCompat.isBlank(spec)) {
            return Collections.emptyList();
        }
        String trimmed = spec.trim();
        if (trimmed.startsWith("[") || trimmed.startsWith("{")) {
            Object parsed = new MiniJsonParser(trimmed).parse();
            if (parsed instanceof List) {
                return parseFaultSpecsFromJsonList((List<?>) parsed);
            }
            if (parsed instanceof Map) {
                Map<?, ?> map = (Map<?, ?>) parsed;
                Object schemaObj = map.get("schemaVersion");
                if (schemaObj != null && !FAULT_SPEC_SCHEMA_VERSION.equals(String.valueOf(schemaObj))) {
                    throw new IllegalArgumentException(
                            "unsupported fault spec schemaVersion '" + schemaObj
                                    + "', expected '" + FAULT_SPEC_SCHEMA_VERSION + "'");
                }
                if (map.containsKey("rules")) {
                    Object rulesObj = map.get("rules");
                    if (rulesObj == null) {
                        return Collections.emptyList();
                    }
                    if (!(rulesObj instanceof List)) {
                        throw new IllegalArgumentException("fault spec 'rules' must be a JSON array");
                    }
                    return parseFaultSpecsFromJsonList((List<?>) rulesObj);
                }
                if (map.containsKey("boundary")) {
                    return Collections.singletonList(parseFaultRuleFromMap(map));
                }
                return Collections.emptyList();
            }
            throw new IllegalArgumentException("fault spec JSON must be an object or array");
        }

        Path path = null;
        try {
            path = Paths.get(trimmed);
        } catch (InvalidPathException ignored) {
            path = null;
        }
        if (path != null && Files.isRegularFile(path)) {
            try {
                String content = RewindCompat.readUtf8(path);
                return parseFaultSpecString(content);
            } catch (IOException e) {
                throw new IllegalArgumentException("failed to read fault spec file: " + trimmed, e);
            }
        }

        if (trimmed.indexOf('=') >= 0) {
            return Collections.singletonList(parseInlineRule(trimmed));
        }

        if (path != null) {
            try {
                String content = RewindCompat.readUtf8(path);
                return parseFaultSpecString(content);
            } catch (IOException e) {
                throw new IllegalArgumentException("failed to read fault spec file: " + trimmed, e);
            }
        }
        throw new IllegalArgumentException("invalid fault spec: " + trimmed);
    }

    /**
     * Parses an inline fault rule of the form:
     * {@code <boundary>[:<authority>[:<pathOrMethod>[:<nthCall>]]][@seed=<S>]=<action>}.
     */
    public static FaultRule parseInlineRule(String inline) {
        if (RewindCompat.isBlank(inline)) {
            throw new IllegalArgumentException("fault rule must not be empty");
        }
        String trimmed = inline.trim();
        int eqIdx = trimmed.lastIndexOf('=');
        if (eqIdx < 0) {
            throw new IllegalArgumentException("fault rule '" + trimmed + "' must contain '=<action>'");
        }
        String lhs = trimmed.substring(0, eqIdx);
        String actionStr = trimmed.substring(eqIdx + 1);

        ParsedAction action = parseActionString(actionStr);

        Long seed = null;
        String targetStr;
        int seedIdx = lhs.lastIndexOf("@seed=");
        if (seedIdx >= 0) {
            String seedStr = lhs.substring(seedIdx + "@seed=".length()).trim();
            try {
                seed = Long.valueOf(Long.parseLong(seedStr));
            } catch (NumberFormatException e) {
                throw new IllegalArgumentException("invalid @seed value '" + seedStr + "' in fault rule", e);
            }
            targetStr = lhs.substring(0, seedIdx).trim();
        } else {
            targetStr = lhs.trim();
        }

        if (targetStr.isEmpty()) {
            throw new IllegalArgumentException("fault rule '" + trimmed + "' is missing a boundary");
        }

        int colonIdx = targetStr.indexOf(':');
        String boundaryStr = colonIdx >= 0 ? targetStr.substring(0, colonIdx) : targetStr;
        String rest = colonIdx >= 0 ? targetStr.substring(colonIdx + 1) : null;
        FaultBoundary boundary = FaultBoundary.parse(boundaryStr);

        String authority = null;
        String pathOrMethod = null;
        Integer nthCall = null;

        if (rest != null && !rest.isEmpty()) {
            List<String> segs = splitColonBracketAware(rest);
            int count = segs.size();
            if (count == 1) {
                authority = nonEmptyTrimmed(segs.get(0));
            } else if (count == 2) {
                String s0 = segs.get(0);
                String s1 = segs.get(1);
                if (!s0.trim().isEmpty() && isValidPort(s1.trim())) {
                    authority = s0.trim() + ":" + s1.trim();
                } else {
                    authority = nonEmptyTrimmed(s0);
                    pathOrMethod = nonEmptyTrimmed(s1);
                }
            } else if (count == 3) {
                String s0 = segs.get(0);
                String s1 = segs.get(1);
                String s2 = segs.get(2);
                if (!s0.trim().isEmpty() && isValidPort(s1.trim())) {
                    authority = s0.trim() + ":" + s1.trim();
                    if (isAsciiDigits(s2.trim())) {
                        nthCall = parseNthCallSegment(s2);
                    } else {
                        pathOrMethod = nonEmptyTrimmed(s2);
                    }
                } else {
                    authority = nonEmptyTrimmed(s0);
                    pathOrMethod = nonEmptyTrimmed(s1);
                    nthCall = parseNthCallSegment(s2);
                }
            } else if (count == 4) {
                String s0 = segs.get(0);
                String s1 = segs.get(1);
                String s2 = segs.get(2);
                String s3 = segs.get(3);
                if (!s0.trim().isEmpty() && isValidPort(s1.trim())) {
                    authority = s0.trim() + ":" + s1.trim();
                    pathOrMethod = nonEmptyTrimmed(s2);
                    nthCall = parseNthCallSegment(s3);
                } else {
                    throw new IllegalArgumentException("too many ':' segments in fault rule target '" + targetStr + "'");
                }
            } else {
                throw new IllegalArgumentException("too many ':' segments in fault rule target '" + targetStr + "'");
            }
        }

        return new FaultRule(
                boundary,
                authority,
                pathOrMethod,
                nthCall,
                seed,
                action.kind,
                action.statusCode,
                action.delayMs,
                action.httpStatus,
                action.responseHeaders,
                action.responseBody,
                action.responseBodyBase64,
                action.grpcStatus,
                action.grpcPayload,
                action.grpcPayloadBase64);
    }

    private static final class ParsedAction {
        final FaultActionKind kind;
        final String statusCode;
        final long delayMs;
        final Integer httpStatus;
        final Map<String, String> responseHeaders;
        final String responseBody;
        final boolean responseBodyBase64;
        final String grpcStatus;
        final String grpcPayload;
        final boolean grpcPayloadBase64;

        ParsedAction(FaultActionKind kind, String statusCode, long delayMs) {
            this(kind, statusCode, delayMs, null, null, null, false, null, null, false);
        }

        ParsedAction(
                FaultActionKind kind,
                String statusCode,
                long delayMs,
                Integer httpStatus,
                Map<String, String> responseHeaders,
                String responseBody,
                boolean responseBodyBase64,
                String grpcStatus,
                String grpcPayload,
                boolean grpcPayloadBase64) {
            this.kind = kind;
            this.statusCode = statusCode;
            this.delayMs = delayMs;
            this.httpStatus = httpStatus;
            this.responseHeaders = responseHeaders;
            this.responseBody = responseBody;
            this.responseBodyBase64 = responseBodyBase64;
            this.grpcStatus = grpcStatus;
            this.grpcPayload = grpcPayload;
            this.grpcPayloadBase64 = grpcPayloadBase64;
        }
    }

    private static FaultRule parseFaultRuleFromMap(Map<?, ?> map) {
        Object boundaryObj = map.get("boundary");
        if (boundaryObj == null) {
            throw new IllegalArgumentException("fault rule missing required 'boundary' field");
        }
        FaultBoundary boundary = FaultBoundary.parse(String.valueOf(boundaryObj));
        String authority = optionalString(map.get("authority"));
        Object pathObj = map.containsKey("pathOrMethod") ? map.get("pathOrMethod") : map.get("path_or_method");
        String pathOrMethod = optionalString(pathObj);
        Object nthObj = map.containsKey("nthCall") ? map.get("nthCall") : map.get("nth_call");
        Integer nthCall = optionalPositiveInt(nthObj, "nthCall");
        Long seed = optionalLong(map.get("seed"), "seed");

        Object actionObj = map.get("action");
        if (actionObj == null) {
            throw new IllegalArgumentException("fault rule missing required 'action' field");
        }
        ParsedAction action;
        if (actionObj instanceof String) {
            action = parseActionString((String) actionObj);
        } else if (actionObj instanceof Map) {
            action = parseActionMap((Map<?, ?>) actionObj);
        } else {
            throw new IllegalArgumentException("fault rule 'action' must be a string or object");
        }

        return new FaultRule(
                boundary,
                authority,
                pathOrMethod,
                nthCall,
                seed,
                action.kind,
                action.statusCode,
                action.delayMs,
                action.httpStatus,
                action.responseHeaders,
                action.responseBody,
                action.responseBodyBase64,
                action.grpcStatus,
                action.grpcPayload,
                action.grpcPayloadBase64);
    }

    private static ParsedAction parseActionMap(Map<?, ?> map) {
        Object kindObj = map.get("kind");
        if (kindObj == null) {
            throw new IllegalArgumentException("fault action missing required 'kind' field");
        }
        String kindNorm = String.valueOf(kindObj).trim().toLowerCase(Locale.ROOT);
        switch (kindNorm) {
            case "stream_reset":
            case "rst_stream":
            case "stream-reset":
            case "rst-stream":
                return new ParsedAction(FaultActionKind.STREAM_RESET, null, 0L);
            case "protocol_error":
            case "protocol-error":
                return new ParsedAction(FaultActionKind.PROTOCOL_ERROR, null, 0L);
            case "connection_refused":
            case "connection-refused":
            case "econnrefused":
                return new ParsedAction(FaultActionKind.CONNECTION_REFUSED, null, 0L);
            case "status_code":
            case "status-code":
                Object codeObj = map.get("code");
                if (codeObj == null || RewindCompat.isBlank(String.valueOf(codeObj))) {
                    throw new IllegalArgumentException("status_code action requires a non-empty 'code'");
                }
                return new ParsedAction(FaultActionKind.STATUS_CODE, String.valueOf(codeObj).trim(), 0L);
            case "delay_ms":
            case "delay-ms":
                Object delayObj = map.containsKey("delayMs")
                        ? map.get("delayMs")
                        : (map.containsKey("delay_ms") ? map.get("delay_ms") : map.get("ms"));
                Long delayMs = optionalLong(delayObj, "delayMs");
                if (delayMs == null || delayMs.longValue() < 0L) {
                    throw new IllegalArgumentException("delay_ms action requires non-negative 'delayMs'");
                }
                return new ParsedAction(FaultActionKind.DELAY_MS, null, delayMs.longValue());
            case "replay_response":
            case "mock_response":
            case "replay-response":
            case "mock-response":
                Object httpStatusObj = map.containsKey("httpStatus")
                        ? map.get("httpStatus")
                        : map.get("http_status");
                Integer httpStatus = optionalInt(httpStatusObj, "httpStatus");
                Map<String, String> headers = optionalHeadersMap(map.get("headers"));
                String body = optionalRawString(map.get("body"));
                Object bodyB64Obj = map.containsKey("bodyBase64")
                        ? map.get("bodyBase64")
                        : map.get("body_base64");
                boolean bodyBase64 = optionalBoolean(bodyB64Obj, "bodyBase64");
                Object grpcStatusObj = map.containsKey("grpcStatus")
                        ? map.get("grpcStatus")
                        : map.get("grpc_status");
                String grpcStatus = optionalString(grpcStatusObj);
                Object grpcPayloadObj = map.containsKey("grpcPayload")
                        ? map.get("grpcPayload")
                        : map.get("grpc_payload");
                String grpcPayload = optionalRawString(grpcPayloadObj);
                Object grpcPayloadB64Obj = map.containsKey("grpcPayloadBase64")
                        ? map.get("grpcPayloadBase64")
                        : map.get("grpc_payload_base64");
                boolean grpcPayloadBase64 = optionalBoolean(grpcPayloadB64Obj, "grpcPayloadBase64");
                Object replayDelayObj = map.containsKey("delayMs")
                        ? map.get("delayMs")
                        : (map.containsKey("delay_ms") ? map.get("delay_ms") : map.get("ms"));
                Long replayDelay = optionalLong(replayDelayObj, "delayMs");
                long delayVal = replayDelay != null ? replayDelay.longValue() : 0L;
                if (delayVal < 0L) {
                    throw new IllegalArgumentException("replay_response action requires non-negative 'delayMs'");
                }
                return new ParsedAction(
                        FaultActionKind.REPLAY_RESPONSE,
                        null,
                        delayVal,
                        httpStatus,
                        headers,
                        body,
                        bodyBase64,
                        grpcStatus,
                        grpcPayload,
                        grpcPayloadBase64);
            default:
                throw new IllegalArgumentException("unsupported fault action kind '" + kindObj + "'");
        }
    }

    private static ParsedAction parseActionString(String s) {
        if (RewindCompat.isBlank(s)) {
            throw new IllegalArgumentException("fault action must not be empty");
        }
        String trimmed = s.trim();
        String lower = trimmed.toLowerCase(Locale.ROOT);
        switch (lower) {
            case "stream_reset":
            case "rst_stream":
            case "stream-reset":
            case "rst-stream":
                return new ParsedAction(FaultActionKind.STREAM_RESET, null, 0L);
            case "protocol_error":
            case "protocol-error":
                return new ParsedAction(FaultActionKind.PROTOCOL_ERROR, null, 0L);
            case "connection_refused":
            case "connection-refused":
            case "econnrefused":
                return new ParsedAction(FaultActionKind.CONNECTION_REFUSED, null, 0L);
            case "replay_response":
            case "mock_response":
            case "replay-response":
            case "mock-response":
                return new ParsedAction(FaultActionKind.REPLAY_RESPONSE, null, 0L);
            default:
                break;
        }

        int colon = trimmed.indexOf(':');
        if (colon > 0) {
            String prefix = trimmed.substring(0, colon).trim().toLowerCase(Locale.ROOT);
            String val = trimmed.substring(colon + 1).trim();
            if ("status_code".equals(prefix) || "status-code".equals(prefix) || "status".equals(prefix)) {
                if (val.isEmpty()) {
                    throw new IllegalArgumentException("status_code action requires a non-empty code");
                }
                return new ParsedAction(FaultActionKind.STATUS_CODE, val, 0L);
            }
            if ("delay_ms".equals(prefix) || "delay-ms".equals(prefix) || "delay".equals(prefix)) {
                try {
                    long delayMs = Long.parseLong(val);
                    if (delayMs < 0L) {
                        throw new IllegalArgumentException("invalid delay_ms value '" + val + "'");
                    }
                    return new ParsedAction(FaultActionKind.DELAY_MS, null, delayMs);
                } catch (NumberFormatException e) {
                    throw new IllegalArgumentException("invalid delay_ms value '" + val + "'", e);
                }
            }
            if ("replay_response".equals(prefix)
                    || "mock_response".equals(prefix)
                    || "replay-response".equals(prefix)
                    || "mock-response".equals(prefix)) {
                String rawAfterPrefix = trimmed.substring(colon + 1);
                if (rawAfterPrefix.trim().isEmpty()) {
                    return new ParsedAction(FaultActionKind.REPLAY_RESPONSE, null, 0L);
                }
                int secondColon = rawAfterPrefix.indexOf(':');
                String statusPart = (secondColon >= 0
                        ? rawAfterPrefix.substring(0, secondColon)
                        : rawAfterPrefix).trim();
                String bodyPart = secondColon >= 0 ? rawAfterPrefix.substring(secondColon + 1) : null;
                if (isAsciiDigits(statusPart)) {
                    Integer httpStatus = Integer.valueOf(Integer.parseInt(statusPart));
                    return new ParsedAction(
                            FaultActionKind.REPLAY_RESPONSE, null, 0L,
                            httpStatus, null, bodyPart, false, null, null, false);
                }
                String grpcStatus = nonEmptyTrimmed(statusPart);
                return new ParsedAction(
                        FaultActionKind.REPLAY_RESPONSE, null, 0L,
                        null, null, null, false, grpcStatus, bodyPart, false);
            }
        }
        throw new IllegalArgumentException("unsupported fault action '" + trimmed + "'");
    }

    private static String optionalRawString(Object val) {
        return val != null ? String.valueOf(val) : null;
    }

    private static Integer optionalInt(Object val, String field) {
        if (val == null) {
            return null;
        }
        if (val instanceof Number) {
            return Integer.valueOf(((Number) val).intValue());
        }
        String s = String.valueOf(val).trim();
        if (s.isEmpty()) {
            return null;
        }
        try {
            return Integer.valueOf(Integer.parseInt(s));
        } catch (NumberFormatException e) {
            throw new IllegalArgumentException("invalid integer for '" + field + "': " + s, e);
        }
    }

    private static boolean optionalBoolean(Object val, String field) {
        if (val == null) {
            return false;
        }
        if (val instanceof Boolean) {
            return ((Boolean) val).booleanValue();
        }
        String s = String.valueOf(val).trim().toLowerCase(Locale.ROOT);
        if (s.isEmpty() || "false".equals(s)) {
            return false;
        }
        if ("true".equals(s)) {
            return true;
        }
        throw new IllegalArgumentException("invalid boolean for '" + field + "': " + val);
    }

    private static Map<String, String> optionalHeadersMap(Object val) {
        if (val == null) {
            return null;
        }
        if (!(val instanceof Map)) {
            throw new IllegalArgumentException("replay_response 'headers' must be a JSON object");
        }
        Map<?, ?> raw = (Map<?, ?>) val;
        Map<String, String> out = new LinkedHashMap<>();
        for (Map.Entry<?, ?> entry : raw.entrySet()) {
            if (entry.getKey() != null && entry.getValue() != null) {
                out.put(String.valueOf(entry.getKey()), String.valueOf(entry.getValue()));
            }
        }
        return out;
    }

    private static String optionalString(Object val) {
        if (val == null) {
            return null;
        }
        return nonEmptyTrimmed(String.valueOf(val));
    }

    private static Integer optionalPositiveInt(Object val, String field) {
        if (val == null) {
            return null;
        }
        int parsed;
        if (val instanceof Number) {
            parsed = ((Number) val).intValue();
        } else {
            String s = String.valueOf(val).trim();
            if (s.isEmpty()) {
                return null;
            }
            try {
                parsed = Integer.parseInt(s);
            } catch (NumberFormatException e) {
                throw new IllegalArgumentException("invalid integer for '" + field + "': " + s, e);
            }
        }
        if (parsed < 1) {
            throw new IllegalArgumentException("fault rule " + field + " must be >= 1 (1-based)");
        }
        return Integer.valueOf(parsed);
    }

    private static Long optionalLong(Object val, String field) {
        if (val == null) {
            return null;
        }
        if (val instanceof Number) {
            return Long.valueOf(((Number) val).longValue());
        }
        String s = String.valueOf(val).trim();
        if (s.isEmpty()) {
            return null;
        }
        try {
            return Long.valueOf(Long.parseLong(s));
        } catch (NumberFormatException e) {
            throw new IllegalArgumentException("invalid integer for '" + field + "': " + s, e);
        }
    }

    private static Integer parseNthCallSegment(String s) {
        String t = s.trim();
        if (t.isEmpty()) {
            return null;
        }
        try {
            int n = Integer.parseInt(t);
            if (n <= 0) {
                throw new IllegalArgumentException("fault rule nthCall must be >= 1 (1-based)");
            }
            return Integer.valueOf(n);
        } catch (NumberFormatException e) {
            throw new IllegalArgumentException("invalid nthCall '" + t + "' in fault rule", e);
        }
    }

    private static List<String> splitColonBracketAware(String s) {
        List<String> parts = new ArrayList<>();
        int depth = 0;
        int start = 0;
        for (int i = 0; i < s.length(); i++) {
            char ch = s.charAt(i);
            if (ch == '[') {
                depth++;
            } else if (ch == ']') {
                if (depth > 0) {
                    depth--;
                }
            } else if (ch == ':' && depth == 0) {
                parts.add(s.substring(start, i));
                start = i + 1;
            }
        }
        parts.add(s.substring(start));
        return parts;
    }

    private static String nonEmptyTrimmed(String s) {
        if (s == null) {
            return null;
        }
        String t = s.trim();
        return t.isEmpty() ? null : t;
    }

    private static boolean isValidPort(String s) {
        if (!isAsciiDigits(s)) {
            return false;
        }
        try {
            int p = Integer.parseInt(s);
            return p >= 1 && p <= 65535;
        } catch (NumberFormatException ignored) {
            return false;
        }
    }

    private static boolean isAsciiDigits(String s) {
        if (s == null || s.isEmpty()) {
            return false;
        }
        for (int i = 0; i < s.length(); i++) {
            char c = s.charAt(i);
            if (c < '0' || c > '9') {
                return false;
            }
        }
        return true;
    }

    private static boolean matchPattern(String pattern, String haystack, boolean caseInsensitive) {
        if (pattern == null || pattern.isEmpty() || "*".equals(pattern)) {
            return true;
        }
        if (haystack == null) {
            return false;
        }
        if (pattern.indexOf('*') >= 0 || pattern.indexOf('?') >= 0) {
            if (caseInsensitive) {
                return globMatch(
                        pattern.toLowerCase(Locale.ROOT),
                        haystack.toLowerCase(Locale.ROOT));
            }
            return globMatch(pattern, haystack);
        }
        if (caseInsensitive) {
            return haystack.toLowerCase(Locale.ROOT).contains(pattern.toLowerCase(Locale.ROOT));
        }
        return haystack.contains(pattern);
    }

    private static boolean globMatch(String pattern, String text) {
        int pi = 0;
        int ti = 0;
        int starPi = -1;
        int starTi = 0;
        int pLen = pattern.length();
        int tLen = text.length();

        while (ti < tLen) {
            if (pi < pLen && (pattern.charAt(pi) == '?' || pattern.charAt(pi) == text.charAt(ti))) {
                pi++;
                ti++;
            } else if (pi < pLen && pattern.charAt(pi) == '*') {
                starPi = pi;
                starTi = ti;
                pi++;
            } else if (starPi >= 0) {
                pi = starPi + 1;
                starTi++;
                ti = starTi;
            } else {
                return false;
            }
        }

        while (pi < pLen && pattern.charAt(pi) == '*') {
            pi++;
        }
        return pi == pLen;
    }

    /**
     * Minimal self-contained recursive-descent JSON parser (Java 8 {@code java.base} only).
     */
    private static final class MiniJsonParser {
        private final String src;
        private int pos;

        MiniJsonParser(String src) {
            this.src = src;
        }

        Object parse() {
            Object value = parseValue();
            skipWhitespace();
            if (pos < src.length()) {
                throw new IllegalArgumentException(
                        "unexpected trailing JSON character at index " + pos + ": " + src.charAt(pos));
            }
            return value;
        }

        private Object parseValue() {
            skipWhitespace();
            if (pos >= src.length()) {
                throw new IllegalArgumentException("unexpected end of JSON");
            }
            char c = src.charAt(pos);
            switch (c) {
                case '{':
                    return parseObject();
                case '[':
                    return parseArray();
                case '"':
                    return parseString();
                case 't':
                    expectLiteral("true");
                    return Boolean.TRUE;
                case 'f':
                    expectLiteral("false");
                    return Boolean.FALSE;
                case 'n':
                    expectLiteral("null");
                    return null;
                default:
                    if (c == '-' || (c >= '0' && c <= '9')) {
                        return parseNumber();
                    }
                    throw new IllegalArgumentException("unexpected JSON token at index " + pos + ": " + c);
            }
        }

        private Map<String, Object> parseObject() {
            expectChar('{');
            Map<String, Object> map = new LinkedHashMap<>();
            skipWhitespace();
            if (peek('}')) {
                pos++;
                return map;
            }
            while (true) {
                skipWhitespace();
                if (!peek('"')) {
                    throw new IllegalArgumentException("expected JSON object key at index " + pos);
                }
                String key = parseString();
                skipWhitespace();
                expectChar(':');
                Object value = parseValue();
                map.put(key, value);
                skipWhitespace();
                if (peek('}')) {
                    pos++;
                    return map;
                }
                expectChar(',');
            }
        }

        private List<Object> parseArray() {
            expectChar('[');
            List<Object> list = new ArrayList<>();
            skipWhitespace();
            if (peek(']')) {
                pos++;
                return list;
            }
            while (true) {
                list.add(parseValue());
                skipWhitespace();
                if (peek(']')) {
                    pos++;
                    return list;
                }
                expectChar(',');
            }
        }

        private String parseString() {
            expectChar('"');
            StringBuilder sb = new StringBuilder();
            while (pos < src.length()) {
                char c = src.charAt(pos++);
                if (c == '"') {
                    return sb.toString();
                }
                if (c == '\\') {
                    if (pos >= src.length()) {
                        throw new IllegalArgumentException("unterminated JSON escape");
                    }
                    char esc = src.charAt(pos++);
                    switch (esc) {
                        case '"':
                        case '\\':
                        case '/':
                            sb.append(esc);
                            break;
                        case 'b':
                            sb.append('\b');
                            break;
                        case 'f':
                            sb.append('\f');
                            break;
                        case 'n':
                            sb.append('\n');
                            break;
                        case 'r':
                            sb.append('\r');
                            break;
                        case 't':
                            sb.append('\t');
                            break;
                        case 'u':
                            if (pos + 4 > src.length()) {
                                throw new IllegalArgumentException("invalid \\u escape in JSON");
                            }
                            String hex = src.substring(pos, pos + 4);
                            pos += 4;
                            try {
                                sb.append((char) Integer.parseInt(hex, 16));
                            } catch (NumberFormatException e) {
                                throw new IllegalArgumentException("invalid \\uXXXX escape: " + hex, e);
                            }
                            break;
                        default:
                            throw new IllegalArgumentException("invalid JSON escape \\" + esc);
                    }
                } else {
                    sb.append(c);
                }
            }
            throw new IllegalArgumentException("unterminated JSON string");
        }

        private Number parseNumber() {
            int start = pos;
            if (peek('-')) {
                pos++;
            }
            consumeDigits();
            boolean isFloat = false;
            if (peek('.')) {
                isFloat = true;
                pos++;
                consumeDigits();
            }
            if (peek('e') || peek('E')) {
                isFloat = true;
                pos++;
                if (peek('+') || peek('-')) {
                    pos++;
                }
                consumeDigits();
            }
            String numStr = src.substring(start, pos);
            try {
                if (isFloat) {
                    return Double.valueOf(Double.parseDouble(numStr));
                }
                return Long.valueOf(Long.parseLong(numStr));
            } catch (NumberFormatException e) {
                throw new IllegalArgumentException("invalid JSON number: " + numStr, e);
            }
        }

        private void consumeDigits() {
            int start = pos;
            while (pos < src.length()) {
                char c = src.charAt(pos);
                if (c < '0' || c > '9') {
                    break;
                }
                pos++;
            }
            if (pos == start) {
                throw new IllegalArgumentException("expected digit in JSON number at index " + pos);
            }
        }

        private void expectLiteral(String literal) {
            if (!src.startsWith(literal, pos)) {
                throw new IllegalArgumentException("expected '" + literal + "' at index " + pos);
            }
            pos += literal.length();
        }

        private void expectChar(char expected) {
            if (pos >= src.length() || src.charAt(pos) != expected) {
                throw new IllegalArgumentException("expected '" + expected + "' at index " + pos);
            }
            pos++;
        }

        private boolean peek(char ch) {
            return pos < src.length() && src.charAt(pos) == ch;
        }

        private void skipWhitespace() {
            while (pos < src.length()) {
                char c = src.charAt(pos);
                if (c != ' ' && c != '\t' && c != '\n' && c != '\r') {
                    break;
                }
                pos++;
            }
        }
    }
}
