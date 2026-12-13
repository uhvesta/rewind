package dev.rewind.rt;

import java.io.IOException;
import java.io.InputStream;
import java.lang.ref.WeakReference;
import java.lang.reflect.InvocationHandler;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.lang.reflect.Proxy;
import java.net.BindException;
import java.net.HttpURLConnection;
import java.net.InetSocketAddress;
import java.net.SocketAddress;
import java.net.URI;
import java.net.URL;
import java.net.URLConnection;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Deque;
import java.util.IdentityHashMap;
import java.util.Iterator;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Executor;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.atomic.AtomicReference;
import java.util.concurrent.locks.ReentrantLock;

/**
 * Reflection-only cooperative bridge for {@code com.sun.net.httpserver.HttpServer},
 * {@code java.net.http.HttpClient}, and {@code URLConnection}/{@code HttpURLConnection}.
 * Compiles with {@code --release 8} and depends only on {@code java.base}.
 */
public final class RewindHttpServerSupport {

    private RewindHttpServerSupport() {
    }

    private static volatile Class<?> httpServerClass;
    private static volatile Method httpServerCreateNoArgMethod;
    private static volatile Method httpServerCreateMethod;
    private static volatile Method httpServerBindMethod;
    private static volatile Method httpServerStartMethod;
    private static volatile Method httpServerStopMethod;
    private static volatile Method httpServerSetExecutorMethod;
    private static volatile Method httpServerGetExecutorMethod;
    private static volatile Method httpServerGetAddressMethod;
    private static volatile Method httpServerCreateContextMethod;
    private static volatile Method httpContextSetHandlerMethod;
    private static volatile Method httpContextGetServerMethod;
    private static volatile Class<?> httpHandlerClass;
    private static volatile boolean httpServerMetaInit;

    private static volatile Class<?> httpClientClass;
    private static volatile Class<?> httpClientBuilderClass;
    private static volatile Method httpClientNewBuilderMethod;
    private static volatile Method httpClientNewHttpClientMethod;
    private static volatile Method httpClientBuilderExecutorMethod;
    private static volatile Method httpClientBuilderBuildMethod;
    private static volatile Method httpClientSendMethod;
    private static volatile Method httpClientSendAsyncMethod;
    private static volatile Method httpRequestUriMethod;
    private static volatile Method httpResponseHeadersMethod;
    private static volatile Method httpHeadersFirstValueMethod;
    private static volatile boolean httpClientMetaInit;

    private static final Object STATE_LOCK = new Object();
    private static final Map<Object, ServerBridgeState> SERVER_BRIDGES = new IdentityHashMap<>();
    private static final Map<Object, InetSocketAddress> SERVER_LOGICAL_ADDRESSES = new IdentityHashMap<>();
    private static final Map<Object, Boolean> BUILDER_HAS_EXECUTOR =
            Collections.synchronizedMap(new IdentityHashMap<Object, Boolean>());
    private static final List<WeakReference<ServerBridgeState>> SESSION_SERVERS = new ArrayList<>();
    private static RewindHttpBridgeExecutor asyncBridgeExecutor;

    private static RewindNetworkBoundary currentNetBoundary() {
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.getNetworkBoundary() : RewindNetworkBoundary.current();
    }

    private static void ensureHttpServerMeta() {
        if (httpServerMetaInit) {
            return;
        }
        synchronized (STATE_LOCK) {
            if (httpServerMetaInit) {
                return;
            }
            try {
                Class<?> srv = RewindCompat.loadReflectiveClass("com.sun.net.httpserver.HttpServer", null);
                Class<?> ctx = RewindCompat.loadReflectiveClass("com.sun.net.httpserver.HttpContext", null);
                Class<?> hdl = RewindCompat.loadReflectiveClass("com.sun.net.httpserver.HttpHandler", null);
                httpServerClass = srv;
                httpHandlerClass = hdl;
                httpServerCreateNoArgMethod = srv.getMethod("create");
                httpServerCreateMethod = srv.getMethod("create", InetSocketAddress.class, int.class);
                httpServerBindMethod = srv.getMethod("bind", InetSocketAddress.class, int.class);
                httpServerStartMethod = srv.getMethod("start");
                httpServerStopMethod = srv.getMethod("stop", int.class);
                httpServerSetExecutorMethod = srv.getMethod("setExecutor", Executor.class);
                httpServerGetExecutorMethod = srv.getMethod("getExecutor");
                httpServerGetAddressMethod = srv.getMethod("getAddress");
                httpServerCreateContextMethod = srv.getMethod("createContext", String.class, hdl);
                httpContextSetHandlerMethod = ctx.getMethod("setHandler", hdl);
                httpContextGetServerMethod = ctx.getMethod("getServer");
            } catch (Throwable ignored) {
            }
            httpServerMetaInit = true;
        }
    }

    private static void ensureHttpClientMeta() {
        if (httpClientMetaInit) {
            return;
        }
        synchronized (STATE_LOCK) {
            if (httpClientMetaInit) {
                return;
            }
            try {
                Class<?> hc = RewindCompat.loadReflectiveClass("java.net.http.HttpClient", null);
                Class<?> builder = RewindCompat.loadReflectiveClass("java.net.http.HttpClient$Builder", null);
                Class<?> req = RewindCompat.loadReflectiveClass("java.net.http.HttpRequest", null);
                Class<?> resp = RewindCompat.loadReflectiveClass("java.net.http.HttpResponse", null);
                Class<?> hdrs = RewindCompat.loadReflectiveClass("java.net.http.HttpHeaders", null);
                Class<?> bodyHandler = RewindCompat.loadReflectiveClass("java.net.http.HttpResponse$BodyHandler", null);
                httpClientClass = hc;
                httpClientBuilderClass = builder;
                httpClientNewBuilderMethod = hc.getMethod("newBuilder");
                httpClientNewHttpClientMethod = hc.getMethod("newHttpClient");
                httpClientBuilderExecutorMethod = builder.getMethod("executor", Executor.class);
                httpClientBuilderBuildMethod = builder.getMethod("build");
                httpClientSendMethod = hc.getMethod("send", req, bodyHandler);
                httpClientSendAsyncMethod = hc.getMethod("sendAsync", req, bodyHandler);
                httpRequestUriMethod = req.getMethod("uri");
                httpResponseHeadersMethod = resp.getMethod("headers");
                httpHeadersFirstValueMethod = hdrs.getMethod("firstValue", String.class);
            } catch (Throwable ignored) {
            }
            httpClientMetaInit = true;
        }
    }

    private static Object invokeReflect(Method m, Object target, Object... args) throws Throwable {
        try {
            return m.invoke(target, args);
        } catch (InvocationTargetException ite) {
            throw ite.getCause() != null ? ite.getCause() : ite;
        }
    }

    private static RuntimeException rethrowUnchecked(Throwable t) {
        if (t instanceof RuntimeException) {
            throw (RuntimeException) t;
        }
        if (t instanceof Error) {
            throw (Error) t;
        }
        throw new RuntimeException(t);
    }

    private static void rethrowIoOrUnchecked(Throwable t) throws IOException {
        if (t instanceof IOException) {
            throw (IOException) t;
        }
        throw rethrowUnchecked(t);
    }

    private static void rethrowIoOrInterruptedOrUnchecked(Throwable t)
            throws IOException, InterruptedException {
        if (t instanceof InterruptedException) {
            throw (InterruptedException) t;
        }
        rethrowIoOrUnchecked(t);
    }

    /** Work reached a bridge that is shut down or whose worker is gone (A2:NET-12). */
    static final class BridgeStoppedException extends java.util.concurrent.RejectedExecutionException {
        private static final long serialVersionUID = 1L;

        BridgeStoppedException() {
            super("rewind HTTP bridge is shut down");
        }
    }

    /**
     * Bridged work whose submitter must learn when it will never run: the bridge stopped before the
     * worker reached it, or the delegate executor rejected it (A2:NET-12, A2:NET-13).
     */
    abstract static class BridgeTask implements Runnable {
        abstract void reject(Throwable cause);
    }

    /**
     * Cooperative Executor bridging {@code HttpServer}'s unmanaged {@code "HTTP-Dispatcher"}
     * onto a pre-spawned managed {@link RewindThread} using only a real JDK {@link ReentrantLock}
     * (never {@link RewindReentrantLock}) so {@code "HTTP-Dispatcher"} never triggers {@code unmanaged_thread}.
     */
    public static final class RewindHttpBridgeExecutor implements Executor {
        private final ReentrantLock bridgeLock = new ReentrantLock();
        private final Deque<Runnable> taskQueue = new ArrayDeque<>();
        private final AtomicLong enqueueSeq = new AtomicLong(0L);
        private final Executor delegate;
        private final RewindScheduler session;
        private volatile boolean stopped = false;
        private volatile RewindThread workerThread;
        // Guarded by bridgeLock: whether a worker was started, and whether it has left its loop for good.
        // Every accepted task is run by the worker or rejected exactly once (A2:NET-12).
        private boolean workerStarted = false;
        private boolean workerRetired = false;

        RewindHttpBridgeExecutor(RewindScheduler session, Executor delegate, String workerName) {
            this.session = session;
            this.delegate = delegate;
            this.workerThread = new RewindThread(this::workerLoop, workerName);
            this.workerThread.setDaemon(true);
        }

        void startWorkerOnManagedThread() {
            RewindThread wt = this.workerThread;
            bridgeLock.lock();
            try {
                if (stopped || workerStarted || wt == null || wt.getState() != Thread.State.NEW) {
                    return;
                }
                workerStarted = true;
            } finally {
                bridgeLock.unlock();
            }
            // Started outside bridgeLock: thread start is a scheduling point.
            wt.start();
        }

        /**
         * Accepts the task or throws {@link BridgeStoppedException}; accepted tasks are never dropped silently.
         */
        @Override
        public void execute(Runnable command) {
            if (command == null) {
                throw new NullPointerException();
            }
            bridgeLock.lock();
            try {
                if (stopped) {
                    throw new BridgeStoppedException();
                }
                taskQueue.addLast(command);
                enqueueSeq.incrementAndGet();
            } finally {
                bridgeLock.unlock();
            }
            session.onHttpExchangeEnqueued(workerThread);
        }

        private void workerLoop() {
            boolean waitedForThisTask = false;
            try {
                // Keeps draining after shutdown(): work accepted before the stop still runs here.
                while (RewindScheduler.isActive()) {
                    Runnable next;
                    long seenSeq;
                    bridgeLock.lock();
                    try {
                        next = taskQueue.pollFirst();
                        if (next == null) {
                            if (stopped) {
                                return;
                            }
                            seenSeq = enqueueSeq.get();
                        } else {
                            seenSeq = -1L;
                        }
                    } finally {
                        bridgeLock.unlock();
                    }
                    if (next == null) {
                        waitedForThisTask = session.awaitHttpExchange(enqueueSeq, seenSeq, "httpserver.accept");
                        continue;
                    }
                    if (!waitedForThisTask) {
                        session.recordHttpExchangeAcceptStep("httpserver.accept");
                    }
                    waitedForThisTask = false;
                    if (delegate == null) {
                        try {
                            next.run();
                        } catch (RewindAbortError abort) {
                            throw abort;
                        } catch (Throwable ignored) {
                            // A failing raw task behaves as on any executor thread; BridgeTasks settle their own promise.
                        }
                        continue;
                    }
                    try {
                        delegate.execute(next);
                    } catch (Throwable rejected) {
                        // A2:NET-13: hand the delegate's rejection to the waiting submitter. A raw ServerImpl
                        // exchange cannot be closed from here (jdk.httpserver internals); server.stop() closes it.
                        if (next instanceof BridgeTask) {
                            ((BridgeTask) next).reject(rejected);
                        }
                        if (rejected instanceof RewindAbortError) {
                            throw (RewindAbortError) rejected;
                        }
                    }
                }
            } finally {
                retireWorker();
            }
        }

        private void retireWorker() {
            List<Runnable> orphaned;
            bridgeLock.lock();
            try {
                stopped = true;
                workerRetired = true;
                orphaned = drainLocked();
            } finally {
                bridgeLock.unlock();
            }
            rejectAll(orphaned);
        }

        private List<Runnable> drainLocked() {
            List<Runnable> out = new ArrayList<>(taskQueue);
            taskQueue.clear();
            return out;
        }

        private static void rejectAll(List<Runnable> tasks) {
            if (tasks == null) {
                return;
            }
            for (Runnable r : tasks) {
                if (r instanceof BridgeTask) {
                    try {
                        ((BridgeTask) r).reject(new BridgeStoppedException());
                    } catch (Throwable ignored) {
                        // keep settling the remaining tasks
                    }
                }
            }
        }

        void shutdown() {
            List<Runnable> orphaned = null;
            bridgeLock.lock();
            try {
                stopped = true;
                enqueueSeq.incrementAndGet();
                if (!workerStarted || workerRetired) {
                    // No worker will ever drain the queue: settle every accepted task now.
                    orphaned = drainLocked();
                }
            } finally {
                bridgeLock.unlock();
            }
            rejectAll(orphaned);
            session.onHttpExchangeEnqueued(workerThread);
        }

        RewindThread getWorkerThread() {
            return workerThread;
        }
    }

    private static final class ServerBridgeState {
        final Object server;
        Executor originalExecutor;
        RewindHttpBridgeExecutor bridgeExecutor;
        boolean started = false;

        ServerBridgeState(Object server) {
            this.server = server;
        }
    }

    private static ServerBridgeState getOrCreateBridgeState(Object server) {
        synchronized (STATE_LOCK) {
            ServerBridgeState st = SERVER_BRIDGES.get(server);
            if (st == null) {
                st = new ServerBridgeState(server);
                SERVER_BRIDGES.put(server, st);
                SESSION_SERVERS.add(new WeakReference<>(st));
            }
            return st;
        }
    }

    private static RewindHttpBridgeExecutor ensureAsyncBridgeExecutor(RewindScheduler sched) {
        synchronized (STATE_LOCK) {
            if (asyncBridgeExecutor == null || asyncBridgeExecutor.session != sched || asyncBridgeExecutor.stopped) {
                asyncBridgeExecutor = new RewindHttpBridgeExecutor(sched, null, "rewind-httpclient-bridge");
                if (sched.isManagedCurrentThread()) {
                    asyncBridgeExecutor.startWorkerOnManagedThread();
                }
            }
            return asyncBridgeExecutor;
        }
    }

    static boolean tryDispatchToManagedBridge(Runnable task) {
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || !RewindScheduler.isActive() || task == null) {
            return false;
        }
        RewindHttpBridgeExecutor exec;
        synchronized (STATE_LOCK) {
            exec = asyncBridgeExecutor;
            if ((exec == null || exec.session != sched || exec.stopped) && !SERVER_BRIDGES.isEmpty()) {
                for (ServerBridgeState st : SERVER_BRIDGES.values()) {
                    if (st.bridgeExecutor != null && !st.bridgeExecutor.stopped && st.bridgeExecutor.session == sched) {
                        exec = st.bridgeExecutor;
                        break;
                    }
                }
            }
        }
        if (exec == null || exec.session != sched || exec.stopped) {
            return false;
        }
        final Runnable bridged = task;
        try {
            exec.execute(new BridgeTask() {
                @Override
                public void run() {
                    bridged.run();
                }

                @Override
                void reject(Throwable cause) {
                    // Same fallback the caller takes when no bridge is available.
                    java.util.concurrent.ForkJoinPool.commonPool().execute(bridged);
                }
            });
        } catch (java.util.concurrent.RejectedExecutionException stoppedRace) {
            return false;
        }
        return true;
    }

    // ---- HttpServer / HttpContext hooks ----

    private static void auditHttpServerHardcodedBind(
            InetSocketAddress addr, String sourceFile, int line) throws IOException {
        if (addr != null && addr.getPort() > 0 && RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onHardcodedPortBind(RewindLoc.fileLoc(sourceFile, line), addr, addr.getPort());
            }
        }
    }

    private static void recordHttpServerBindSuccess(
            RewindNetworkBoundary net, Object server, int logicalPort) throws Throwable {
        if (net == null || server == null) {
            return;
        }
        Object physAddrObj = invokeReflect(httpServerGetAddressMethod, server);
        if (physAddrObj instanceof InetSocketAddress) {
            InetSocketAddress physAddr = (InetSocketAddress) physAddrObj;
            int physPort = physAddr.getPort();
            net.recordBindSuccess(logicalPort, physPort);
            if (logicalPort > 0 && physPort != logicalPort) {
                InetSocketAddress logicalAddr = physAddr.getAddress() != null
                        ? new InetSocketAddress(physAddr.getAddress(), logicalPort)
                        : InetSocketAddress.createUnresolved(physAddr.getHostString(), logicalPort);
                synchronized (STATE_LOCK) {
                    SERVER_LOGICAL_ADDRESSES.put(server, logicalAddr);
                }
            }
        }
    }

    private static int getPhysicalServerPort(Object server) {
        if (server == null || httpServerGetAddressMethod == null) {
            return -1;
        }
        try {
            Object addrObj = invokeReflect(httpServerGetAddressMethod, server);
            if (addrObj instanceof InetSocketAddress) {
                return ((InetSocketAddress) addrObj).getPort();
            }
        } catch (Throwable ignored) {
        }
        return -1;
    }

    public static Object httpServerCreate() throws IOException {
        ensureHttpServerMeta();
        try {
            return invokeReflect(httpServerCreateNoArgMethod, null);
        } catch (Throwable t) {
            rethrowIoOrUnchecked(t);
            return null;
        }
    }

    public static Object httpServerCreate(
            InetSocketAddress addr, int backlog, String sourceFile, int line) throws IOException {
        ensureHttpServerMeta();
        auditHttpServerHardcodedBind(addr, sourceFile, line);
        RewindNetworkBoundary net = currentNetBoundary();
        if (net != null && net.isPortIsolationActive() && addr != null) {
            Object server = null;
            List<Integer> candidates = net.candidateBindPorts(addr.getPort());
            for (int i = 0; i < candidates.size(); i++) {
                InetSocketAddress target =
                        (InetSocketAddress) net.translateBindEndpoint(addr, candidates.get(i).intValue());
                try {
                    server = invokeReflect(httpServerCreateMethod, null, target, Integer.valueOf(backlog));
                    break;
                } catch (BindException be) {
                    if (i == candidates.size() - 1) {
                        throw be;
                    }
                } catch (Throwable t) {
                    rethrowIoOrUnchecked(t);
                    return null;
                }
            }
            try {
                recordHttpServerBindSuccess(net, server, addr.getPort());
            } catch (Throwable t) {
                rethrowIoOrUnchecked(t);
            }
            return server;
        }
        Object server;
        try {
            server = invokeReflect(httpServerCreateMethod, null, addr, Integer.valueOf(backlog));
        } catch (Throwable t) {
            rethrowIoOrUnchecked(t);
            return null;
        }
        if (net != null && addr != null) {
            try {
                recordHttpServerBindSuccess(net, server, addr.getPort());
            } catch (Throwable t) {
                rethrowIoOrUnchecked(t);
            }
        }
        return server;
    }

    public static void httpServerBind(
            Object server, InetSocketAddress addr, int backlog, String sourceFile, int line) throws IOException {
        ensureHttpServerMeta();
        if (server == null) {
            throw new NullPointerException();
        }
        auditHttpServerHardcodedBind(addr, sourceFile, line);
        RewindNetworkBoundary net = currentNetBoundary();
        if (net != null && net.isPortIsolationActive() && addr != null) {
            List<Integer> candidates = net.candidateBindPorts(addr.getPort());
            for (int i = 0; i < candidates.size(); i++) {
                InetSocketAddress target =
                        (InetSocketAddress) net.translateBindEndpoint(addr, candidates.get(i).intValue());
                try {
                    invokeReflect(httpServerBindMethod, server, target, Integer.valueOf(backlog));
                    break;
                } catch (BindException be) {
                    if (i == candidates.size() - 1) {
                        throw be;
                    }
                } catch (Throwable t) {
                    rethrowIoOrUnchecked(t);
                    return;
                }
            }
            try {
                recordHttpServerBindSuccess(net, server, addr.getPort());
            } catch (Throwable t) {
                rethrowIoOrUnchecked(t);
            }
            return;
        }
        try {
            invokeReflect(httpServerBindMethod, server, addr, Integer.valueOf(backlog));
        } catch (Throwable t) {
            rethrowIoOrUnchecked(t);
        }
        if (net != null) {
            int logicalPort = addr != null ? addr.getPort() : 0;
            try {
                recordHttpServerBindSuccess(net, server, logicalPort);
            } catch (Throwable t) {
                rethrowIoOrUnchecked(t);
            }
        }
    }

    public static InetSocketAddress httpServerGetAddress(Object server) {
        ensureHttpServerMeta();
        if (server == null) {
            throw new NullPointerException();
        }
        synchronized (STATE_LOCK) {
            InetSocketAddress logical = SERVER_LOGICAL_ADDRESSES.get(server);
            if (logical != null) {
                return logical;
            }
        }
        try {
            return (InetSocketAddress) invokeReflect(httpServerGetAddressMethod, server);
        } catch (Throwable t) {
            throw rethrowUnchecked(t);
        }
    }

    public static void httpServerStart(Object server) {
        ensureHttpServerMeta();
        if (server == null) {
            throw new NullPointerException();
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive()) {
            sched.markHttpBridgeUsed();
            ServerBridgeState st = getOrCreateBridgeState(server);
            try {
                Object currentExec = invokeReflect(httpServerGetExecutorMethod, server);
                if (!(currentExec instanceof RewindHttpBridgeExecutor)) {
                    st.originalExecutor = (Executor) currentExec;
                    RewindHttpBridgeExecutor bridge = new RewindHttpBridgeExecutor(
                            sched, st.originalExecutor, "rewind-http-bridge");
                    st.bridgeExecutor = bridge;
                    invokeReflect(httpServerSetExecutorMethod, server, bridge);
                }
                if (st.bridgeExecutor != null) {
                    st.bridgeExecutor.startWorkerOnManagedThread();
                }
                ensureAsyncBridgeExecutor(sched);
                sched.registerHttpServer(server);
                RewindNetworkBoundary net = currentNetBoundary();
                int physPort = getPhysicalServerPort(server);
                if (net != null && physPort > 0 && !net.isOwnedPhysicalOrLogicalPort(physPort)) {
                    net.recordBindSuccess(0, physPort);
                }
                InetSocketAddress isa = httpServerGetAddress(server);
                if (isa != null) {
                    sched.onPortBind(server, isa, 0, RewindStackWalker.findUserCallerLoc());
                }
                st.started = true;
            } catch (Throwable t) {
                throw rethrowUnchecked(t);
            }
        }
        try {
            invokeReflect(httpServerStartMethod, server);
        } catch (Throwable t) {
            throw rethrowUnchecked(t);
        }
    }

    public static void httpServerStop(Object server, int delay) {
        ensureHttpServerMeta();
        if (server == null) {
            throw new NullPointerException();
        }
        int physPort = getPhysicalServerPort(server);
        ServerBridgeState st;
        synchronized (STATE_LOCK) {
            st = SERVER_BRIDGES.remove(server);
            SERVER_LOGICAL_ADDRESSES.remove(server);
        }
        RewindScheduler sched = RewindScheduler.current();
        if (st != null && st.bridgeExecutor != null) {
            // Shut down and drain the cooperative bridge worker BEFORE calling ServerImpl.stop(delay)
            // so no paused managed thread can hold ServerImpl internal locks while stop() joins the dispatcher.
            shutdownAndJoinBridgeExecutor(st.bridgeExecutor, sched);
        }
        try {
            stopServerBounded(server, delay);
        } finally {
            RewindNetworkBoundary net = currentNetBoundary();
            if (net != null && physPort > 0) {
                net.releaseBoundPort(physPort);
            }
            if (sched != null) {
                sched.unregisterHttpServer(server);
            }
        }
    }

    public static void httpServerSetExecutor(Object server, Executor executor) {
        ensureHttpServerMeta();
        if (server == null) {
            throw new NullPointerException();
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive()) {
            ServerBridgeState st = getOrCreateBridgeState(server);
            if (!(executor instanceof RewindHttpBridgeExecutor)) {
                st.originalExecutor = executor;
            }
            if (st.started && st.bridgeExecutor != null) {
                // Keep bridge installed while active; wrap updated delegate on restart if needed
                return;
            }
        }
        try {
            invokeReflect(httpServerSetExecutorMethod, server, executor);
        } catch (Throwable t) {
            throw rethrowUnchecked(t);
        }
    }

    public static Executor httpServerGetExecutor(Object server) {
        ensureHttpServerMeta();
        if (server == null) {
            throw new NullPointerException();
        }
        ServerBridgeState st;
        synchronized (STATE_LOCK) {
            st = SERVER_BRIDGES.get(server);
        }
        try {
            Object exec = invokeReflect(httpServerGetExecutorMethod, server);
            if (exec instanceof RewindHttpBridgeExecutor && st != null) {
                return st.originalExecutor;
            }
            return (Executor) exec;
        } catch (Throwable t) {
            throw rethrowUnchecked(t);
        }
    }

    public static Object httpServerCreateContext(Object server, String path, Object handler) {
        ensureHttpServerMeta();
        if (server == null) {
            throw new NullPointerException();
        }
        Object wrapped = wrapHttpHandler(server, handler);
        try {
            return invokeReflect(httpServerCreateContextMethod, server, path, wrapped);
        } catch (Throwable t) {
            throw rethrowUnchecked(t);
        }
    }

    public static void httpContextSetHandler(Object context, Object handler) {
        ensureHttpServerMeta();
        if (context == null) {
            throw new NullPointerException();
        }
        Object server = null;
        try {
            server = invokeReflect(httpContextGetServerMethod, context);
        } catch (Throwable ignored) {
        }
        Object wrapped = wrapHttpHandler(server, handler);
        try {
            invokeReflect(httpContextSetHandlerMethod, context, wrapped);
        } catch (Throwable t) {
            throw rethrowUnchecked(t);
        }
    }

    private static Object wrapHttpHandler(Object server, Object handler) {
        if (handler == null || httpHandlerClass == null || !RewindScheduler.isActive()) {
            return handler;
        }
        if (Proxy.isProxyClass(handler.getClass())
                && Proxy.getInvocationHandler(handler) instanceof WrappedHttpHandler) {
            return handler;
        }
        return Proxy.newProxyInstance(
                httpHandlerClass.getClassLoader(),
                new Class<?>[]{httpHandlerClass},
                new WrappedHttpHandler(server, handler));
    }

    private static final class WrappedHttpHandler implements InvocationHandler {
        private final Object server;
        private final Object delegate;

        WrappedHttpHandler(Object server, Object delegate) {
            this.server = server;
            this.delegate = delegate;
        }

        @Override
        public Object invoke(Object proxy, Method method, Object[] args) throws Throwable {
            String name = method.getName();
            if ("equals".equals(name) && method.getParameterCount() == 1) {
                return Boolean.valueOf(proxy == args[0] || delegate.equals(args[0]));
            }
            if ("hashCode".equals(name) && method.getParameterCount() == 0) {
                return Integer.valueOf(delegate.hashCode());
            }
            if ("toString".equals(name) && method.getParameterCount() == 0) {
                return delegate.toString();
            }
            if (!"handle".equals(name) || args == null || args.length != 1) {
                return invokeReflect(method, delegate, args);
            }
            RewindScheduler sched = RewindScheduler.current();
            if (sched == null || !RewindScheduler.isActive()) {
                return invokeReflect(method, delegate, args);
            }
            sched.onHttpExchangeStarted();
            try {
                if (sched.isManagedCurrentThread()) {
                    return invokeReflect(method, delegate, args);
                }
                ServerBridgeState st;
                synchronized (STATE_LOCK) {
                    st = server != null ? SERVER_BRIDGES.get(server) : null;
                }
                RewindHttpBridgeExecutor bridge = (st != null && st.bridgeExecutor != null)
                        ? st.bridgeExecutor
                        : asyncBridgeExecutor;
                if (bridge != null && !bridge.stopped && bridge.session == sched) {
                    final CompletableFuture<Object> done = new CompletableFuture<>();
                    try {
                        bridge.execute(new BridgeTask() {
                            @Override
                            public void run() {
                                try {
                                    done.complete(invokeReflect(method, delegate, args));
                                } catch (Throwable t) {
                                    done.completeExceptionally(t);
                                    if (t instanceof RewindAbortError) {
                                        throw (RewindAbortError) t;
                                    }
                                }
                            }

                            @Override
                            void reject(Throwable cause) {
                                done.completeExceptionally(cause);
                            }
                        });
                    } catch (BridgeStoppedException stoppedRace) {
                        // Shutdown won the race with the stopped check above: same as a stopped bridge.
                        return invokeReflect(method, delegate, args);
                    }
                    try {
                        return done.get();
                    } catch (ExecutionException ee) {
                        Throwable cause = ee.getCause();
                        if (cause instanceof BridgeStoppedException) {
                            // Queued but never reached by the worker before shutdown (A2:NET-12).
                            return invokeReflect(method, delegate, args);
                        }
                        // Includes the delegate executor's rejection (A2:NET-13): ServerImpl closes the exchange.
                        throw cause != null ? cause : ee;
                    }
                }
                return invokeReflect(method, delegate, args);
            } finally {
                sched.onHttpExchangeFinished();
            }
        }
    }

    public static void shutdownAllForSession() {
        List<ServerBridgeState> servers;
        List<Object> mappedServers;
        RewindHttpBridgeExecutor asyncExec;
        synchronized (STATE_LOCK) {
            servers = new ArrayList<>(SERVER_BRIDGES.values());
            SERVER_BRIDGES.clear();
            mappedServers = new ArrayList<>(SERVER_LOGICAL_ADDRESSES.keySet());
            SERVER_LOGICAL_ADDRESSES.clear();
            Iterator<WeakReference<ServerBridgeState>> it = SESSION_SERVERS.iterator();
            while (it.hasNext()) {
                ServerBridgeState s = it.next().get();
                if (s != null && !servers.contains(s)) {
                    servers.add(s);
                }
                it.remove();
            }
            asyncExec = asyncBridgeExecutor;
            asyncBridgeExecutor = null;
        }
        ensureHttpServerMeta();
        RewindNetworkBoundary net = currentNetBoundary();
        RewindScheduler sched = RewindScheduler.current();
        shutdownAndJoinBridgeExecutor(asyncExec, sched);
        for (ServerBridgeState st : servers) {
            int physPort = getPhysicalServerPort(st.server);
            shutdownAndJoinBridgeExecutor(st.bridgeExecutor, sched);
            if (st.started && httpServerStopMethod != null) {
                stopServerBounded(st.server, 0);
            }
            if (net != null && physPort > 0) {
                net.releaseBoundPort(physPort);
            }
        }
        if (net != null) {
            for (Object srv : mappedServers) {
                int physPort = getPhysicalServerPort(srv);
                if (physPort > 0) {
                    net.releaseBoundPort(physPort);
                }
            }
        }
    }

    private static void shutdownAndJoinBridgeExecutor(
            RewindHttpBridgeExecutor bridgeExecutor, RewindScheduler sched) {
        if (bridgeExecutor == null) {
            return;
        }
        bridgeExecutor.shutdown();
        RewindThread wt = bridgeExecutor.getWorkerThread();
        if (wt == null || !wt.isAlive()) {
            return;
        }
        try {
            if (sched != null && RewindScheduler.isActive()) {
                if (sched.isManagedCurrentThread()) {
                    sched.joinThread(wt, 2000L, 0, "httpserver.stop");
                }
            } else {
                wt.join(2000L);
            }
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }
    }

    private static void stopServerBounded(Object server, int delay) {
        if (server == null || httpServerStopMethod == null) {
            return;
        }
        RewindThread stopper = new RewindThread(() -> {
            try {
                invokeReflect(httpServerStopMethod, server, delay);
            } catch (Throwable ignored) {
            }
        }, "rewind-httpserver-stop");
        stopper.setDaemon(true);
        stopper.setInternalJvmBypass(true);
        stopper.start();
        try {
            stopper.join(Math.max(2000L, Math.max(0, delay) * 1000L + 1000L));
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }
    }

    // ---- HttpClient hooks ----

    public static Object httpClientNewHttpClient() {
        ensureHttpClientMeta();
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive() && httpClientNewBuilderMethod != null) {
            try {
                sched.markHttpBridgeUsed();
                Object builder = invokeReflect(httpClientNewBuilderMethod, null);
                invokeReflect(httpClientBuilderExecutorMethod, builder, RewindHooks.forkJoinCommonPool());
                return invokeReflect(httpClientBuilderBuildMethod, builder);
            } catch (Throwable t) {
                throw rethrowUnchecked(t);
            }
        }
        try {
            return invokeReflect(httpClientNewHttpClientMethod, null);
        } catch (Throwable t) {
            throw rethrowUnchecked(t);
        }
    }

    public static Object httpClientBuilderExecutor(Object builder, Executor executor) {
        ensureHttpClientMeta();
        if (builder == null) {
            throw new NullPointerException();
        }
        BUILDER_HAS_EXECUTOR.put(builder, Boolean.TRUE);
        try {
            return invokeReflect(httpClientBuilderExecutorMethod, builder, executor);
        } catch (Throwable t) {
            throw rethrowUnchecked(t);
        }
    }

    public static Object httpClientBuilderBuild(Object builder) {
        ensureHttpClientMeta();
        if (builder == null) {
            throw new NullPointerException();
        }
        RewindScheduler sched = RewindScheduler.current();
        try {
            if (sched != null && RewindScheduler.isActive()) {
                sched.markHttpBridgeUsed();
                if (!Boolean.TRUE.equals(BUILDER_HAS_EXECUTOR.remove(builder))) {
                    invokeReflect(httpClientBuilderExecutorMethod, builder, RewindHooks.forkJoinCommonPool());
                }
            } else {
                BUILDER_HAS_EXECUTOR.remove(builder);
            }
            return invokeReflect(httpClientBuilderBuildMethod, builder);
        } catch (Throwable t) {
            throw rethrowUnchecked(t);
        }
    }

    private static URI extractHttpRequestUri(Object request) {
        if (request == null) {
            return null;
        }
        try {
            Method uriMethod = httpRequestUriMethod != null
                    ? httpRequestUriMethod
                    : request.getClass().getMethod("uri");
            Object res = uriMethod.invoke(request);
            return res instanceof URI ? (URI) res : null;
        } catch (Throwable ignored) {
            return null;
        }
    }

    private static boolean isHttpResponseConnectionClose(Object resp) {
        if (resp == null || httpResponseHeadersMethod == null || httpHeadersFirstValueMethod == null) {
            return false;
        }
        try {
            Object headers = httpResponseHeadersMethod.invoke(resp);
            if (headers == null) {
                return false;
            }
            Object optObj = httpHeadersFirstValueMethod.invoke(headers, "connection");
            if (optObj instanceof Optional) {
                Optional<?> opt = (Optional<?>) optObj;
                if (opt.isPresent()) {
                    Object val = opt.get();
                    return val != null && "close".equalsIgnoreCase(String.valueOf(val).trim());
                }
            }
        } catch (Throwable ignored) {
        }
        return false;
    }

    public static Object httpClientSend(
            Object client, Object request, Object bodyHandler, String sourceFile, int line)
            throws IOException, InterruptedException {
        ensureHttpClientMeta();
        if (client == null) {
            throw new NullPointerException();
        }
        RewindScheduler sched = RewindScheduler.current();
        RewindNetworkBoundary net = currentNetBoundary();
        String loc = RewindLoc.fileLoc(sourceFile, line);

        String authority = null;
        int logicalPort = 0;
        String path = "";
        if (net != null) {
            URI uri = extractHttpRequestUri(request);
            authority = net.authorityOf(uri);
            logicalPort = net.logicalPortOf(uri);
            path = uri != null && uri.getPath() != null ? uri.getPath() : "";
        }

        RewindHooks.onHttpSend(request, sourceFile, line);
        Object effReq = net != null ? net.translateHttpRequest(request) : request;

        RewindNetworkBoundary.HttpCheckout checkout = null;
        if (net != null) {
            RewindNetworkBoundary.FaultMatchResult match = net.evaluateFaultMatch("http", authority, path, loc);
            if (match != null && match.rule.actionKind == RewindNetworkBoundary.FaultActionKind.REPLAY_RESPONSE) {
                return net.buildReplayedHttpResponse(match, effReq, bodyHandler, loc);
            }
            if (match != null) {
                net.executeFaultMatch(match, loc);
            }
            checkout = net.checkoutHttpConnection(authority, logicalPort, loc);
        }

        boolean useHelper = sched != null && RewindScheduler.isActive() && sched.hasActiveHttpServers()
                && sched.isManagedCurrentThread();
        if (useHelper) {
            ensureAsyncBridgeExecutor(sched);
        }

        try {
            Object resp;
            if (useHelper) {
                resp = runOnIoHelperChecked("http.send", loc,
                        () -> invokeReflect(httpClientSendMethod, client, effReq, bodyHandler));
            } else {
                resp = invokeReflect(httpClientSendMethod, client, effReq, bodyHandler);
            }
            if (net != null && checkout != null) {
                boolean closeHdr = isHttpResponseConnectionClose(resp);
                net.returnHttpConnection(
                        checkout, closeHdr, closeHdr ? "connection_close" : "response_complete", loc);
            }
            return resp;
        } catch (Throwable t) {
            if (net != null && checkout != null) {
                net.returnHttpConnection(checkout, true, "io_error", loc);
            }
            rethrowIoOrInterruptedOrUnchecked(t);
            return null;
        }
    }

    @SuppressWarnings("unchecked")
    public static CompletableFuture<Object> httpClientSendAsync(
            Object client, Object request, Object bodyHandler, String sourceFile, int line) {
        ensureHttpClientMeta();
        if (client == null) {
            throw new NullPointerException();
        }
        String loc = RewindLoc.fileLoc(sourceFile, line);
        RewindScheduler sched = RewindScheduler.current();
        RewindNetworkBoundary net = currentNetBoundary();

        String authority = null;
        int logicalPort = 0;
        String path = "";
        if (net != null) {
            URI uri = extractHttpRequestUri(request);
            authority = net.authorityOf(uri);
            logicalPort = net.logicalPortOf(uri);
            path = uri != null && uri.getPath() != null ? uri.getPath() : "";
        }

        try {
            RewindHooks.onHttpSend(request, sourceFile, line);
        } catch (IOException ioe) {
            CompletableFuture<Object> failed = new CompletableFuture<>();
            failed.completeExceptionally(ioe);
            return failed;
        }

        Object effReq = net != null ? net.translateHttpRequest(request) : request;
        RewindNetworkBoundary.HttpCheckout checkout = null;
        if (net != null) {
            RewindNetworkBoundary.FaultMatchResult match = net.evaluateFaultMatch("http", authority, path, loc);
            if (match != null && match.rule.actionKind == RewindNetworkBoundary.FaultActionKind.REPLAY_RESPONSE) {
                try {
                    return CompletableFuture.completedFuture(
                            net.buildReplayedHttpResponse(match, effReq, bodyHandler, loc));
                } catch (IOException ioe) {
                    CompletableFuture<Object> failed = new CompletableFuture<>();
                    failed.completeExceptionally(ioe);
                    return failed;
                }
            }
            if (match != null && match.rule.actionKind != RewindNetworkBoundary.FaultActionKind.DELAY_MS) {
                CompletableFuture<Object> failed = new CompletableFuture<>();
                failed.completeExceptionally(net.buildFaultThrowable(match));
                return failed;
            }
            if (match != null) {
                try {
                    net.executeFaultMatch(match, loc);
                } catch (IOException ioe) {
                    CompletableFuture<Object> failed = new CompletableFuture<>();
                    failed.completeExceptionally(ioe);
                    return failed;
                }
            }
            checkout = net.checkoutHttpConnection(authority, logicalPort, loc);
        }

        boolean trackAsync = sched != null && RewindScheduler.isActive() && sched.hasActiveHttpServers();
        if (trackAsync) {
            ensureAsyncBridgeExecutor(sched);
            sched.onAsyncHttpIoStarted();
        }
        try {
            CompletableFuture<Object> cf = (CompletableFuture<Object>) invokeReflect(
                    httpClientSendAsyncMethod, client, effReq, bodyHandler);
            if (cf != null) {
                if (net != null || trackAsync) {
                    final RewindNetworkBoundary finalNet = net;
                    final RewindNetworkBoundary.HttpCheckout finalCheckout = checkout;
                    cf.whenComplete((res, ex) -> {
                        if (finalNet != null && finalCheckout != null) {
                            finalNet.returnHttpConnection(
                                    finalCheckout,
                                    ex != null || isHttpResponseConnectionClose(res),
                                    ex != null ? "io_error" : "async_complete",
                                    loc);
                        }
                        if (trackAsync) {
                            sched.onAsyncHttpIoFinished();
                        }
                    });
                }
            } else {
                if (net != null && checkout != null) {
                    net.returnHttpConnection(checkout, true, "io_error", loc);
                }
                if (trackAsync) {
                    sched.onAsyncHttpIoFinished();
                }
            }
            return cf;
        } catch (Throwable t) {
            if (net != null && checkout != null) {
                net.returnHttpConnection(checkout, true, "io_error", loc);
            }
            if (trackAsync) {
                sched.onAsyncHttpIoFinished();
            }
            throw rethrowUnchecked(t);
        }
    }

    // ---- URL / URLConnection / HttpURLConnection hooks ----

    private static <T> T runPreparedUrlIo(
            URLConnection conn,
            String op,
            String loc,
            RewindNetworkBoundary net,
            IoAction<T> action) throws IOException {
        if (net != null) {
            net.prepareUrlConnectionSend(conn, conn.getURL(), loc);
        }
        try {
            return runOnIoHelperIo(op, loc, action);
        } catch (Throwable t) {
            if (net != null) {
                net.finishUrlConnectionNow(conn, true, "io_error", loc);
            }
            rethrowIoOrUnchecked(t);
            return null;
        }
    }

    public static InputStream urlOpenStream(URL url, String sourceFile, int line) throws IOException {
        if (url == null) {
            throw new NullPointerException();
        }
        String loc = RewindLoc.fileLoc(sourceFile, line);
        RewindNetworkBoundary net = currentNetBoundary();
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                String detail = net != null ? net.formatLogicalUrl(url) : String.valueOf(url);
                sched.onNetworkIo("url.open", loc, detail);
            }
        }
        URL physicalUrl = net != null ? net.translateConnectUrl(url) : url;
        if (net != null) {
            java.net.HttpURLConnection replayed = net.tryReplayUrlConnection(url, loc);
            if (replayed != null) {
                return replayed.getInputStream();
            }
            URLConnection conn = physicalUrl.openConnection();
            net.registerUrlConnection(conn, url);
            net.prepareUrlConnectionSend(conn, url, loc);
            try {
                InputStream raw = runOnIoHelperIo("url.openStream", loc, conn::getInputStream);
                return net.wrapUrlConnectionStream(conn, raw, loc);
            } catch (Throwable t) {
                net.finishUrlConnectionNow(conn, true, "io_error", loc);
                rethrowIoOrUnchecked(t);
                return null;
            }
        }
        return runOnIoHelperIo("url.openStream", loc, physicalUrl::openStream);
    }

    public static void urlConnectionConnect(URLConnection conn, String sourceFile, int line) throws IOException {
        if (conn == null) {
            throw new NullPointerException();
        }
        String loc = RewindLoc.fileLoc(sourceFile, line);
        RewindNetworkBoundary net = currentNetBoundary();
        runPreparedUrlIo(conn, "url.connect", loc, net, () -> {
            conn.connect();
            return null;
        });
    }

    public static InputStream urlConnectionGetInputStream(
            URLConnection conn, String sourceFile, int line) throws IOException {
        if (conn == null) {
            throw new NullPointerException();
        }
        String loc = RewindLoc.fileLoc(sourceFile, line);
        RewindNetworkBoundary net = currentNetBoundary();
        InputStream raw = runPreparedUrlIo(conn, "url.getInputStream", loc, net, conn::getInputStream);
        return net != null ? net.wrapUrlConnectionStream(conn, raw, loc) : raw;
    }

    public static int httpUrlConnectionGetResponseCode(
            HttpURLConnection conn, String sourceFile, int line) throws IOException {
        if (conn == null) {
            throw new NullPointerException();
        }
        String loc = RewindLoc.fileLoc(sourceFile, line);
        RewindNetworkBoundary net = currentNetBoundary();
        return runPreparedUrlIo(conn, "http.getResponseCode", loc, net, conn::getResponseCode).intValue();
    }

    public static String httpUrlConnectionGetResponseMessage(
            HttpURLConnection conn, String sourceFile, int line) throws IOException {
        if (conn == null) {
            throw new NullPointerException();
        }
        String loc = RewindLoc.fileLoc(sourceFile, line);
        RewindNetworkBoundary net = currentNetBoundary();
        return runPreparedUrlIo(conn, "http.getResponseMessage", loc, net, conn::getResponseMessage);
    }

    public static InputStream httpUrlConnectionGetErrorStream(
            HttpURLConnection conn, String sourceFile, int line) {
        if (conn == null) {
            throw new NullPointerException();
        }
        String loc = RewindLoc.fileLoc(sourceFile, line);
        RewindNetworkBoundary net = currentNetBoundary();
        try {
            InputStream raw = runOnIoHelperChecked("http.getErrorStream", loc, conn::getErrorStream);
            return net != null ? net.wrapUrlConnectionStream(conn, raw, loc) : raw;
        } catch (Throwable t) {
            throw rethrowUnchecked(t);
        }
    }

    public static void httpUrlConnectionDisconnect(
            HttpURLConnection conn, String sourceFile, int line) {
        if (conn == null) {
            throw new NullPointerException();
        }
        String loc = RewindLoc.fileLoc(sourceFile, line);
        RewindNetworkBoundary net = currentNetBoundary();
        try {
            conn.disconnect();
        } finally {
            if (net != null) {
                net.finishUrlConnectionNow(conn, false, "disconnect", loc);
            }
        }
    }

    @FunctionalInterface
    private interface IoAction<T> {
        T run() throws Throwable;
    }

    private static <T> T runOnIoHelperIo(String op, String loc, IoAction<T> action) throws IOException {
        try {
            return runOnIoHelperChecked(op, loc, action);
        } catch (Throwable t) {
            rethrowIoOrUnchecked(t);
            return null;
        }
    }

    private static <T> T runOnIoHelperChecked(String op, String loc, IoAction<T> action) throws Throwable {
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || !RewindScheduler.isActive() || !sched.hasActiveHttpServers()
                || !sched.isManagedCurrentThread()) {
            return action.run();
        }
        final AtomicReference<T> resultRef = new AtomicReference<>();
        final AtomicReference<Throwable> errRef = new AtomicReference<>();
        RewindScheduler.ExternalIoWaiter waiter = sched.awaitCooperativeExternalIo(op, loc, w -> {
            RewindThread helper = new RewindThread(() -> {
                try {
                    resultRef.set(action.run());
                } catch (Throwable t) {
                    errRef.set(t);
                } finally {
                    sched.completeCooperativeExternalIo(w);
                }
            }, "rewind-io-helper");
            helper.setDaemon(true);
            helper.setInternalJvmBypass(true);
            helper.start();
        });
        if (waiter == null) {
            return action.run();
        }
        Throwable err = errRef.get();
        if (err != null) {
            throw err;
        }
        return resultRef.get();
    }
}
