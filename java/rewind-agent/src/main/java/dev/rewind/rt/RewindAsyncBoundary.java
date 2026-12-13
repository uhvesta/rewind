package dev.rewind.rt;

import java.lang.ref.ReferenceQueue;
import java.lang.ref.WeakReference;
import java.util.ArrayDeque;
import java.util.Collections;
import java.util.Deque;
import java.util.HashMap;
import java.util.IdentityHashMap;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.Callable;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ForkJoinPool;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.RunnableFuture;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.function.BiConsumer;
import java.util.function.BiFunction;
import java.util.function.Consumer;
import java.util.function.Function;
import java.util.function.Supplier;

/**
 * Bootstrap-loaded static facade for external async execution boundaries,
 * thread adoption tracking, queue-delay tokens, and callback chain instrumentation.
 * Depends strictly on {@code java.base} only and avoids any static initializer
 * dependency on {@link RewindScheduler}.
 */
public final class RewindAsyncBoundary {

    /**
     * Correlation token passed from async enqueue sites to async task execution sites.
     */
    public static final class AsyncTaskToken {
        public final String taskId;
        public final String chainId;
        public final long readyAtNs;
        public final long delayNs;
        public final boolean rewindManaged;
        public final Object executor;
        public long[] enqueuerHb;
        public final AtomicBoolean entered = new AtomicBoolean(false);
        public final AtomicBoolean countedPending = new AtomicBoolean(false);
        public final AtomicBoolean busyMarked = new AtomicBoolean(false);
        public final CountDownLatch arrivedLatch = new CountDownLatch(1);

        public AsyncTaskToken(
                String taskId,
                String chainId,
                long readyAtNs,
                long delayNs,
                boolean rewindManaged,
                Object executor,
                long[] enqueuerHb
        ) {
            this.taskId = taskId;
            this.chainId = chainId;
            this.readyAtNs = readyAtNs;
            this.delayNs = delayNs;
            this.rewindManaged = rewindManaged;
            this.executor = executor;
            this.enqueuerHb = enqueuerHb;
        }
    }

    private static final class WeakIdentityKey<K> extends WeakReference<K> {
        final int hash;

        WeakIdentityKey(K referent, ReferenceQueue<K> queue) {
            super(referent, queue);
            this.hash = System.identityHashCode(referent);
        }

        @Override
        public int hashCode() {
            return hash;
        }

        @Override
        public boolean equals(Object other) {
            if (this == other) {
                return true;
            }
            if (!(other instanceof WeakIdentityKey<?>)) {
                return false;
            }
            Object a = this.get();
            Object b = ((WeakIdentityKey<?>) other).get();
            return a != null && a == b;
        }
    }

    private static final Set<Thread> IDLE_EXTERNAL_WORKERS =
            Collections.synchronizedSet(Collections.newSetFromMap(new IdentityHashMap<Thread, Boolean>()));

    private static final Object POOL_BUSY_LOCK = new Object();
    private static final ReferenceQueue<Object> POOL_BUSY_QUEUE = new ReferenceQueue<>();
    private static final Map<WeakIdentityKey<Object>, AtomicInteger> POOL_BUSY_COUNTS = new HashMap<>();

    private static final ThreadLocal<AsyncTaskToken> LAST_SUBMIT_TOKEN = new ThreadLocal<>();
    private static final ThreadLocal<Deque<AsyncTaskToken>> ACTIVE_RUN_TOKENS = new ThreadLocal<>();

    private static final Object PAYLOAD_LOCK = new Object();
    private static final ReferenceQueue<Object> PAYLOAD_QUEUE = new ReferenceQueue<>();
    private static final Map<WeakIdentityKey<Object>, AsyncTaskToken> PAYLOAD_TOKENS = new HashMap<>();

    private RewindAsyncBoundary() {
    }

    public static boolean isIdleExternalWorker(Thread t) {
        return t != null && IDLE_EXTERNAL_WORKERS.contains(t);
    }

    static void markExternalWorkerIdle(Thread t) {
        if (t != null) {
            IDLE_EXTERNAL_WORKERS.add(t);
        }
    }

    static void unmarkExternalWorkerIdle(Thread t) {
        if (t != null) {
            IDLE_EXTERNAL_WORKERS.remove(t);
        }
    }

    static void clearIdleExternalWorkers() {
        IDLE_EXTERNAL_WORKERS.clear();
        synchronized (PAYLOAD_LOCK) {
            PAYLOAD_TOKENS.clear();
            expungeStalePayloadsLocked();
        }
        synchronized (POOL_BUSY_LOCK) {
            POOL_BUSY_COUNTS.clear();
            expungeStalePoolsLocked();
        }
        LAST_SUBMIT_TOKEN.remove();
        ACTIVE_RUN_TOKENS.remove();
    }

    public static boolean isRewindManagedExecutor(Object executor) {
        return executor instanceof RewindExecutor
                || executor instanceof RewindThreadPoolExecutor
                || executor instanceof RewindScheduledThreadPoolExecutor
                || executor instanceof RewindForkJoinPool;
    }

    @SuppressWarnings("unchecked")
    private static void expungeStalePoolsLocked() {
        WeakIdentityKey<Object> ref;
        while ((ref = (WeakIdentityKey<Object>) POOL_BUSY_QUEUE.poll()) != null) {
            POOL_BUSY_COUNTS.remove(ref);
        }
    }

    @SuppressWarnings("unchecked")
    private static void expungeStalePayloadsLocked() {
        WeakIdentityKey<Object> ref;
        while ((ref = (WeakIdentityKey<Object>) PAYLOAD_QUEUE.poll()) != null) {
            PAYLOAD_TOKENS.remove(ref);
        }
    }

    private static void incrementPoolBusy(Object executor) {
        if (executor == null) {
            return;
        }
        AtomicInteger counter;
        synchronized (POOL_BUSY_LOCK) {
            expungeStalePoolsLocked();
            WeakIdentityKey<Object> lookup = new WeakIdentityKey<>(executor, null);
            counter = POOL_BUSY_COUNTS.get(lookup);
            if (counter == null) {
                counter = new AtomicInteger(0);
                POOL_BUSY_COUNTS.put(new WeakIdentityKey<>(executor, POOL_BUSY_QUEUE), counter);
            }
        }
        counter.incrementAndGet();
    }

    private static void decrementPoolBusy(Object executor) {
        if (executor == null) {
            return;
        }
        AtomicInteger counter;
        synchronized (POOL_BUSY_LOCK) {
            expungeStalePoolsLocked();
            counter = POOL_BUSY_COUNTS.get(new WeakIdentityKey<>(executor, null));
        }
        if (counter != null) {
            int cur;
            do {
                cur = counter.get();
            } while (cur > 0 && !counter.compareAndSet(cur, cur - 1));
        }
    }

    private static int getPoolBusyCount(Object executor) {
        if (executor == null) {
            return 0;
        }
        AtomicInteger counter;
        synchronized (POOL_BUSY_LOCK) {
            expungeStalePoolsLocked();
            counter = POOL_BUSY_COUNTS.get(new WeakIdentityKey<>(executor, null));
        }
        return counter != null ? Math.max(0, counter.get()) : 0;
    }

    public static void markTokenPoolBusy(AsyncTaskToken token) {
        if (token != null && token.executor != null && token.busyMarked.compareAndSet(false, true)) {
            incrementPoolBusy(token.executor);
        }
    }

    public static void unmarkTokenPoolBusy(AsyncTaskToken token) {
        if (token != null && token.executor != null && token.busyMarked.compareAndSet(true, false)) {
            decrementPoolBusy(token.executor);
        }
    }

    private static void putPayloadToken(Object payload, AsyncTaskToken token) {
        if (payload == null || token == null) {
            return;
        }
        synchronized (PAYLOAD_LOCK) {
            expungeStalePayloadsLocked();
            WeakIdentityKey<Object> lookup = new WeakIdentityKey<>(payload, null);
            if (PAYLOAD_TOKENS.containsKey(lookup)) {
                PAYLOAD_TOKENS.put(lookup, token);
            } else {
                PAYLOAD_TOKENS.put(new WeakIdentityKey<>(payload, PAYLOAD_QUEUE), token);
            }
        }
    }

    private static AsyncTaskToken removePayloadToken(Object payload) {
        if (payload == null) {
            return null;
        }
        synchronized (PAYLOAD_LOCK) {
            expungeStalePayloadsLocked();
            return PAYLOAD_TOKENS.remove(new WeakIdentityKey<>(payload, null));
        }
    }

    private static boolean shouldAwaitExternalDispatch(Object executor, AsyncTaskToken token) {
        if (token == null || token.entered.get() || executor == null) {
            return false;
        }
        int busyWorkersForPool = getPoolBusyCount(executor);
        if (executor instanceof ThreadPoolExecutor) {
            ThreadPoolExecutor tpe = (ThreadPoolExecutor) executor;
            return !tpe.isShutdown() && busyWorkersForPool < tpe.getMaximumPoolSize();
        }
        if (executor instanceof ForkJoinPool) {
            ForkJoinPool fjp = (ForkJoinPool) executor;
            return !fjp.isShutdown() && busyWorkersForPool < fjp.getParallelism();
        }
        return false;
    }

    private static boolean shouldSwallowAdoptedAbort(RewindScheduler capturedSched, boolean wasAdopted) {
        RewindScheduler cur = RewindScheduler.current();
        RewindScheduler ref = cur != null ? cur : capturedSched;
        boolean inactiveOrAborted = cur == null || !RewindScheduler.isActive()
                || (ref != null && ref.isAborted());
        boolean adopted = wasAdopted || (ref != null && ref.isCurrentThreadAdopted());
        return inactiveOrAborted && adopted;
    }

    private static boolean isMockitoMock(Object obj) {
        return RewindHooks.isMockitoMock(obj);
    }

    public static Runnable wrapSubmitRunnable(
            Object executor,
            Runnable task,
            String op,
            String sourceFile,
            int line
    ) {
        if (!RewindScheduler.isActive() || task == null || isMockitoMock(executor)) {
            return task;
        }
        if (task instanceof TrackedRunnable) {
            return task;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return task;
        }
        String loc = RewindLoc.fileLoc(sourceFile, line);
        AsyncTaskToken token = sched.beginAsyncEnqueue(executor, isRewindManagedExecutor(executor), op, loc);
        LAST_SUBMIT_TOKEN.set(token);
        return trackRunnable(task, token, op, loc);
    }

    public static <T> Callable<T> wrapSubmitCallable(
            Object executor,
            Callable<T> task,
            String op,
            String sourceFile,
            int line
    ) {
        if (!RewindScheduler.isActive() || task == null || isMockitoMock(executor)) {
            return task;
        }
        if (task instanceof TrackedCallable<?>) {
            return task;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return task;
        }
        String loc = RewindLoc.fileLoc(sourceFile, line);
        AsyncTaskToken token = sched.beginAsyncEnqueue(executor, isRewindManagedExecutor(executor), op, loc);
        LAST_SUBMIT_TOKEN.set(token);
        return new TrackedCallable<>(task, token, op, loc);
    }

    public static Runnable wrapInternalAsyncTask(
            Object executor,
            Runnable task,
            String op,
            String loc
    ) {
        if (!RewindScheduler.isActive() || task == null || isMockitoMock(executor) || task instanceof TrackedRunnable) {
            return task;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return task;
        }
        String safeLoc = loc != null ? loc : "";
        AsyncTaskToken token = sched.beginAsyncEnqueue(executor, isRewindManagedExecutor(executor), op, safeLoc);
        if (token != null && !token.rewindManaged) {
            sched.recordAsyncEnqueuedPending(token);
        }
        return trackRunnable(task, token, op, safeLoc);
    }

    public static void beforeSubmitPayload(
            Object executor,
            Object payload,
            String op,
            String sourceFile,
            int line
    ) {
        if (!RewindScheduler.isActive()) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return;
        }
        String loc = RewindLoc.fileLoc(sourceFile, line);
        AsyncTaskToken token = sched.beginAsyncEnqueue(executor, isRewindManagedExecutor(executor), op, loc);
        if (payload != null && token != null) {
            putPayloadToken(payload, token);
        }
        LAST_SUBMIT_TOKEN.set(token);
    }

    public static void afterSubmit(Object executor, String op, String sourceFile, int line) {
        AsyncTaskToken token = LAST_SUBMIT_TOKEN.get();
        if (token != null) {
            LAST_SUBMIT_TOKEN.remove();
        }
        if (!RewindScheduler.isActive() || token == null) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || sched.isAborted()) {
            return;
        }
        if (!token.rewindManaged && !token.entered.get()) {
            sched.recordAsyncEnqueuedPending(token);
            if (shouldAwaitExternalDispatch(executor, token)) {
                long cfgBlockMs = sched.getConfig().unmanagedBlockMs;
                long waitMs = Math.max(200L, Math.min(2000L, cfgBlockMs > 0L ? cfgBlockMs : 2000L));
                long deadlineNs = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(waitMs);
                boolean interrupted = false;
                while (!token.entered.get() && RewindScheduler.isActive() && !sched.isAborted()) {
                    long remainingNs = deadlineNs - System.nanoTime();
                    if (remainingNs <= 0L) {
                        break;
                    }
                    long sliceMs = Math.min(50L, Math.max(1L, TimeUnit.NANOSECONDS.toMillis(remainingNs)));
                    RewindScheduler.touchHeartbeat();
                    try {
                        if (token.arrivedLatch.await(sliceMs, TimeUnit.MILLISECONDS)) {
                            break;
                        }
                    } catch (InterruptedException e) {
                        interrupted = true;
                        break;
                    }
                }
                RewindScheduler.touchHeartbeat();
                if (interrupted && !sched.isAborted()) {
                    Thread.currentThread().interrupt();
                }
            }
        }
    }

    public static void onTaskRunEnter(
            Object receiver,
            Object payload,
            String op,
            String sourceFile,
            int line
    ) {
        if (!RewindScheduler.isActive()) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return;
        }
        String loc = RewindLoc.fileLoc(sourceFile, line);
        AsyncTaskToken token = payload != null ? removePayloadToken(payload) : null;
        if (token == null) {
            token = new AsyncTaskToken(
                    "synthetic",
                    "C0",
                    0L,
                    0L,
                    isRewindManagedExecutor(receiver),
                    receiver,
                    null
            );
        }
        sched.enterAsyncTask(token, op, loc);
        markTokenPoolBusy(token);
        Deque<AsyncTaskToken> stack = ACTIVE_RUN_TOKENS.get();
        if (stack == null) {
            stack = new ArrayDeque<>();
            ACTIVE_RUN_TOKENS.set(stack);
        }
        stack.push(token);
    }

    public static void onTaskRunExit(
            Object receiver,
            Object payload,
            String op,
            String sourceFile,
            int line
    ) {
        Deque<AsyncTaskToken> stack = ACTIVE_RUN_TOKENS.get();
        if (stack == null || stack.isEmpty()) {
            return;
        }
        AsyncTaskToken token = stack.pop();
        if (stack.isEmpty()) {
            ACTIVE_RUN_TOKENS.remove();
        }
        unmarkTokenPoolBusy(token);
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive()) {
            sched.exitAsyncTask(token, op, RewindLoc.fileLoc(sourceFile, line));
        }
    }

    public static void onCallbackRegisterPoint(
            Object receiver,
            String op,
            String sourceFile,
            int line
    ) {
        if (!RewindScheduler.isActive() || receiver instanceof RewindCompletableFuture<?>) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return;
        }
        String loc = RewindLoc.fileLoc(sourceFile, line);
        String chainId = sched.nextCfChainId();
        sched.recordAsyncCallbackRegister(op, chainId, loc);
    }

    public static Runnable wrapCallbackRunnable(
            Object receiver,
            Runnable cb,
            String op,
            String sourceFile,
            int line
    ) {
        if (!RewindScheduler.isActive() || cb == null || receiver instanceof RewindCompletableFuture<?>) {
            return cb;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return cb;
        }
        final String loc = RewindLoc.fileLoc(sourceFile, line);
        final String chainId = sched.nextCfChainId();
        sched.recordAsyncCallbackRegister(op, chainId, loc);
        return new Runnable() {
            @Override
            public void run() {
                RewindScheduler s = RewindScheduler.current();
                boolean wasAdopted = s != null && s.isCurrentThreadAdopted();
                boolean entered = false;
                try {
                    if (s != null && RewindScheduler.isActive()) {
                        s.enterAsyncCallback(op, chainId, loc);
                        entered = true;
                        wasAdopted = wasAdopted || s.isCurrentThreadAdopted();
                    }
                    cb.run();
                } catch (RewindAbortError err) {
                    if (shouldSwallowAdoptedAbort(s, wasAdopted)) {
                        return;
                    }
                    throw err;
                } finally {
                    if (entered) {
                        RewindScheduler cur = RewindScheduler.current();
                        RewindScheduler ref = cur != null ? cur : s;
                        if (ref != null && RewindScheduler.isActive()) {
                            ref.exitAsyncCallback(op, chainId, loc);
                        }
                    }
                }
            }
        };
    }

    public static <T> Consumer<T> wrapCallbackConsumer(
            Object receiver,
            Consumer<T> cb,
            String op,
            String sourceFile,
            int line
    ) {
        if (!RewindScheduler.isActive() || cb == null || receiver instanceof RewindCompletableFuture<?>) {
            return cb;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return cb;
        }
        final String loc = RewindLoc.fileLoc(sourceFile, line);
        final String chainId = sched.nextCfChainId();
        sched.recordAsyncCallbackRegister(op, chainId, loc);
        return new Consumer<T>() {
            @Override
            public void accept(T t) {
                RewindScheduler s = RewindScheduler.current();
                boolean wasAdopted = s != null && s.isCurrentThreadAdopted();
                boolean entered = false;
                try {
                    if (s != null && RewindScheduler.isActive()) {
                        s.enterAsyncCallback(op, chainId, loc);
                        entered = true;
                        wasAdopted = wasAdopted || s.isCurrentThreadAdopted();
                    }
                    cb.accept(t);
                } catch (RewindAbortError err) {
                    if (shouldSwallowAdoptedAbort(s, wasAdopted)) {
                        return;
                    }
                    throw err;
                } finally {
                    if (entered) {
                        RewindScheduler cur = RewindScheduler.current();
                        RewindScheduler ref = cur != null ? cur : s;
                        if (ref != null && RewindScheduler.isActive()) {
                            ref.exitAsyncCallback(op, chainId, loc);
                        }
                    }
                }
            }
        };
    }

    public static <T, U> BiConsumer<T, U> wrapCallbackBiConsumer(
            Object receiver,
            BiConsumer<T, U> cb,
            String op,
            String sourceFile,
            int line
    ) {
        if (!RewindScheduler.isActive() || cb == null || receiver instanceof RewindCompletableFuture<?>) {
            return cb;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return cb;
        }
        final String loc = RewindLoc.fileLoc(sourceFile, line);
        final String chainId = sched.nextCfChainId();
        sched.recordAsyncCallbackRegister(op, chainId, loc);
        return new BiConsumer<T, U>() {
            @Override
            public void accept(T t, U u) {
                RewindScheduler s = RewindScheduler.current();
                boolean wasAdopted = s != null && s.isCurrentThreadAdopted();
                boolean entered = false;
                try {
                    if (s != null && RewindScheduler.isActive()) {
                        s.enterAsyncCallback(op, chainId, loc);
                        entered = true;
                        wasAdopted = wasAdopted || s.isCurrentThreadAdopted();
                    }
                    cb.accept(t, u);
                } catch (RewindAbortError err) {
                    if (shouldSwallowAdoptedAbort(s, wasAdopted)) {
                        return;
                    }
                    throw err;
                } finally {
                    if (entered) {
                        RewindScheduler cur = RewindScheduler.current();
                        RewindScheduler ref = cur != null ? cur : s;
                        if (ref != null && RewindScheduler.isActive()) {
                            ref.exitAsyncCallback(op, chainId, loc);
                        }
                    }
                }
            }
        };
    }

    public static <T, R> Function<T, R> wrapCallbackFunction(
            Object receiver,
            Function<T, R> cb,
            String op,
            String sourceFile,
            int line
    ) {
        if (!RewindScheduler.isActive() || cb == null || receiver instanceof RewindCompletableFuture<?>) {
            return cb;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return cb;
        }
        final String loc = RewindLoc.fileLoc(sourceFile, line);
        final String chainId = sched.nextCfChainId();
        sched.recordAsyncCallbackRegister(op, chainId, loc);
        return new Function<T, R>() {
            @Override
            public R apply(T t) {
                RewindScheduler s = RewindScheduler.current();
                boolean wasAdopted = s != null && s.isCurrentThreadAdopted();
                boolean entered = false;
                try {
                    if (s != null && RewindScheduler.isActive()) {
                        s.enterAsyncCallback(op, chainId, loc);
                        entered = true;
                        wasAdopted = wasAdopted || s.isCurrentThreadAdopted();
                    }
                    return cb.apply(t);
                } catch (RewindAbortError err) {
                    if (shouldSwallowAdoptedAbort(s, wasAdopted)) {
                        return null;
                    }
                    throw err;
                } finally {
                    if (entered) {
                        RewindScheduler cur = RewindScheduler.current();
                        RewindScheduler ref = cur != null ? cur : s;
                        if (ref != null && RewindScheduler.isActive()) {
                            ref.exitAsyncCallback(op, chainId, loc);
                        }
                    }
                }
            }
        };
    }

    public static <T, U, R> BiFunction<T, U, R> wrapCallbackBiFunction(
            Object receiver,
            BiFunction<T, U, R> cb,
            String op,
            String sourceFile,
            int line
    ) {
        if (!RewindScheduler.isActive() || cb == null || receiver instanceof RewindCompletableFuture<?>) {
            return cb;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return cb;
        }
        final String loc = RewindLoc.fileLoc(sourceFile, line);
        final String chainId = sched.nextCfChainId();
        sched.recordAsyncCallbackRegister(op, chainId, loc);
        return new BiFunction<T, U, R>() {
            @Override
            public R apply(T t, U u) {
                RewindScheduler s = RewindScheduler.current();
                boolean wasAdopted = s != null && s.isCurrentThreadAdopted();
                boolean entered = false;
                try {
                    if (s != null && RewindScheduler.isActive()) {
                        s.enterAsyncCallback(op, chainId, loc);
                        entered = true;
                        wasAdopted = wasAdopted || s.isCurrentThreadAdopted();
                    }
                    return cb.apply(t, u);
                } catch (RewindAbortError err) {
                    if (shouldSwallowAdoptedAbort(s, wasAdopted)) {
                        return null;
                    }
                    throw err;
                } finally {
                    if (entered) {
                        RewindScheduler cur = RewindScheduler.current();
                        RewindScheduler ref = cur != null ? cur : s;
                        if (ref != null && RewindScheduler.isActive()) {
                            ref.exitAsyncCallback(op, chainId, loc);
                        }
                    }
                }
            }
        };
    }

    public static <T> Supplier<T> wrapCallbackSupplier(
            Object receiver,
            Supplier<T> cb,
            String op,
            String sourceFile,
            int line
    ) {
        if (!RewindScheduler.isActive() || cb == null || receiver instanceof RewindCompletableFuture<?>) {
            return cb;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return cb;
        }
        final String loc = RewindLoc.fileLoc(sourceFile, line);
        final String chainId = sched.nextCfChainId();
        sched.recordAsyncCallbackRegister(op, chainId, loc);
        return new Supplier<T>() {
            @Override
            public T get() {
                RewindScheduler s = RewindScheduler.current();
                boolean wasAdopted = s != null && s.isCurrentThreadAdopted();
                boolean entered = false;
                try {
                    if (s != null && RewindScheduler.isActive()) {
                        s.enterAsyncCallback(op, chainId, loc);
                        entered = true;
                        wasAdopted = wasAdopted || s.isCurrentThreadAdopted();
                    }
                    return cb.get();
                } catch (RewindAbortError err) {
                    if (shouldSwallowAdoptedAbort(s, wasAdopted)) {
                        return null;
                    }
                    throw err;
                } finally {
                    if (entered) {
                        RewindScheduler cur = RewindScheduler.current();
                        RewindScheduler ref = cur != null ? cur : s;
                        if (ref != null && RewindScheduler.isActive()) {
                            ref.exitAsyncCallback(op, chainId, loc);
                        }
                    }
                }
            }
        };
    }

    private static Runnable trackRunnable(Runnable task, AsyncTaskToken token, String op, String loc) {
        if (task instanceof RunnableFuture<?>) {
            RunnableFuture<?> future = (RunnableFuture<?>) task;
            if (task instanceof Comparable<?>) return new TrackedComparableFuture<>(future, token, op, loc);
            return new TrackedRunnableFuture<>(future, token, op, loc);
        }
        if (task instanceof Comparable<?>) return new TrackedComparableRunnable(task, token, op, loc);
        return new TrackedRunnable(task, token, op, loc);
    }

    private static class TrackedRunnable implements Runnable {
        Runnable unwrap() {
            return delegate;
        }

        static Object unwrapOther(Object other) {
            return other instanceof TrackedRunnable ? ((TrackedRunnable) other).unwrap() : other;
        }

        @Override public boolean equals(Object other) { return delegate.equals(unwrapOther(other)); }
        @Override public int hashCode() { return delegate.hashCode(); }

        @SuppressWarnings("unchecked")
        final int compareDelegate(Object other) {
            return ((Comparable<Object>) delegate).compareTo(unwrapOther(other));
        }

        private final Runnable delegate;
        private final AsyncTaskToken token;
        private final String op;
        private final String loc;

        TrackedRunnable(Runnable delegate, AsyncTaskToken token, String op, String loc) {
            this.delegate = delegate;
            this.token = token;
            this.op = op;
            this.loc = loc;
        }

        @Override
        public void run() {
            RewindScheduler sched = RewindScheduler.current();
            if (sched == null || !RewindScheduler.isActive()) {
                delegate.run();
                return;
            }
            boolean wasAdopted = sched.isCurrentThreadAdopted();
            try {
                sched.enterAsyncTask(token, op, loc);
                markTokenPoolBusy(token);
                wasAdopted = wasAdopted || sched.isCurrentThreadAdopted();
                delegate.run();
                if (delegate instanceof RunnableFuture<?>) {
                    RunnableFuture<?> future = (RunnableFuture<?>) delegate;
                    if (future.isDone() && !future.isCancelled()) RewindHooks.recordFutureCompletionHb(future);
                }
            } catch (RewindAbortError err) {
                if (shouldSwallowAdoptedAbort(sched, wasAdopted)) {
                    return;
                }
                throw err;
            } finally {
                unmarkTokenPoolBusy(token);
                sched.exitAsyncTask(token, op, loc);
            }
        }
    }

    @SuppressWarnings("ComparableType")
    private static final class TrackedComparableRunnable extends TrackedRunnable implements Comparable<Object> {
        TrackedComparableRunnable(Runnable task, AsyncTaskToken token, String op, String loc) {
            super(task, token, op, loc);
        }

        @Override public int compareTo(Object other) { return compareDelegate(other); }
    }

    private static class TrackedRunnableFuture<V> extends TrackedRunnable implements RunnableFuture<V> {
        private final RunnableFuture<V> future;

        TrackedRunnableFuture(RunnableFuture<V> task, AsyncTaskToken token, String op, String loc) {
            super(task, token, op, loc);
            future = task;
        }

        @Override public boolean cancel(boolean interrupt) { return future.cancel(interrupt); }
        @Override public boolean isCancelled() { return future.isCancelled(); }
        @Override public boolean isDone() { return future.isDone(); }
        @Override public V get() throws InterruptedException, ExecutionException {
            return RewindHooks.futureGet(future);
        }
        @Override public V get(long timeout, TimeUnit unit)
                throws InterruptedException, ExecutionException, TimeoutException {
            return RewindHooks.futureGet(future, timeout, unit);
        }
    }

    @SuppressWarnings("ComparableType")
    private static final class TrackedComparableFuture<V> extends TrackedRunnableFuture<V>
            implements Comparable<Object> {
        TrackedComparableFuture(RunnableFuture<V> task, AsyncTaskToken token, String op, String loc) {
            super(task, token, op, loc);
        }

        @Override public int compareTo(Object other) { return compareDelegate(other); }
    }

    private static final class TrackedCallable<T> implements Callable<T> {
        @Override public boolean equals(Object other) {
            return delegate.equals(other instanceof TrackedCallable<?>
                    ? ((TrackedCallable<?>) other).delegate : other);
        }

        @Override public int hashCode() { return delegate.hashCode(); }

        private final Callable<T> delegate;
        private final AsyncTaskToken token;
        private final String op;
        private final String loc;

        TrackedCallable(Callable<T> delegate, AsyncTaskToken token, String op, String loc) {
            this.delegate = delegate;
            this.token = token;
            this.op = op;
            this.loc = loc;
        }

        @Override
        public T call() throws Exception {
            RewindScheduler sched = RewindScheduler.current();
            if (sched == null || !RewindScheduler.isActive()) {
                return delegate.call();
            }
            boolean wasAdopted = sched.isCurrentThreadAdopted();
            try {
                sched.enterAsyncTask(token, op, loc);
                markTokenPoolBusy(token);
                wasAdopted = wasAdopted || sched.isCurrentThreadAdopted();
                return delegate.call();
            } catch (RewindAbortError err) {
                if (shouldSwallowAdoptedAbort(sched, wasAdopted)) {
                    return null;
                }
                throw err;
            } finally {
                unmarkTokenPoolBusy(token);
                sched.exitAsyncTask(token, op, loc);
            }
        }
    }
}
