package dev.rewind.rt;

import java.lang.annotation.Annotation;
import java.lang.reflect.Method;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Deque;
import java.util.HashSet;
import java.util.List;
import java.util.Set;
import java.util.concurrent.Executor;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.atomic.AtomicReference;

/**
 * Runtime support for JDK 21-25 virtual thread detection, carrier-pinning findings,
 * deterministic virtual-thread scheduling, Kotlin coroutine dispatch/GlobalScope checks,
 * Unsafe park/unpark tracking, and Spring @Transactional uncommitted-async-read detection.
 *
 * <p>Strictly Java 8 compatible with {@code java.base}-only imports for bootstrap classloader
 * safety; JDK 21+, Kotlin, and Spring/Jakarta types are inspected reflectively.
 */
public final class RewindVirtualThreadSupport {

    private static final int MAX_FINDINGS = 1024;
    private static final long VT_SCHEDULER_SEED_SALT = 0x5654485245414453L;

    private static final Method THREAD_IS_VIRTUAL;

    static {
        Method m = null;
        try {
            m = Thread.class.getMethod("isVirtual");
        } catch (Throwable ignored) {
            // Thread.isVirtual() is unavailable before JDK 21.
            m = null;
        }
        THREAD_IS_VIRTUAL = m;
    }

    private static final ThreadLocal<Boolean> SIMULATED_VIRTUAL = new ThreadLocal<Boolean>();

    private static final Object CARRIER_LOCK = new Object();
    private static final List<CarrierPinningFinding> CARRIER_PINNING_FINDINGS =
            new ArrayList<CarrierPinningFinding>();

    private static final AtomicReference<DeterministicVirtualThreadScheduler> CURRENT_SCHEDULER =
            new AtomicReference<DeterministicVirtualThreadScheduler>();

    private static final Object COROUTINE_LOCK = new Object();
    private static final List<GlobalScopeLeakFinding> GLOBAL_SCOPE_LEAK_FINDINGS =
            new ArrayList<GlobalScopeLeakFinding>();
    private static final AtomicLong COROUTINE_INTERCEPTS = new AtomicLong(0L);

    private static final AtomicLong UNSAFE_PARK_COUNT = new AtomicLong(0L);
    private static final AtomicLong UNSAFE_UNPARK_COUNT = new AtomicLong(0L);

    private static final AtomicLong TX_SEQ = new AtomicLong(0L);
    private static final ThreadLocal<Deque<TxContext>> TX_STACK =
            new ThreadLocal<Deque<TxContext>>();
    private static final Object TX_FINDINGS_LOCK = new Object();
    private static final List<UncommittedAsyncReadFinding> UNCOMMITTED_ASYNC_READ_FINDINGS =
            new ArrayList<UncommittedAsyncReadFinding>();

    private RewindVirtualThreadSupport() {
    }

    // -------------------------------------------------------------------------
    // 1. Virtual Thread Detection & Carrier-Pinning Support
    // -------------------------------------------------------------------------

    /**
     * Returns {@code true} when running on a JDK where {@code Thread.isVirtual()} exists.
     */
    public static boolean isVirtualThreadsSupported() {
        return THREAD_IS_VIRTUAL != null;
    }

    /**
     * Returns {@code true} if {@code t} is a real, simulated, or Rewind-flagged virtual thread.
     */
    public static boolean isVirtualThread(Thread t) {
        if (t == null) {
            return false;
        }
        if (t == Thread.currentThread() && Boolean.TRUE.equals(SIMULATED_VIRTUAL.get())) {
            return true;
        }
        if (t instanceof RewindThread && ((RewindThread) t).isVirtualFlag()) {
            return true;
        }
        if (THREAD_IS_VIRTUAL != null) {
            try {
                Object result = THREAD_IS_VIRTUAL.invoke(t);
                if (result instanceof Boolean) {
                    return ((Boolean) result).booleanValue();
                }
            } catch (Throwable ignored) {
                // Fall back to class-name heuristic below.
            }
        }
        return t.getClass().getName().contains("VirtualThread");
    }

    /**
     * Enables or clears simulated virtual-thread mode on the current thread for tests.
     */
    public static void setSimulatedVirtualThreadForTest(boolean simulated) {
        if (simulated) {
            SIMULATED_VIRTUAL.set(Boolean.TRUE);
        } else {
            SIMULATED_VIRTUAL.remove();
        }
    }

    /**
     * Recorded virtual-thread carrier-pinning event.
     */
    public static final class CarrierPinningFinding {
        public final long threadId;
        public final String threadName;
        public final String monitorClass;
        public final String reason;
        public final String location;

        public CarrierPinningFinding(
                long threadId,
                String threadName,
                String monitorClass,
                String reason,
                String location) {
            this.threadId = threadId;
            this.threadName = threadName;
            this.monitorClass = monitorClass;
            this.reason = reason;
            this.location = location;
        }
    }

    /**
     * Records a synchronized-monitor carrier-pinning finding if the current thread is virtual.
     */
    public static boolean recordCarrierPinning(Object monitor, String location) {
        Thread cur = Thread.currentThread();
        if (!isVirtualThread(cur)) {
            return false;
        }
        String monitorClass = monitor != null ? monitor.getClass().getName() : "null";
        String threadName = cur.getName() != null ? cur.getName() : "";
        String loc = location != null ? location : "";
        CarrierPinningFinding finding = new CarrierPinningFinding(
                cur.getId(),
                threadName,
                monitorClass,
                "synchronized_monitor",
                loc);
        synchronized (CARRIER_LOCK) {
            if (CARRIER_PINNING_FINDINGS.size() < MAX_FINDINGS) {
                CARRIER_PINNING_FINDINGS.add(finding);
            }
        }
        if (RewindCapsuleV2Recorder.isEnabled()) {
            RewindCapsuleV2Recorder.recordSync(
                    RewindCapsuleV2Recorder.SyncOpKind.LOCK,
                    System.identityHashCode(monitor),
                    location != null ? location.hashCode() : 0);
        }
        return true;
    }

    /**
     * Records a JNI-monitor carrier-pinning finding if the current thread is virtual.
     */
    public static boolean recordJniCarrierPinning(String nativeSymbol, String location) {
        Thread cur = Thread.currentThread();
        if (!isVirtualThread(cur)) {
            return false;
        }
        String monitorClass = nativeSymbol != null ? nativeSymbol : "jni";
        String threadName = cur.getName() != null ? cur.getName() : "";
        String loc = location != null ? location : "";
        CarrierPinningFinding finding = new CarrierPinningFinding(
                cur.getId(),
                threadName,
                monitorClass,
                "jni_monitor",
                loc);
        synchronized (CARRIER_LOCK) {
            if (CARRIER_PINNING_FINDINGS.size() < MAX_FINDINGS) {
                CARRIER_PINNING_FINDINGS.add(finding);
            }
        }
        return true;
    }

    /**
     * Returns an immutable snapshot of recorded carrier-pinning findings.
     */
    public static List<CarrierPinningFinding> getCarrierPinningFindings() {
        synchronized (CARRIER_LOCK) {
            return Collections.unmodifiableList(
                    new ArrayList<CarrierPinningFinding>(CARRIER_PINNING_FINDINGS));
        }
    }

    /**
     * Deterministic {@link Executor} scheduling queued tasks via {@link SplitMix64}.
     */
    public static final class DeterministicVirtualThreadScheduler implements Executor {
        private final SplitMix64 rng;
        private final AtomicLong nextTaskId = new AtomicLong(0L);
        private final Object lock = new Object();
        private final List<ScheduledTask> pending = new ArrayList<ScheduledTask>();
        private final List<Long> executedTaskIds = new ArrayList<Long>();

        public DeterministicVirtualThreadScheduler(long seed) {
            this.rng = new SplitMix64(seed ^ VT_SCHEDULER_SEED_SALT);
        }

        @Override
        public void execute(Runnable command) {
            if (command == null) {
                return;
            }
            long taskId = nextTaskId.incrementAndGet();
            synchronized (lock) {
                pending.add(new ScheduledTask(taskId, command));
            }
        }

        public int pendingCount() {
            synchronized (lock) {
                return pending.size();
            }
        }

        public boolean stepOne() {
            ScheduledTask task;
            synchronized (lock) {
                int size = pending.size();
                if (size == 0) {
                    return false;
                }
                int idx = rng.nextIntBound(size);
                task = pending.remove(idx);
            }
            Boolean prevSim = SIMULATED_VIRTUAL.get();
            boolean alreadyVirtual = isVirtualThread(Thread.currentThread());
            if (!alreadyVirtual) {
                SIMULATED_VIRTUAL.set(Boolean.TRUE);
            }
            try {
                task.command.run();
            } finally {
                if (!alreadyVirtual) {
                    if (prevSim != null) {
                        SIMULATED_VIRTUAL.set(prevSim);
                    } else {
                        SIMULATED_VIRTUAL.remove();
                    }
                }
                synchronized (lock) {
                    executedTaskIds.add(Long.valueOf(task.taskId));
                }
            }
            return true;
        }

        public int drainAll() {
            int count = 0;
            while (stepOne()) {
                count++;
            }
            return count;
        }

        public List<Long> getExecutedTaskIds() {
            synchronized (lock) {
                return Collections.unmodifiableList(new ArrayList<Long>(executedTaskIds));
            }
        }

        private static final class ScheduledTask {
            final long taskId;
            final Runnable command;

            ScheduledTask(long taskId, Runnable command) {
                this.taskId = taskId;
                this.command = command;
            }
        }
    }

    public static DeterministicVirtualThreadScheduler installDeterministicScheduler(long seed) {
        DeterministicVirtualThreadScheduler scheduler =
                new DeterministicVirtualThreadScheduler(seed);
        CURRENT_SCHEDULER.set(scheduler);
        return scheduler;
    }

    public static DeterministicVirtualThreadScheduler currentDeterministicScheduler() {
        return CURRENT_SCHEDULER.get();
    }

    public static void clearDeterministicScheduler() {
        CURRENT_SCHEDULER.set(null);
    }

    // -------------------------------------------------------------------------
    // 2. Kotlin Coroutines ContinuationInterceptor & GlobalScope Leak Detector
    // -------------------------------------------------------------------------

    /**
     * Recorded Kotlin {@code GlobalScope} coroutine launch finding.
     */
    public static final class GlobalScopeLeakFinding {
        public final String scopeClass;
        public final String builderName;
        public final String location;

        public GlobalScopeLeakFinding(String scopeClass, String builderName, String location) {
            this.scopeClass = scopeClass;
            this.builderName = builderName;
            this.location = location;
        }
    }

    /**
     * Reflectively checks whether {@code obj} implements/extends Kotlin's
     * {@code ContinuationInterceptor} or {@code CoroutineDispatcher}.
     */
    public static boolean isContinuationInterceptor(Object obj) {
        if (obj == null) {
            return false;
        }
        Deque<Class<?>> queue = new ArrayDeque<Class<?>>();
        Set<Class<?>> visited = new HashSet<Class<?>>();
        queue.add(obj.getClass());
        while (!queue.isEmpty()) {
            Class<?> c = queue.poll();
            if (c == null || !visited.add(c)) {
                continue;
            }
            String name = c.getName();
            if ("kotlin.coroutines.ContinuationInterceptor".equals(name)
                    || "kotlinx.coroutines.CoroutineDispatcher".equals(name)
                    || "kotlinx.coroutines.ContinuationInterceptor".equals(name)) {
                return true;
            }
            Class<?> sup = c.getSuperclass();
            if (sup != null && !visited.contains(sup)) {
                queue.add(sup);
            }
            Class<?>[] ifaces = c.getInterfaces();
            for (int i = 0; i < ifaces.length; i++) {
                Class<?> iface = ifaces[i];
                if (iface != null && !visited.contains(iface)) {
                    queue.add(iface);
                }
            }
        }
        return false;
    }

    /**
     * Intercepts a dispatched coroutine {@link Runnable}, incrementing dispatch counters
     * and emitting {@code TASK_SUBMIT}/{@code TASK_RUN} capsule events when enabled.
     */
    public static Runnable interceptCoroutineTask(
            Object interceptor,
            final Runnable task,
            String dispatcherName,
            String location) {
        if (task == null) {
            return null;
        }
        COROUTINE_INTERCEPTS.incrementAndGet();
        final long resourceId = System.identityHashCode(task);
        final int siteId = location != null ? location.hashCode() : 0;
        if (RewindCapsuleV2Recorder.isEnabled()) {
            RewindCapsuleV2Recorder.recordSync(
                    RewindCapsuleV2Recorder.SyncOpKind.TASK_SUBMIT,
                    resourceId,
                    siteId);
        }
        return new Runnable() {
            @Override
            public void run() {
                if (RewindCapsuleV2Recorder.isEnabled()) {
                    RewindCapsuleV2Recorder.recordSync(
                            RewindCapsuleV2Recorder.SyncOpKind.TASK_RUN,
                            resourceId,
                            siteId);
                }
                task.run();
            }
        };
    }

    /**
     * Detects coroutine launches on {@code GlobalScope} without compile-time Kotlin dependencies.
     */
    public static boolean onCoroutineLaunch(Object scope, String builderName, String location) {
        if (scope == null) {
            return false;
        }
        String scopeClassName = null;
        if (scope instanceof String) {
            String s = (String) scope;
            if ("GlobalScope".equals(s) || s.endsWith(".GlobalScope")) {
                scopeClassName = s;
            }
        } else {
            Class<?> cls = scope.getClass();
            String fullName = cls.getName();
            if ("kotlinx.coroutines.GlobalScope".equals(fullName)
                    || "GlobalScope".equals(cls.getSimpleName())) {
                scopeClassName = fullName;
            }
        }
        if (scopeClassName == null) {
            return false;
        }
        GlobalScopeLeakFinding finding = new GlobalScopeLeakFinding(
                scopeClassName,
                builderName != null ? builderName : "launch",
                location != null ? location : "");
        synchronized (COROUTINE_LOCK) {
            if (GLOBAL_SCOPE_LEAK_FINDINGS.size() < MAX_FINDINGS) {
                GLOBAL_SCOPE_LEAK_FINDINGS.add(finding);
            }
        }
        return true;
    }

    public static List<GlobalScopeLeakFinding> getGlobalScopeLeakFindings() {
        synchronized (COROUTINE_LOCK) {
            return Collections.unmodifiableList(
                    new ArrayList<GlobalScopeLeakFinding>(GLOBAL_SCOPE_LEAK_FINDINGS));
        }
    }

    public static long getCoroutineInterceptCount() {
        return COROUTINE_INTERCEPTS.get();
    }

    // -------------------------------------------------------------------------
    // 3. Unsafe.park / Unsafe.unpark Custom AQS Support Hook
    // -------------------------------------------------------------------------

    public static void onUnsafePark(boolean isAbsolute, long time, String location) {
        UNSAFE_PARK_COUNT.incrementAndGet();
        if (RewindCapsuleV2Recorder.isEnabled()) {
            RewindCapsuleV2Recorder.recordSync(
                    RewindCapsuleV2Recorder.SyncOpKind.PARK,
                    Thread.currentThread().getId(),
                    location != null ? location.hashCode() : 0);
        }
    }

    public static void onUnsafeUnpark(Object thread, String location) {
        UNSAFE_UNPARK_COUNT.incrementAndGet();
        if (RewindCapsuleV2Recorder.isEnabled()) {
            long resourceId = thread instanceof Thread
                    ? ((Thread) thread).getId()
                    : System.identityHashCode(thread);
            RewindCapsuleV2Recorder.recordSync(
                    RewindCapsuleV2Recorder.SyncOpKind.UNPARK,
                    resourceId,
                    location != null ? location.hashCode() : 0);
        }
    }

    public static long getUnsafeParkCount() {
        return UNSAFE_PARK_COUNT.get();
    }

    public static long getUnsafeUnparkCount() {
        return UNSAFE_UNPARK_COUNT.get();
    }

    // -------------------------------------------------------------------------
    // 4. Spring @Transactional Uncommitted-Async-Read Detector
    // -------------------------------------------------------------------------

    private static final class TxContext {
        final long txId;
        final String txName;
        final long submitThreadId;
        volatile boolean committed;

        TxContext(long txId, String txName, long submitThreadId) {
            this.txId = txId;
            this.txName = txName != null ? txName : "";
            this.submitThreadId = submitThreadId;
        }
    }

    /**
     * Async-handoff token referencing the live {@link TxContext} commit status.
     */
    public static final class TxToken {
        public final long txId;
        public final long submitThreadId;
        public final String txName;
        public final String resource;
        public final String submitLocation;
        private final TxContext context;

        private TxToken(TxContext context, String resource, String submitLocation) {
            this.context = context;
            this.txId = context.txId;
            this.submitThreadId = context.submitThreadId;
            this.txName = context.txName;
            this.resource = resource != null ? resource : "";
            this.submitLocation = submitLocation != null ? submitLocation : "";
        }

        public boolean isCommitted() {
            return context.committed;
        }
    }

    /**
     * Finding recorded when an async worker reads a resource before the originating
     * transaction commits.
     */
    public static final class UncommittedAsyncReadFinding {
        public final long txId;
        public final long submitThreadId;
        public final long readThreadId;
        public final String txName;
        public final String resource;
        public final String submitLocation;
        public final String readLocation;

        public UncommittedAsyncReadFinding(
                long txId,
                long submitThreadId,
                long readThreadId,
                String txName,
                String resource,
                String submitLocation,
                String readLocation) {
            this.txId = txId;
            this.submitThreadId = submitThreadId;
            this.readThreadId = readThreadId;
            this.txName = txName;
            this.resource = resource;
            this.submitLocation = submitLocation;
            this.readLocation = readLocation;
        }
    }

    /**
     * Reflectively detects Spring, {@code javax.transaction}, or {@code jakarta.transaction}
     * {@code @Transactional} annotations on {@code method} or {@code clazz}.
     */
    public static boolean hasTransactionalAnnotation(Class<?> clazz, Method method) {
        if (method != null && hasTransactional(method.getAnnotations())) {
            return true;
        }
        if (clazz != null && hasTransactional(clazz.getAnnotations())) {
            return true;
        }
        return false;
    }

    private static boolean hasTransactional(Annotation[] annotations) {
        if (annotations == null) {
            return false;
        }
        for (int i = 0; i < annotations.length; i++) {
            Annotation ann = annotations[i];
            if (ann != null) {
                String name = ann.annotationType().getName();
                if ("org.springframework.transaction.annotation.Transactional".equals(name)
                        || "javax.transaction.Transactional".equals(name)
                        || "jakarta.transaction.Transactional".equals(name)) {
                    return true;
                }
            }
        }
        return false;
    }

    public static void onTransactionalBoundaryEnter(String txName, String location) {
        Deque<TxContext> stack = TX_STACK.get();
        if (stack == null) {
            stack = new ArrayDeque<TxContext>();
            TX_STACK.set(stack);
        }
        stack.push(new TxContext(
                TX_SEQ.incrementAndGet(),
                txName,
                Thread.currentThread().getId()));
    }

    public static void onTransactionalBoundaryExit(
            String txName,
            boolean committed,
            String location) {
        Deque<TxContext> stack = TX_STACK.get();
        if (stack != null && !stack.isEmpty()) {
            TxContext ctx = stack.pop();
            ctx.committed = committed;
            if (stack.isEmpty()) {
                TX_STACK.remove();
            }
        }
    }

    public static boolean isInsideUncommittedTransaction() {
        Deque<TxContext> stack = TX_STACK.get();
        if (stack == null || stack.isEmpty()) {
            return false;
        }
        TxContext top = stack.peek();
        return top != null && !top.committed;
    }

    public static TxToken captureTxTokenForAsyncHandoff(String resource, String submitLocation) {
        Deque<TxContext> stack = TX_STACK.get();
        if (stack == null || stack.isEmpty()) {
            return null;
        }
        TxContext top = stack.peek();
        if (top == null || top.committed) {
            return null;
        }
        return new TxToken(top, resource, submitLocation);
    }

    public static boolean onAsyncWorkerRead(TxToken token, String readLocation) {
        if (token == null || token.isCommitted()) {
            return false;
        }
        UncommittedAsyncReadFinding finding = new UncommittedAsyncReadFinding(
                token.txId,
                token.submitThreadId,
                Thread.currentThread().getId(),
                token.txName,
                token.resource,
                token.submitLocation,
                readLocation != null ? readLocation : "");
        synchronized (TX_FINDINGS_LOCK) {
            if (UNCOMMITTED_ASYNC_READ_FINDINGS.size() < MAX_FINDINGS) {
                UNCOMMITTED_ASYNC_READ_FINDINGS.add(finding);
            }
        }
        return true;
    }

    public static List<UncommittedAsyncReadFinding> getUncommittedAsyncReadFindings() {
        synchronized (TX_FINDINGS_LOCK) {
            return Collections.unmodifiableList(
                    new ArrayList<UncommittedAsyncReadFinding>(UNCOMMITTED_ASYNC_READ_FINDINGS));
        }
    }

    // -------------------------------------------------------------------------
    // 5. Cleanup
    // -------------------------------------------------------------------------

    /**
     * Clears all findings, counters, thread-local state, and the installed scheduler.
     */
    public static void resetForTest() {
        synchronized (CARRIER_LOCK) {
            CARRIER_PINNING_FINDINGS.clear();
        }
        synchronized (COROUTINE_LOCK) {
            GLOBAL_SCOPE_LEAK_FINDINGS.clear();
        }
        synchronized (TX_FINDINGS_LOCK) {
            UNCOMMITTED_ASYNC_READ_FINDINGS.clear();
        }
        COROUTINE_INTERCEPTS.set(0L);
        UNSAFE_PARK_COUNT.set(0L);
        UNSAFE_UNPARK_COUNT.set(0L);
        TX_SEQ.set(0L);
        SIMULATED_VIRTUAL.remove();
        TX_STACK.remove();
        CURRENT_SCHEDULER.set(null);
    }
}
