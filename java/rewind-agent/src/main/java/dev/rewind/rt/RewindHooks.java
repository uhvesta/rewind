package dev.rewind.rt;

import java.io.BufferedReader;
import java.io.BufferedWriter;
import java.io.File;
import java.io.FileFilter;
import java.io.FilenameFilter;
import java.io.FilterInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.lang.ref.Cleaner;
import java.lang.ref.Reference;
import java.lang.ref.ReferenceQueue;
import java.lang.ref.WeakReference;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.ProtocolFamily;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.SocketAddress;
import java.nio.ByteBuffer;
import java.nio.channels.DatagramChannel;
import java.nio.channels.FileChannel;
import java.nio.channels.SeekableByteChannel;
import java.nio.channels.SelectionKey;
import java.nio.channels.Selector;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.nio.charset.Charset;
import java.nio.file.CopyOption;
import java.nio.file.DirectoryStream;
import java.nio.file.Files;
import java.nio.file.InvalidPathException;
import java.nio.file.OpenOption;
import java.nio.file.Path;
import java.nio.file.StandardOpenOption;
import java.nio.file.attribute.FileAttribute;
import java.security.SecureRandom;
import java.time.Clock;
import java.time.Instant;
import java.time.LocalDate;
import java.time.LocalDateTime;
import java.time.OffsetDateTime;
import java.time.ZoneId;
import java.time.ZoneOffset;
import java.time.ZonedDateTime;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Calendar;
import java.util.Collections;
import java.util.Comparator;
import java.util.Date;
import java.util.HashMap;
import java.util.IdentityHashMap;
import java.util.Iterator;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Objects;
import java.util.Random;
import java.util.Set;
import java.util.TimeZone;
import java.util.UUID;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Executor;
import java.util.concurrent.ExecutorCompletionService;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Flow;
import java.util.concurrent.ForkJoinPool;
import java.util.concurrent.ForkJoinTask;
import java.util.concurrent.Future;
import java.util.concurrent.Phaser;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.SubmissionPublisher;
import java.util.concurrent.ThreadFactory;
import java.util.concurrent.ThreadLocalRandom;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.locks.Condition;
import java.util.concurrent.locks.LockSupport;
import java.util.concurrent.locks.ReentrantLock;
import java.util.function.Consumer;
import java.util.function.Supplier;
import java.util.stream.Collectors;
import java.util.stream.Stream;

/**
 * Static hook methods called by ASM-instrumented user/test bytecode.
 * Bootstrap-loaded (java.base dependencies only).
 */
public final class RewindHooks {
    public static volatile boolean STALE_READS_ACTIVE = false;

    private RewindHooks() {}

    private static final class FallbackMonitor {
        final ReentrantLock lock = new ReentrantLock();
        final Condition cond = lock.newCondition();
    }

    private static final class WeakIdentityKey extends WeakReference<Object> {
        private final int hash;

        WeakIdentityKey(Object referent, ReferenceQueue<Object> queue) {
            super(referent, queue);
            this.hash = System.identityHashCode(referent);
        }

        @Override
        public int hashCode() {
            return hash;
        }

        @Override
        public boolean equals(Object other) {
            if (this == other) return true;
            if (!(other instanceof WeakIdentityKey)) return false;
            Object a = this.get();
            Object b = ((WeakIdentityKey) other).get();
            return a != null && a == b;
        }
    }

    private static final Object FALLBACK_LOCK = new Object();
    private static final ReferenceQueue<Object> FALLBACK_QUEUE = new ReferenceQueue<>();
    private static final Map<WeakIdentityKey, FallbackMonitor> FALLBACK_MONITORS = new HashMap<>();
    private static final ThreadLocal<Integer> SESSION_MONITOR_DEPTH = ThreadLocal.withInitial(() -> 0);

    private static final Object SELECTOR_LOCK = new Object();
    private static final ReferenceQueue<Object> SELECTOR_QUEUE = new ReferenceQueue<>();
    private static final Map<WeakIdentityKey, AtomicBoolean> SELECTOR_WAKEUPS = new HashMap<>();

    private static final Object TIMER_TASK_LOCK = new Object();
    private static final ReferenceQueue<Object> TIMER_TASK_QUEUE = new ReferenceQueue<>();
    private static final Map<WeakIdentityKey, RewindTimer.TimerEntry> TIMER_TASKS = new HashMap<>();

    private static final Method THREAD_IS_VIRTUAL_METHOD = resolveMethod(Thread.class, "isVirtual");
    private static final Method START_VIRTUAL_THREAD_METHOD = resolveMethod(Thread.class, "startVirtualThread", Runnable.class);
    private static final Method NEW_VIRTUAL_THREAD_EXECUTOR_METHOD = resolveMethod(Executors.class, "newVirtualThreadPerTaskExecutor");
    private static final Method NEW_THREAD_PER_TASK_EXECUTOR_METHOD = resolveMethod(Executors.class, "newThreadPerTaskExecutor", ThreadFactory.class);
    private static final Class<?> THREAD_BUILDER_CLASS = resolveClass("java.lang.Thread$Builder");
    private static final Method THREAD_BUILDER_START_METHOD =
            THREAD_BUILDER_CLASS != null ? resolveMethod(THREAD_BUILDER_CLASS, "start", Runnable.class) : null;
    private static final Method THREAD_BUILDER_UNSTARTED_METHOD =
            THREAD_BUILDER_CLASS != null ? resolveMethod(THREAD_BUILDER_CLASS, "unstarted", Runnable.class) : null;
    private static final Method THREAD_BUILDER_FACTORY_METHOD =
            THREAD_BUILDER_CLASS != null ? resolveMethod(THREAD_BUILDER_CLASS, "factory") : null;
    private static final Runnable NOOP_RUNNABLE = () -> {};
    private static final RewindForkJoinPool FORK_JOIN_COMMON_POOL = new RewindForkJoinPool(true);
    private static final ThreadLocal<RewindExecutor> CURRENT_FJ_EXECUTOR = new ThreadLocal<>();
    private static final ThreadLocal<IdentityHashMap<ThreadLocal<?>, String>> WORKER_TASK_TLS = new ThreadLocal<>();
    private static final StackWalker USER_CALLER_WALKER = StackWalker.getInstance();

    private static boolean isMockitoMock(Object obj) {
        if (obj == null) {
            return false;
        }
        String name = obj.getClass().getName();
        return name.contains("MockitoMock")
                || name.contains("EnhancerByMockito")
                || name.contains("$ByteBuddy$");
    }

    private static Class<?> resolveClass(String name) {
        try {
            return Class.forName(name);
        } catch (ClassNotFoundException e) {
            return null;
        }
    }

    private static Method resolveMethod(Class<?> owner, String name, Class<?>... params) {
        try {
            return owner.getMethod(name, params);
        } catch (NoSuchMethodException e) {
            return null;
        }
    }

    private static Method resolveBuilderMethod(Object builder, Method ifaceMethod, String name, Class<?>... params)
            throws NoSuchMethodException {
        if (ifaceMethod != null && THREAD_BUILDER_CLASS.isInstance(builder)) {
            return ifaceMethod;
        }
        return builder.getClass().getMethod(name, params);
    }

    private static void expungeStaleSelectorsLocked() {
        WeakIdentityKey ref;
        while ((ref = (WeakIdentityKey) SELECTOR_QUEUE.poll()) != null) {
            SELECTOR_WAKEUPS.remove(ref);
        }
    }

    private static void markSelectorWokenUp(Selector sel) {
        if (sel == null) return;
        synchronized (SELECTOR_LOCK) {
            expungeStaleSelectorsLocked();
            WeakIdentityKey lookup = new WeakIdentityKey(sel, null);
            AtomicBoolean flag = SELECTOR_WAKEUPS.get(lookup);
            if (flag == null) {
                flag = new AtomicBoolean(true);
                SELECTOR_WAKEUPS.put(new WeakIdentityKey(sel, SELECTOR_QUEUE), flag);
            } else {
                flag.set(true);
            }
        }
    }

    static boolean consumeSelectorWakeup(Selector sel) {
        if (sel == null) return false;
        synchronized (SELECTOR_LOCK) {
            expungeStaleSelectorsLocked();
            AtomicBoolean flag = SELECTOR_WAKEUPS.get(new WeakIdentityKey(sel, null));
            return flag != null && flag.getAndSet(false);
        }
    }

    private static void expungeStaleTimerTasksLocked() {
        WeakIdentityKey ref;
        while ((ref = (WeakIdentityKey) TIMER_TASK_QUEUE.poll()) != null) {
            TIMER_TASKS.remove(ref);
        }
    }

    static boolean registerTimerTask(java.util.TimerTask task, RewindTimer.TimerEntry entry) {
        if (task == null || entry == null) return false;
        synchronized (TIMER_TASK_LOCK) {
            expungeStaleTimerTasksLocked();
            WeakIdentityKey lookup = new WeakIdentityKey(task, null);
            if (TIMER_TASKS.containsKey(lookup)) {
                return false;
            }
            TIMER_TASKS.put(new WeakIdentityKey(task, TIMER_TASK_QUEUE), entry);
            return true;
        }
    }

    public static boolean timerTaskCancel(java.util.TimerTask task) {
        if (task == null) {
            throw new NullPointerException();
        }
        RewindTimer.TimerEntry entry;
        synchronized (TIMER_TASK_LOCK) {
            expungeStaleTimerTasksLocked();
            entry = TIMER_TASKS.get(new WeakIdentityKey(task, null));
        }
        if (entry != null) {
            boolean wasScheduled = entry.cancelFromTask();
            task.cancel();
            return wasScheduled;
        }
        return task.cancel();
    }

    public static long timerTaskScheduledExecutionTime(java.util.TimerTask task) {
        if (task == null) {
            throw new NullPointerException();
        }
        RewindTimer.TimerEntry entry;
        synchronized (TIMER_TASK_LOCK) {
            expungeStaleTimerTasksLocked();
            entry = TIMER_TASKS.get(new WeakIdentityKey(task, null));
        }
        if (entry != null) {
            return entry.scheduledExecutionTime();
        }
        return task.scheduledExecutionTime();
    }

    private static void expungeStaleMonitorsLocked() {
        WeakIdentityKey ref;
        while ((ref = (WeakIdentityKey) FALLBACK_QUEUE.poll()) != null) {
            FALLBACK_MONITORS.remove(ref);
        }
    }

    private static FallbackMonitor getOrCreateFallbackMonitor(Object obj) {
        synchronized (FALLBACK_LOCK) {
            expungeStaleMonitorsLocked();
            WeakIdentityKey lookup = new WeakIdentityKey(obj, null);
            FallbackMonitor fm = FALLBACK_MONITORS.get(lookup);
            if (fm == null) {
                fm = new FallbackMonitor();
                FALLBACK_MONITORS.put(new WeakIdentityKey(obj, FALLBACK_QUEUE), fm);
            }
            return fm;
        }
    }

    private static FallbackMonitor getFallbackMonitorIfPresent(Object obj) {
        synchronized (FALLBACK_LOCK) {
            expungeStaleMonitorsLocked();
            return FALLBACK_MONITORS.get(new WeakIdentityKey(obj, null));
        }
    }

    static boolean releaseFallbackMonitorIfHeld(Object obj) {
        if (obj == null) return false;
        FallbackMonitor fm = getFallbackMonitorIfPresent(obj);
        if (fm != null && fm.lock.isHeldByCurrentThread()) {
            fm.lock.unlock();
            return true;
        }
        return false;
    }

    private static void adjustSessionMonitorDepth(int delta) {
        int next = Math.max(0, SESSION_MONITOR_DEPTH.get() + delta);
        if (next == 0) {
            SESSION_MONITOR_DEPTH.remove();
        } else {
            SESSION_MONITOR_DEPTH.set(next);
        }
    }

    private static String normalizeLoc(String owner, String sourceFile, int line) {
        if (sourceFile == null || sourceFile.isEmpty()) {
            return (owner == null ? "" : owner) + ":" + line;
        }
        if (owner != null) {
            int slash = owner.lastIndexOf('/');
            if (slash >= 0) {
                return owner.substring(0, slash + 1) + sourceFile + ":" + line;
            }
        }
        return sourceFile + ":" + line;
    }

    private static String fileLoc(String sourceFile, int line) {
        if (sourceFile == null || sourceFile.isEmpty()) {
            return ":" + line;
        }
        return sourceFile + ":" + line;
    }

    public static void onStep(String owner, String sourceFile, int line, String op) {
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return;
        if (sched.liveThreadCount > 1) {
            sched.checkStep(normalizeLoc(owner, sourceFile, line), op);
        } else if (sched.isGcChaosEnabled()) {
            sched.maybeTriggerGcChaos(normalizeLoc(owner, sourceFile, line));
        }
    }

    public static void onFieldAccess(String owner, String name, boolean isWrite, String sourceFile, int line) {
        onFieldAccess(owner, owner, name, isWrite, false, sourceFile, line);
    }

    public static void onFieldAccess(
            Object target,
            String owner,
            String name,
            boolean isWrite,
            boolean isVolatile,
            String sourceFile,
            int line
    ) {
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null
                || (sched.liveThreadCount <= 1
                        && !((sched.isDetectRacesEnabled() || sched.isStaleReadsEnabled())
                                && sched.hasSpawnedMultipleThreads()))) {
            return;
        }
        sched.onFieldAccess(target, owner, name, isWrite, isVolatile, normalizeLoc(owner, sourceFile, line));
    }

    public static void recordNonVolatileWrite(
            Object target,
            String owner,
            String name,
            Object oldVal,
            Object newVal,
            String sourceFile,
            int line
    ) {
        if (!STALE_READS_ACTIVE || !RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.recordNonVolatileWrite(target, owner, name, oldVal, newVal, normalizeLoc(owner, sourceFile, line));
        }
    }

    public static Object maybeStaleReadObject(
            Object target,
            String owner,
            String name,
            Object actualVal,
            String sourceFile,
            int line
    ) {
        if (!STALE_READS_ACTIVE || !RewindScheduler.isActive()) return actualVal;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            return sched.maybeStaleRead(target, owner, name, actualVal, normalizeLoc(owner, sourceFile, line));
        }
        return actualVal;
    }

    public static boolean maybeStaleReadBoolean(
            Object target, String owner, String name, boolean actualVal, String sourceFile, int line) {
        return (Boolean) maybeStaleReadObject(target, owner, name, actualVal, sourceFile, line);
    }

    public static byte maybeStaleReadByte(
            Object target, String owner, String name, byte actualVal, String sourceFile, int line) {
        return (Byte) maybeStaleReadObject(target, owner, name, actualVal, sourceFile, line);
    }

    public static char maybeStaleReadChar(
            Object target, String owner, String name, char actualVal, String sourceFile, int line) {
        return (Character) maybeStaleReadObject(target, owner, name, actualVal, sourceFile, line);
    }

    public static short maybeStaleReadShort(
            Object target, String owner, String name, short actualVal, String sourceFile, int line) {
        return (Short) maybeStaleReadObject(target, owner, name, actualVal, sourceFile, line);
    }

    public static int maybeStaleReadInt(
            Object target, String owner, String name, int actualVal, String sourceFile, int line) {
        return (Integer) maybeStaleReadObject(target, owner, name, actualVal, sourceFile, line);
    }

    public static long maybeStaleReadLong(
            Object target, String owner, String name, long actualVal, String sourceFile, int line) {
        return (Long) maybeStaleReadObject(target, owner, name, actualVal, sourceFile, line);
    }

    public static float maybeStaleReadFloat(
            Object target, String owner, String name, float actualVal, String sourceFile, int line) {
        return (Float) maybeStaleReadObject(target, owner, name, actualVal, sourceFile, line);
    }

    public static double maybeStaleReadDouble(
            Object target, String owner, String name, double actualVal, String sourceFile, int line) {
        return (Double) maybeStaleReadObject(target, owner, name, actualVal, sourceFile, line);
    }

    public static void onAtomicAccess(String owner, String methodName, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onAtomicAccess(owner, methodName, fileLoc(sourceFile, line));
        }
    }

    public static void onAtomicAfter(Object target, String methodName, boolean succeeded) {
        if (!STALE_READS_ACTIVE || !RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onAtomicAfter(target, methodName, succeeded);
        }
    }

    public static void monitorEnter(Object obj, String sourceFile, int line) {
        if (obj == null) {
            throw new NullPointerException("Cannot enter synchronized block on null");
        }
        if (!RewindScheduler.isActive()) {
            getOrCreateFallbackMonitor(obj).lock.lock();
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.monitorEnter(obj, fileLoc(sourceFile, line));
            adjustSessionMonitorDepth(1);
        }
    }

    public static void monitorExit(Object obj, String sourceFile, int line) {
        if (obj == null) {
            throw new NullPointerException("Cannot exit synchronized block on null");
        }
        if (!RewindScheduler.isActive()) {
            if (!releaseFallbackMonitorIfHeld(obj) && SESSION_MONITOR_DEPTH.get() > 0) {
                adjustSessionMonitorDepth(-1);
            }
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.monitorExit(obj, fileLoc(sourceFile, line));
            if (SESSION_MONITOR_DEPTH.get() > 0) {
                adjustSessionMonitorDepth(-1);
            }
        }
    }

    public static void objectWait(Object obj, String sourceFile, int line) throws InterruptedException {
        objectWait(obj, 0L, 0, sourceFile, line);
    }

    public static void objectWait(Object obj, long timeoutMs, String sourceFile, int line) throws InterruptedException {
        objectWait(obj, timeoutMs, 0, sourceFile, line);
    }

    public static void objectWait(Object obj, long timeoutMs, int nanos, String sourceFile, int line) throws InterruptedException {
        if (obj == null) {
            throw new NullPointerException();
        }
        if (timeoutMs < 0 || nanos < 0 || nanos > 999999) {
            throw new IllegalArgumentException("Invalid wait timeout");
        }
        if (!RewindScheduler.isActive()) {
            FallbackMonitor fm = getFallbackMonitorIfPresent(obj);
            if (fm == null || !fm.lock.isHeldByCurrentThread()) {
                if (SESSION_MONITOR_DEPTH.get() > 0) {
                    if (Thread.interrupted()) {
                        throw new InterruptedException();
                    }
                    return;
                }
                throw new IllegalMonitorStateException("Current thread is not owner of monitor");
            }
            if (timeoutMs == 0L && nanos == 0) {
                fm.cond.await();
            } else {
                long totalNs = RewindScheduler.satAdd(RewindScheduler.satMul(timeoutMs, 1_000_000L), nanos);
                fm.cond.awaitNanos(totalNs);
            }
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.objectWait(obj, timeoutMs, nanos, fileLoc(sourceFile, line));
        }
    }

    public static void objectNotify(Object obj, String sourceFile, int line) {
        if (obj == null) {
            throw new NullPointerException();
        }
        if (!RewindScheduler.isActive()) {
            FallbackMonitor fm = getFallbackMonitorIfPresent(obj);
            if (fm == null || !fm.lock.isHeldByCurrentThread()) {
                if (SESSION_MONITOR_DEPTH.get() > 0) {
                    return;
                }
                throw new IllegalMonitorStateException("Current thread is not owner of monitor");
            }
            fm.cond.signal();
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.objectNotify(obj, false, fileLoc(sourceFile, line));
        }
    }

    public static void objectNotifyAll(Object obj, String sourceFile, int line) {
        if (obj == null) {
            throw new NullPointerException();
        }
        if (!RewindScheduler.isActive()) {
            FallbackMonitor fm = getFallbackMonitorIfPresent(obj);
            if (fm == null || !fm.lock.isHeldByCurrentThread()) {
                if (SESSION_MONITOR_DEPTH.get() > 0) {
                    return;
                }
                throw new IllegalMonitorStateException("Current thread is not owner of monitor");
            }
            fm.cond.signalAll();
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.objectNotify(obj, true, fileLoc(sourceFile, line));
        }
    }

    public static void threadJoin(Thread target, String sourceFile, int line) throws InterruptedException {
        if (!RewindScheduler.isActive()) {
            target.join();
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.joinThread(target, 0L, 0, fileLoc(sourceFile, line));
        }
    }

    public static void threadJoin(Thread target, long millis, String sourceFile, int line) throws InterruptedException {
        if (!RewindScheduler.isActive()) {
            target.join(millis);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.joinThread(target, millis, 0, fileLoc(sourceFile, line));
        }
    }

    public static void threadJoin(Thread target, long millis, int nanos, String sourceFile, int line) throws InterruptedException {
        if (!RewindScheduler.isActive()) {
            target.join(millis, nanos);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.joinThread(target, millis, nanos, fileLoc(sourceFile, line));
        }
    }

    public static void threadSleep(long millis, String sourceFile, int line) throws InterruptedException {
        if (!RewindScheduler.isActive()) {
            Thread.sleep(millis);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.sleep(millis, 0, fileLoc(sourceFile, line));
        }
    }

    public static void threadSleep(long millis, int nanos, String sourceFile, int line) throws InterruptedException {
        if (!RewindScheduler.isActive()) {
            Thread.sleep(millis, nanos);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.sleep(millis, nanos, fileLoc(sourceFile, line));
        }
    }

    private static int excessNanos(java.util.concurrent.TimeUnit unit, long timeout, long ms) {
        long totalNs = unit.toNanos(timeout);
        if (ms == Long.MAX_VALUE || totalNs == Long.MAX_VALUE) {
            return 0;
        }
        long msNs = RewindScheduler.satMul(ms, 1_000_000L);
        return (int) Math.max(0L, Math.min(999_999L, totalNs - msNs));
    }

    public static void timeUnitSleep(java.util.concurrent.TimeUnit unit, long timeout, String sourceFile, int line)
            throws InterruptedException {
        if (!RewindScheduler.isActive()) {
            unit.sleep(timeout);
            return;
        }
        if (timeout <= 0L) {
            return;
        }
        long ms = unit.toMillis(timeout);
        int ns = excessNanos(unit, timeout, ms);
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.sleep(ms, ns, fileLoc(sourceFile, line));
        }
    }

    public static void timeUnitTimedJoin(java.util.concurrent.TimeUnit unit, Thread target, long timeout, String sourceFile, int line)
            throws InterruptedException {
        if (!RewindScheduler.isActive()) {
            unit.timedJoin(target, timeout);
            return;
        }
        if (timeout <= 0L) {
            return;
        }
        long ms = unit.toMillis(timeout);
        int ns = excessNanos(unit, timeout, ms);
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.joinThread(target, ms, ns, fileLoc(sourceFile, line));
        }
    }

    public static void timeUnitTimedWait(java.util.concurrent.TimeUnit unit, Object obj, long timeout, String sourceFile, int line)
            throws InterruptedException {
        if (timeout <= 0L) {
            return;
        }
        long ms = unit.toMillis(timeout);
        int ns = excessNanos(unit, timeout, ms);
        if (!RewindScheduler.isActive()) {
            objectWait(obj, ms, ns, sourceFile, line);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.objectWait(obj, ms, ns, fileLoc(sourceFile, line));
        }
    }

    public static void threadYield(String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            Thread.yield();
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.yieldThread(fileLoc(sourceFile, line));
        }
    }

    public static void onSpinWait() {
        onSpinWait("", 0);
    }

    public static void onSpinWait(String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            Thread.onSpinWait();
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onSpinWait(fileLoc(sourceFile, line));
        }
    }

    public static void threadInterrupt(Thread target) {
        target.interrupt();
        if (!RewindScheduler.isActive()) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onThreadInterrupted(target);
        }
    }

    public static boolean threadIsAlive(Thread target) {
        if (target == null) {
            throw new NullPointerException();
        }
        if (!RewindScheduler.isActive()) {
            return target.isAlive();
        }
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.isThreadAlive(target) : target.isAlive();
    }

    public static boolean threadIsVirtual(Thread target) {
        if (target == null) {
            throw new NullPointerException();
        }
        if (target instanceof RewindThread) {
            return ((RewindThread) target).isVirtualFlag();
        }
        if (THREAD_IS_VIRTUAL_METHOD != null) {
            try {
                return (Boolean) THREAD_IS_VIRTUAL_METHOD.invoke(target);
            } catch (Throwable ignored) {
            }
        }
        return false;
    }

    public static Thread.State threadGetState(Thread target) {
        if (target == null) {
            throw new NullPointerException();
        }
        if (!RewindScheduler.isActive()) {
            return target.getState();
        }
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.getThreadState(target) : target.getState();
    }

    public static long threadGetId(Thread target) {
        if (target == null) {
            throw new NullPointerException();
        }
        if (!RewindScheduler.isActive()) {
            return target.getId();
        }
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.getThreadId(target) : target.getId();
    }

    public static Thread startVirtualThread(Runnable task) {
        if (task == null) {
            throw new NullPointerException();
        }
        if (!RewindScheduler.isActive()) {
            if (START_VIRTUAL_THREAD_METHOD != null) {
                try {
                    return (Thread) START_VIRTUAL_THREAD_METHOD.invoke(null, task);
                } catch (Throwable t) {
                    if (t.getCause() instanceof RuntimeException) {
                        throw (RuntimeException) t.getCause();
                    }
                    if (t.getCause() instanceof Error) {
                        throw (Error) t.getCause();
                    }
                }
            }
            Thread t = new Thread(task);
            t.setDaemon(true);
            t.start();
            return t;
        }
        RewindThread rt = new RewindThread(task);
        rt.setVirtualFlag(true);
        rt.setDaemon(true);
        rt.start();
        return rt;
    }

    public static Thread builderStart(Object builder, Runnable task) {
        if (builder == null || task == null) {
            throw new NullPointerException();
        }
        if (!RewindScheduler.isActive()) {
            try {
                Method m = resolveBuilderMethod(builder, THREAD_BUILDER_START_METHOD, "start", Runnable.class);
                return (Thread) m.invoke(builder, task);
            } catch (Throwable t) {
                Throwable cause = t.getCause() != null ? t.getCause() : t;
                if (cause instanceof RuntimeException) throw (RuntimeException) cause;
                if (cause instanceof Error) throw (Error) cause;
                throw new RuntimeException(cause);
            }
        }
        Thread rt = builderUnstarted(builder, task);
        rt.start();
        return rt;
    }

    public static Thread builderUnstarted(Object builder, Runnable task) {
        if (builder == null || task == null) {
            throw new NullPointerException();
        }
        Thread template = null;
        try {
            Method m = resolveBuilderMethod(builder, THREAD_BUILDER_UNSTARTED_METHOD, "unstarted", Runnable.class);
            template = (Thread) m.invoke(builder, NOOP_RUNNABLE);
        } catch (Throwable ignored) {
        }
        boolean isVirtual = template != null
                ? threadIsVirtual(template)
                : builder.getClass().getName().contains("VirtualThread");
        RewindThread rt = (template != null && template.getName() != null && !template.getName().isEmpty())
                ? new RewindThread(task, template.getName())
                : new RewindThread(task);
        rt.setDaemon(isVirtual || (template != null && template.isDaemon()));
        if (template != null && template.getUncaughtExceptionHandler() != null) {
            rt.setUncaughtExceptionHandler(template.getUncaughtExceptionHandler());
        }
        rt.setVirtualFlag(isVirtual);
        return rt;
    }

    public static ThreadFactory builderFactory(Object builder) {
        if (builder == null) {
            throw new NullPointerException();
        }
        ThreadFactory realFactory;
        try {
            Method m = resolveBuilderMethod(builder, THREAD_BUILDER_FACTORY_METHOD, "factory");
            realFactory = (ThreadFactory) m.invoke(builder);
        } catch (Throwable t) {
            Throwable cause = t.getCause() != null ? t.getCause() : t;
            if (cause instanceof RuntimeException) throw (RuntimeException) cause;
            if (cause instanceof Error) throw (Error) cause;
            throw new RuntimeException(cause);
        }
        boolean builderIsVirtual = builder.getClass().getName().contains("VirtualThread");
        return r -> {
            Thread template = realFactory.newThread(r);
            if (!RewindScheduler.isActive()) {
                return template;
            }
            if (template instanceof RewindThread) {
                if (builderIsVirtual) {
                    ((RewindThread) template).setVirtualFlag(true);
                    template.setDaemon(true);
                }
                return template;
            }
            boolean isVirtual = builderIsVirtual || (template != null && threadIsVirtual(template));
            String name = template != null ? template.getName() : null;
            RewindThread rt = (name != null && !name.isEmpty())
                    ? new RewindThread(r, name)
                    : new RewindThread(r);
            rt.setDaemon(isVirtual || (template != null && template.isDaemon()));
            if (template != null && template.getUncaughtExceptionHandler() != null) {
                rt.setUncaughtExceptionHandler(template.getUncaughtExceptionHandler());
            }
            rt.setVirtualFlag(isVirtual);
            return rt;
        };
    }

    public static boolean threadHoldsLock(Object obj) {
        if (obj == null) {
            throw new NullPointerException();
        }
        if (!RewindScheduler.isActive()) {
            FallbackMonitor fm = getFallbackMonitorIfPresent(obj);
            if (fm != null && fm.lock.isHeldByCurrentThread()) {
                return true;
            }
            return Thread.holdsLock(obj);
        }
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.holdsMonitor(obj) : Thread.holdsLock(obj);
    }

    public static void park(String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            LockSupport.park();
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.park(-1L, false, fileLoc(sourceFile, line));
        }
    }

    public static void park(Object blocker, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            LockSupport.park(blocker);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.park(-1L, false, fileLoc(sourceFile, line));
        }
    }

    public static void parkNanos(long nanos, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            LockSupport.parkNanos(nanos);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.park(Math.max(0L, nanos), false, fileLoc(sourceFile, line));
        }
    }

    public static void parkNanos(Object blocker, long nanos, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            LockSupport.parkNanos(blocker, nanos);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.park(Math.max(0L, nanos), false, fileLoc(sourceFile, line));
        }
    }

    public static void parkUntil(long deadline, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            LockSupport.parkUntil(deadline);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.park(deadline, true, fileLoc(sourceFile, line));
        }
    }

    public static void parkUntil(Object blocker, long deadline, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            LockSupport.parkUntil(blocker, deadline);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.park(deadline, true, fileLoc(sourceFile, line));
        }
    }

    public static void unpark(Thread thread, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            LockSupport.unpark(thread);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.unpark(thread, fileLoc(sourceFile, line));
        }
    }

    public static long nanoTime() {
        if (!RewindScheduler.isActive()) return System.nanoTime();
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.nanoTime() : System.nanoTime();
    }

    public static long currentTimeMillis() {
        if (!RewindScheduler.isActive()) return System.currentTimeMillis();
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.currentTimeMillis() : System.currentTimeMillis();
    }

    public static Instant instantNow() {
        if (!RewindScheduler.isActive()) return Instant.now();
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.currentInstant() : Instant.now();
    }

    public static Clock clockSystemUTC() {
        return RewindClock.UTC;
    }

    public static Clock clockSystemDefaultZone() {
        if (RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            return new RewindClock(sched != null ? sched.getVirtualZoneId() : ZoneId.of("UTC"));
        }
        return Clock.systemDefaultZone();
    }

    public static int availableProcessors() {
        if (RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            return sched != null ? sched.getVirtualCpus() : 4;
        }
        return Runtime.getRuntime().availableProcessors();
    }

    public static int availableProcessors(Runtime r) {
        if (RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            return sched != null ? sched.getVirtualCpus() : 4;
        }
        return (r != null ? r : Runtime.getRuntime()).availableProcessors();
    }

    public static ZoneId zoneIdSystemDefault() {
        if (RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            return sched != null ? sched.getVirtualZoneId() : ZoneId.of("UTC");
        }
        return ZoneId.systemDefault();
    }

    public static TimeZone timeZoneGetDefault() {
        if (RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            ZoneId zone = sched != null ? sched.getVirtualZoneId() : ZoneId.of("UTC");
            return TimeZone.getTimeZone(zone);
        }
        return TimeZone.getDefault();
    }

    public static Locale localeGetDefault() {
        if (RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            return sched != null ? sched.getVirtualLocale() : Locale.ROOT;
        }
        return Locale.getDefault();
    }

    public static Date newDate() {
        return new Date(currentTimeMillis());
    }

    public static Calendar calendarGetInstance() {
        if (RewindScheduler.isActive()) {
            Calendar cal = Calendar.getInstance(timeZoneGetDefault(), localeGetDefault());
            cal.setTimeInMillis(currentTimeMillis());
            return cal;
        }
        return Calendar.getInstance();
    }

    public static Calendar calendarGetInstance(TimeZone zone) {
        if (RewindScheduler.isActive()) {
            Calendar cal = Calendar.getInstance(zone, localeGetDefault());
            cal.setTimeInMillis(currentTimeMillis());
            return cal;
        }
        return Calendar.getInstance(zone);
    }

    public static Calendar calendarGetInstance(Locale aLocale) {
        if (RewindScheduler.isActive()) {
            Calendar cal = Calendar.getInstance(timeZoneGetDefault(), aLocale);
            cal.setTimeInMillis(currentTimeMillis());
            return cal;
        }
        return Calendar.getInstance(aLocale);
    }

    public static Calendar calendarGetInstance(TimeZone zone, Locale aLocale) {
        Calendar cal = Calendar.getInstance(zone, aLocale);
        if (RewindScheduler.isActive()) {
            cal.setTimeInMillis(currentTimeMillis());
        }
        return cal;
    }

    public static Clock clockSystem(ZoneId zone) {
        Objects.requireNonNull(zone, "zone");
        if (ZoneOffset.UTC.equals(zone)) {
            return RewindClock.UTC;
        }
        return new RewindClock(zone);
    }

    public static LocalDate localDateNow() {
        return LocalDate.now(clockSystemDefaultZone());
    }

    public static LocalDate localDateNow(ZoneId zone) {
        return LocalDate.now(clockSystem(zone));
    }

    public static LocalDateTime localDateTimeNow() {
        return LocalDateTime.now(clockSystemDefaultZone());
    }

    public static LocalDateTime localDateTimeNow(ZoneId zone) {
        return LocalDateTime.now(clockSystem(zone));
    }

    public static OffsetDateTime offsetDateTimeNow() {
        return OffsetDateTime.now(clockSystemDefaultZone());
    }

    public static OffsetDateTime offsetDateTimeNow(ZoneId zone) {
        return OffsetDateTime.now(clockSystem(zone));
    }

    public static ZonedDateTime zonedDateTimeNow() {
        return ZonedDateTime.now(clockSystemDefaultZone());
    }

    public static ZonedDateTime zonedDateTimeNow(ZoneId zone) {
        return ZonedDateTime.now(clockSystem(zone));
    }

    private static final class RewindClock extends Clock implements java.io.Serializable {
        private static final long serialVersionUID = 1L;
        static final RewindClock UTC = new RewindClock(ZoneOffset.UTC);

        private final ZoneId zone;

        RewindClock(ZoneId zone) {
            this.zone = Objects.requireNonNull(zone, "zone");
        }

        @Override
        public ZoneId getZone() {
            return zone;
        }

        @Override
        public Clock withZone(ZoneId zone) {
            Objects.requireNonNull(zone, "zone");
            if (zone.equals(this.zone)) {
                return this;
            }
            return ZoneOffset.UTC.equals(zone) ? UTC : new RewindClock(zone);
        }

        @Override
        public long millis() {
            if (!RewindScheduler.isActive()) {
                return Clock.system(zone).millis();
            }
            return RewindHooks.currentTimeMillis();
        }

        @Override
        public Instant instant() {
            if (!RewindScheduler.isActive()) {
                return Clock.system(zone).instant();
            }
            return RewindHooks.instantNow();
        }

        @Override
        public boolean equals(Object obj) {
            if (this == obj) return true;
            if (!(obj instanceof RewindClock)) return false;
            return zone.equals(((RewindClock) obj).zone);
        }

        @Override
        public int hashCode() {
            return zone.hashCode() + 1;
        }

        @Override
        public String toString() {
            return "RewindClock[" + zone + "]";
        }
    }

    public static long nextUserSeed() {
        if (!RewindScheduler.isActive()) return System.nanoTime();
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.nextUserSeed() : System.nanoTime();
    }

    public static Random newRandom() {
        return new RewindRandom();
    }

    public static ThreadLocalRandom threadLocalRandom() {
        return ThreadLocalRandom.current();
    }

    public static int tlrNextInt(ThreadLocalRandom tlr) {
        if (!RewindScheduler.isActive()) return tlr.nextInt();
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? (int) sched.nextUserLong() : tlr.nextInt();
    }

    public static int tlrNextInt(ThreadLocalRandom tlr, int bound) {
        if (!RewindScheduler.isActive()) return tlr.nextInt(bound);
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.nextUserInt(bound) : tlr.nextInt(bound);
    }

    public static int tlrNextInt(ThreadLocalRandom tlr, int origin, int bound) {
        if (!RewindScheduler.isActive()) return tlr.nextInt(origin, bound);
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return tlr.nextInt(origin, bound);
        return origin + sched.nextUserInt(bound - origin);
    }

    public static long tlrNextLong(ThreadLocalRandom tlr) {
        if (!RewindScheduler.isActive()) return tlr.nextLong();
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.nextUserLong() : tlr.nextLong();
    }

    public static long tlrNextLong(ThreadLocalRandom tlr, long bound) {
        if (!RewindScheduler.isActive()) return tlr.nextLong(bound);
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.nextUserLongBound(bound) : tlr.nextLong(bound);
    }

    public static double tlrNextDouble(ThreadLocalRandom tlr) {
        if (!RewindScheduler.isActive()) return tlr.nextDouble();
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.nextUserDouble() : tlr.nextDouble();
    }

    public static boolean tlrNextBoolean(ThreadLocalRandom tlr) {
        if (!RewindScheduler.isActive()) return tlr.nextBoolean();
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? (sched.nextUserLong() & 1L) != 0L : tlr.nextBoolean();
    }

    public static double mathRandom() {
        if (!RewindScheduler.isActive()) return Math.random();
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.nextUserDouble() : Math.random();
    }

    public static void shuffle(List<?> list) {
        if (!RewindScheduler.isActive()) {
            Collections.shuffle(list);
            return;
        }
        Collections.shuffle(list, new RewindRandom());
    }

    public static int identityHashCode(Object obj) {
        if (!RewindScheduler.isActive()) return System.identityHashCode(obj);
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.identityHashCode(obj) : System.identityHashCode(obj);
    }

    public static int objectHashCode(Object obj) {
        if (obj == null) {
            return 0;
        }
        int realHash = obj.hashCode();
        if (RewindScheduler.isActive() && realHash == System.identityHashCode(obj)) {
            return identityHashCode(obj);
        }
        return realHash;
    }

    public static int objectsHash(Object... values) {
        return arraysHashCode(values);
    }

    public static int arraysHashCode(Object[] a) {
        if (a == null) {
            return 0;
        }
        int result = 1;
        for (Object element : a) {
            result = 31 * result + objectHashCode(element);
        }
        return result;
    }

    public static UUID uuidRandomUUID() {
        if (RewindScheduler.isSeedEntropyActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                long msb = (sched.nextEntropyLong() & 0xFFFFFFFFFFFF0FFFL) | 0x0000000000004000L;
                long lsb = (sched.nextEntropyLong() & 0x3FFFFFFFFFFFFFFFL) | 0x8000000000000000L;
                return new UUID(msb, lsb);
            }
        }
        return UUID.randomUUID();
    }

    public static void secureRandomNextBytes(SecureRandom sr, byte[] bytes) {
        if (RewindScheduler.isSeedEntropyActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.nextEntropyBytes(bytes);
                return;
            }
        }
        sr.nextBytes(bytes);
    }

    public static int secureRandomNextInt(SecureRandom sr) {
        if (RewindScheduler.isSeedEntropyActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                return sched.nextEntropyInt();
            }
        }
        return sr.nextInt();
    }

    public static int secureRandomNextInt(SecureRandom sr, int bound) {
        if (bound <= 0) {
            throw new IllegalArgumentException("bound must be positive");
        }
        if (RewindScheduler.isSeedEntropyActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                return sched.nextEntropyIntBound(bound);
            }
        }
        return sr.nextInt(bound);
    }

    public static long secureRandomNextLong(SecureRandom sr) {
        if (RewindScheduler.isSeedEntropyActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                return sched.nextEntropyLong();
            }
        }
        return sr.nextLong();
    }

    public static Object classForMonitor(String internalName) {
        if (internalName == null) {
            return RewindHooks.class;
        }
        String dotName = internalName.replace('/', '.');
        ClassLoader ccl = Thread.currentThread().getContextClassLoader();
        if (ccl != null) {
            try {
                return Class.forName(dotName, false, ccl);
            } catch (Throwable ignored) {
            }
        }
        ClassLoader sys = ClassLoader.getSystemClassLoader();
        if (sys != null && sys != ccl) {
            try {
                return Class.forName(dotName, false, sys);
            } catch (Throwable ignored) {
            }
        }
        try {
            return Class.forName(dotName, false, RewindHooks.class.getClassLoader());
        } catch (Throwable ignored) {
        }
        return internalName.intern();
    }

    private static final class RewindDefaultThreadFactory implements ThreadFactory {
        private static final AtomicInteger POOL_NUMBER = new AtomicInteger(1);
        private final ThreadGroup group;
        private final AtomicInteger threadNumber = new AtomicInteger(1);
        private final String namePrefix;

        RewindDefaultThreadFactory() {
            this.group = Thread.currentThread().getThreadGroup();
            this.namePrefix = "pool-" + POOL_NUMBER.getAndIncrement() + "-thread-";
        }

        @Override
        public Thread newThread(Runnable r) {
            Thread t = new RewindThread(group, r, namePrefix + threadNumber.getAndIncrement(), 0);
            if (t.isDaemon()) {
                t.setDaemon(false);
            }
            if (t.getPriority() != Thread.NORM_PRIORITY) {
                t.setPriority(Thread.NORM_PRIORITY);
            }
            return t;
        }
    }

    public static ThreadFactory defaultThreadFactory() {
        return new RewindDefaultThreadFactory();
    }

    public static ThreadFactory privilegedThreadFactory() {
        return defaultThreadFactory();
    }

    public static ExecutorService newExecutor(int nThreads) {
        return newFixedThreadPool(nThreads);
    }

    public static ExecutorService newFixedThreadPool(int nThreads) {
        if (!RewindScheduler.isActive()) return Executors.newFixedThreadPool(nThreads);
        return new RewindThreadPoolExecutor(
                nThreads,
                nThreads,
                0L,
                TimeUnit.MILLISECONDS,
                new RewindLinkedBlockingQueue<>(),
                defaultThreadFactory()
        );
    }

    public static ExecutorService newFixedThreadPool(int nThreads, ThreadFactory threadFactory) {
        if (!RewindScheduler.isActive()) return Executors.newFixedThreadPool(nThreads, threadFactory);
        return new RewindThreadPoolExecutor(
                nThreads,
                nThreads,
                0L,
                TimeUnit.MILLISECONDS,
                new RewindLinkedBlockingQueue<>(),
                threadFactory
        );
    }

    public static ExecutorService newCachedThreadPool() {
        if (!RewindScheduler.isActive()) return Executors.newCachedThreadPool();
        return new RewindThreadPoolExecutor(
                0,
                Integer.MAX_VALUE,
                60L,
                TimeUnit.SECONDS,
                new RewindSynchronousQueue<>(),
                defaultThreadFactory()
        );
    }

    public static ExecutorService newCachedThreadPool(ThreadFactory threadFactory) {
        if (!RewindScheduler.isActive()) return Executors.newCachedThreadPool(threadFactory);
        return new RewindThreadPoolExecutor(
                0,
                Integer.MAX_VALUE,
                60L,
                TimeUnit.SECONDS,
                new RewindSynchronousQueue<>(),
                threadFactory
        );
    }

    public static ExecutorService newSingleThreadExecutor() {
        if (!RewindScheduler.isActive()) return Executors.newSingleThreadExecutor();
        return new RewindExecutor(1, null);
    }

    public static ExecutorService newSingleThreadExecutor(ThreadFactory threadFactory) {
        if (!RewindScheduler.isActive()) return Executors.newSingleThreadExecutor(threadFactory);
        return new RewindExecutor(1, threadFactory);
    }

    public static ExecutorService newVirtualThreadPerTaskExecutor() {
        if (!RewindScheduler.isActive()) {
            if (NEW_VIRTUAL_THREAD_EXECUTOR_METHOD != null) {
                try {
                    return (ExecutorService) NEW_VIRTUAL_THREAD_EXECUTOR_METHOD.invoke(null);
                } catch (Throwable ignored) {
                }
            }
            return Executors.newCachedThreadPool();
        }
        return new RewindExecutor(64, null, true);
    }

    public static ExecutorService newThreadPerTaskExecutor(ThreadFactory threadFactory) {
        if (threadFactory == null) {
            throw new NullPointerException();
        }
        if (!RewindScheduler.isActive()) {
            if (NEW_THREAD_PER_TASK_EXECUTOR_METHOD != null) {
                try {
                    return (ExecutorService) NEW_THREAD_PER_TASK_EXECUTOR_METHOD.invoke(null, threadFactory);
                } catch (Throwable ignored) {
                }
            }
            return Executors.newCachedThreadPool(threadFactory);
        }
        return new RewindExecutor(64, threadFactory, false);
    }

    public static ScheduledExecutorService newScheduledThreadPool(int corePoolSize) {
        if (!RewindScheduler.isActive()) return Executors.newScheduledThreadPool(corePoolSize);
        return new RewindScheduledThreadPoolExecutor(corePoolSize);
    }

    public static ScheduledExecutorService newScheduledThreadPool(int corePoolSize, java.util.concurrent.ThreadFactory threadFactory) {
        if (!RewindScheduler.isActive()) return Executors.newScheduledThreadPool(corePoolSize, threadFactory);
        return new RewindScheduledThreadPoolExecutor(corePoolSize, threadFactory);
    }

    public static ScheduledExecutorService newSingleThreadScheduledExecutor() {
        if (!RewindScheduler.isActive()) return Executors.newSingleThreadScheduledExecutor();
        return new RewindScheduledThreadPoolExecutor(1);
    }

    public static ScheduledExecutorService newSingleThreadScheduledExecutor(java.util.concurrent.ThreadFactory threadFactory) {
        if (!RewindScheduler.isActive()) return Executors.newSingleThreadScheduledExecutor(threadFactory);
        return new RewindScheduledThreadPoolExecutor(1, threadFactory);
    }

    public static <E> BlockingQueue<E> newLinkedBlockingQueue() {
        return new RewindLinkedBlockingQueue<>();
    }

    public static <V> ExecutorCompletionService<V> newExecutorCompletionService(Executor executor) {
        return new ExecutorCompletionService<>(executor, new RewindLinkedBlockingQueue<>());
    }

    public static RewindExecutor commonPool() {
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive()) {
            return sched.getOrCreateCommonPool();
        }
        return null;
    }

    public static ForkJoinPool forkJoinCommonPool() {
        return FORK_JOIN_COMMON_POOL;
    }

    public static SubmissionPublisher<?> newSubmissionPublisher() {
        return new SubmissionPublisher<>(forkJoinCommonPool(), Flow.defaultBufferSize());
    }

    public static Cleaner cleanerCreate(ThreadFactory threadFactory) {
        Objects.requireNonNull(threadFactory, "threadFactory");
        ThreadFactory wrapped = r -> {
            Thread t = threadFactory.newThread(r);
            if (t instanceof RewindThread) {
                ((RewindThread) t).setInternalJvmBypass(true);
            }
            return t;
        };
        return Cleaner.create(wrapped);
    }

    private static final ClassValue<Boolean> OVERRIDES_RQ_REMOVE = new ClassValue<>() {
        @Override
        protected Boolean computeValue(Class<?> cls) {
            if (cls == ReferenceQueue.class) {
                return Boolean.FALSE;
            }
            try {
                Method m0 = cls.getMethod("remove");
                if (m0.getDeclaringClass() != ReferenceQueue.class) {
                    return Boolean.TRUE;
                }
                Method m1 = cls.getMethod("remove", long.class);
                return Boolean.valueOf(m1.getDeclaringClass() != ReferenceQueue.class);
            } catch (Throwable t) {
                return Boolean.TRUE;
            }
        }
    };

    public static <T> Reference<? extends T> referenceQueueRemove(ReferenceQueue<T> queue)
            throws InterruptedException {
        return referenceQueueRemove(queue, "", 0);
    }

    public static <T> Reference<? extends T> referenceQueueRemove(
            ReferenceQueue<T> queue, String sourceFile, int line) throws InterruptedException {
        return referenceQueueRemoveImpl(queue, false, 0L, false, sourceFile, line);
    }

    public static <T> Reference<? extends T> referenceQueueRemove(ReferenceQueue<T> queue, long timeout)
            throws IllegalArgumentException, InterruptedException {
        return referenceQueueRemove(queue, timeout, "", 0);
    }

    public static <T> Reference<? extends T> referenceQueueRemove(
            ReferenceQueue<T> queue, long timeout, String sourceFile, int line)
            throws IllegalArgumentException, InterruptedException {
        return referenceQueueRemoveImpl(queue, true, timeout, false, sourceFile, line);
    }

    public static <T> Reference<? extends T> referenceQueueRemoveSuper(
            ReferenceQueue<T> queue, String sourceFile, int line) throws InterruptedException {
        return referenceQueueRemoveImpl(queue, false, 0L, true, sourceFile, line);
    }

    public static <T> Reference<? extends T> referenceQueueRemoveSuper(
            ReferenceQueue<T> queue, long timeout, String sourceFile, int line)
            throws IllegalArgumentException, InterruptedException {
        return referenceQueueRemoveImpl(queue, true, timeout, true, sourceFile, line);
    }

    private static <T> Reference<? extends T> referenceQueueRemoveImpl(
            ReferenceQueue<T> queue,
            boolean hasTimeout,
            long timeout,
            boolean isSuper,
            String sourceFile,
            int line) throws InterruptedException {
        if (queue == null) {
            throw new NullPointerException();
        }
        if (hasTimeout && timeout < 0L) {
            throw new IllegalArgumentException("Negative timeout value");
        }
        boolean overrides = OVERRIDES_RQ_REMOVE.get(queue.getClass());
        RewindScheduler sched = RewindScheduler.isActive() ? RewindScheduler.current() : null;
        boolean cooperative = sched != null
                && sched.isManagedCurrentThread()
                && !isMockitoMock(queue)
                && (isSuper || !overrides);
        if (!cooperative) {
            if (!isSuper || !overrides) {
                return hasTimeout ? queue.remove(timeout) : queue.remove();
            }
            long remainingMs = timeout;
            while (true) {
                Reference<? extends T> ref = queue.poll();
                if (ref != null) {
                    return ref;
                }
                if (Thread.interrupted()) {
                    throw new InterruptedException();
                }
                if (hasTimeout && timeout > 0L) {
                    if (remainingMs <= 0L) {
                        return null;
                    }
                    long quantumMs = Math.min(10L, remainingMs);
                    Thread.sleep(quantumMs);
                    remainingMs -= quantumMs;
                } else {
                    Thread.sleep(10L);
                }
            }
        }
        String loc = fileLoc(sourceFile, line);
        long deadlineNs = (hasTimeout && timeout > 0L)
                ? RewindScheduler.satAdd(sched.getVirtualTimeNs(), RewindScheduler.satMul(timeout, 1_000_000L))
                : 0L;
        while (true) {
            Reference<? extends T> ref = queue.poll();
            if (ref != null) {
                return ref;
            }
            if (Thread.interrupted()) {
                throw new InterruptedException();
            }
            if (hasTimeout && timeout > 0L) {
                long remNs = deadlineNs - sched.getVirtualTimeNs();
                if (remNs <= 0L) {
                    return null;
                }
                long stepNs = Math.min(10_000_000L, remNs);
                sched.sleepVirtualInternal(stepNs / 1_000_000L, (int) (stepNs % 1_000_000L), loc);
            } else {
                sched.sleepVirtualInternal(10L, 0, loc);
            }
        }
    }

    static RewindExecutor pushForkJoinExecutor(RewindExecutor exec) {
        RewindExecutor prev = CURRENT_FJ_EXECUTOR.get();
        CURRENT_FJ_EXECUTOR.set(exec);
        return prev;
    }

    static void popForkJoinExecutor(RewindExecutor prev) {
        if (prev == null) {
            CURRENT_FJ_EXECUTOR.remove();
        } else {
            CURRENT_FJ_EXECUTOR.set(prev);
        }
    }

    public static <T> ForkJoinTask<T> forkJoinTaskFork(ForkJoinTask<T> task) {
        if (!RewindScheduler.isActive()) {
            return task.fork();
        }
        RewindExecutor pool = CURRENT_FJ_EXECUTOR.get();
        if (pool == null) {
            pool = commonPool();
        }
        if (pool == null) {
            return task.fork();
        }
        final RewindExecutor targetPool = pool;
        targetPool.execute(() -> {
            RewindExecutor prev = pushForkJoinExecutor(targetPool);
            try {
                task.invoke();
            } catch (RewindAbortError err) {
                throw err;
            } catch (Throwable ignored) {
                Throwable recorded = task.getException();
                if (recorded instanceof RewindAbortError) {
                    throw (RewindAbortError) recorded;
                }
            } finally {
                popForkJoinExecutor(prev);
            }
        });
        return task;
    }

    public static <T> T forkJoinTaskJoin(ForkJoinTask<T> task) {
        return forkJoinTaskJoin(task, "", 0);
    }

    public static <T> T forkJoinTaskJoin(ForkJoinTask<T> task, String sourceFile, int line) {
        if (!RewindScheduler.isActive() || isMockitoMock(task)) {
            return task.join();
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || sched.liveThreadCount <= 1 || task.isDone()) {
            return task.join();
        }
        try {
            sched.awaitFuture(task, false, 0L, false, fileLoc(sourceFile, line));
        } catch (InterruptedException impossible) {
            // interruptible=false never throws InterruptedException
        }
        return task.join();
    }

    public static Executor delayedExecutor(long delay, TimeUnit unit) {
        Objects.requireNonNull(unit);
        if (!RewindScheduler.isActive()) {
            return CompletableFuture.delayedExecutor(delay, unit);
        }
        return createCooperativeDelayedExecutor(delay, unit, null);
    }

    public static Executor delayedExecutor(long delay, TimeUnit unit, Executor executor) {
        Objects.requireNonNull(unit);
        Objects.requireNonNull(executor);
        if (!RewindScheduler.isActive()) {
            return CompletableFuture.delayedExecutor(delay, unit, executor);
        }
        return createCooperativeDelayedExecutor(delay, unit, executor);
    }

    private static Executor createCooperativeDelayedExecutor(long delay, TimeUnit unit, Executor targetExecutor) {
        long delayNs = Math.max(0L, unit.toNanos(delay));
        return command -> {
            if (command == null) {
                throw new NullPointerException();
            }
            RewindScheduler sched = RewindScheduler.current();
            if (sched == null || !RewindScheduler.isActive()) {
                Executor fallback = targetExecutor != null
                        ? CompletableFuture.delayedExecutor(delay, unit, targetExecutor)
                        : CompletableFuture.delayedExecutor(delay, unit);
                fallback.execute(command);
                return;
            }
            RewindExecutor delayPool = sched.getOrCreateDelayPool();
            Runnable task = targetExecutor != null
                    ? () -> targetExecutor.execute(command)
                    : command;
            delayPool.schedule(task, delayNs, TimeUnit.NANOSECONDS);
        };
    }

    public static CompletableFuture<Void> cfRunAsync(Runnable runnable) {
        RewindExecutor pool = commonPool();
        if (pool == null) {
            return CompletableFuture.runAsync(runnable);
        }
        if (runnable == null) {
            throw new NullPointerException();
        }
        RewindCompletableFuture<Void> cf = new RewindCompletableFuture<>();
        pool.execute(() -> {
            try {
                runnable.run();
                cf.complete(null);
            } catch (RewindAbortError err) {
                cf.completeExceptionally(err);
                throw err;
            } catch (Throwable t) {
                cf.completeExceptionally(t instanceof CompletionException ? t : new CompletionException(t));
            }
        });
        return cf;
    }

    public static <U> CompletableFuture<U> cfSupplyAsync(Supplier<U> supplier) {
        RewindExecutor pool = commonPool();
        if (pool == null) {
            return CompletableFuture.supplyAsync(supplier);
        }
        if (supplier == null) {
            throw new NullPointerException();
        }
        RewindCompletableFuture<U> cf = new RewindCompletableFuture<>();
        pool.execute(() -> {
            try {
                cf.complete(supplier.get());
            } catch (RewindAbortError err) {
                cf.completeExceptionally(err);
                throw err;
            } catch (Throwable t) {
                cf.completeExceptionally(t instanceof CompletionException ? t : new CompletionException(t));
            }
        });
        return cf;
    }

    public static <T> T cfGet(CompletableFuture<T> cf) throws InterruptedException, ExecutionException {
        return cfGet(cf, "", 0);
    }

    public static <T> T cfGet(CompletableFuture<T> cf, String sourceFile, int line)
            throws InterruptedException, ExecutionException {
        if (!RewindScheduler.isActive() || cf instanceof RewindCompletableFuture || isMockitoMock(cf)) {
            return cf.get();
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || sched.liveThreadCount <= 1) {
            return cf.get();
        }
        if (Thread.interrupted()) {
            throw new InterruptedException();
        }
        if (cf.isDone()) {
            return cf.get();
        }
        final Thread waiter = Thread.currentThread();
        cf.whenComplete((v, ex) -> sched.wakeCfWaiter(waiter));
        sched.awaitCompletableFuture(cf, false, 0L, true, fileLoc(sourceFile, line));
        return cf.get();
    }

    public static <T> T cfGet(CompletableFuture<T> cf, long timeout, TimeUnit unit)
            throws InterruptedException, ExecutionException, TimeoutException {
        return cfGet(cf, timeout, unit, "", 0);
    }

    public static <T> T cfGet(CompletableFuture<T> cf, long timeout, TimeUnit unit, String sourceFile, int line)
            throws InterruptedException, ExecutionException, TimeoutException {
        if (!RewindScheduler.isActive() || cf instanceof RewindCompletableFuture || isMockitoMock(cf)) {
            return cf.get(timeout, unit);
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || (sched.liveThreadCount <= 1 && !sched.isTimeoutChaosEnabled())) {
            return cf.get(timeout, unit);
        }
        if (Thread.interrupted()) {
            throw new InterruptedException();
        }
        if (cf.isDone()) {
            return cf.get(timeout, unit);
        }
        long timeoutNs = unit.toNanos(timeout);
        if (timeoutNs <= 0L) {
            throw new TimeoutException();
        }
        final Thread waiter = Thread.currentThread();
        cf.whenComplete((v, ex) -> sched.wakeCfWaiter(waiter));
        boolean done = sched.awaitCompletableFuture(cf, true, timeoutNs, true, fileLoc(sourceFile, line));
        if (!done && !cf.isDone()) {
            throw new TimeoutException();
        }
        return cf.get();
    }

    public static <T> T cfJoin(CompletableFuture<T> cf) {
        return cfJoin(cf, "", 0);
    }

    public static <T> T cfJoin(CompletableFuture<T> cf, String sourceFile, int line) {
        if (!RewindScheduler.isActive() || cf instanceof RewindCompletableFuture || isMockitoMock(cf)) {
            return cf.join();
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || sched.liveThreadCount <= 1) {
            return cf.join();
        }
        if (cf.isDone()) {
            return cf.join();
        }
        final Thread waiter = Thread.currentThread();
        cf.whenComplete((v, ex) -> sched.wakeCfWaiter(waiter));
        try {
            sched.awaitCompletableFuture(cf, false, 0L, false, fileLoc(sourceFile, line));
        } catch (InterruptedException impossible) {
            // interruptible=false never throws InterruptedException
        }
        return cf.join();
    }

    private static final ClassValue<Boolean> CUSTOM_NON_JDK_FUTURE = new ClassValue<>() {
        @Override
        protected Boolean computeValue(Class<?> cls) {
            if (CompletableFuture.class.isAssignableFrom(cls)
                    || RewindCooperativeFuture.class.isAssignableFrom(cls)
                    || ForkJoinTask.class.isAssignableFrom(cls)
                    || cls == java.util.concurrent.FutureTask.class) {
                return Boolean.FALSE;
            }
            if (java.util.concurrent.FutureTask.class.isAssignableFrom(cls)) {
                return Boolean.valueOf(overridesFutureTaskGet(cls));
            }
            String clsName = cls.getName();
            return Boolean.valueOf(!clsName.startsWith("java.")
                    && !clsName.startsWith("javax.")
                    && !clsName.startsWith("jdk.")
                    && !clsName.startsWith("sun."));
        }
    };

    private static boolean overridesFutureTaskGet(Class<?> cls) {
        try {
            Method m0 = cls.getMethod("get");
            if (m0.getDeclaringClass() != java.util.concurrent.FutureTask.class) {
                return true;
            }
            Method m2 = cls.getMethod("get", long.class, TimeUnit.class);
            return m2.getDeclaringClass() != java.util.concurrent.FutureTask.class;
        } catch (Throwable t) {
            return true;
        }
    }

    static boolean isCustomNonJdkFuture(Future<?> future) {
        if (future == null) {
            return false;
        }
        return CUSTOM_NON_JDK_FUTURE.get(future.getClass());
    }

    public static <T> T futureGet(Future<T> future) throws InterruptedException, ExecutionException {
        return futureGet(future, "", 0);
    }

    @SuppressWarnings("unchecked")
    public static <T> T futureGet(Future<T> future, String sourceFile, int line)
            throws InterruptedException, ExecutionException {
        if (future instanceof CompletableFuture<?>) {
            return cfGet((CompletableFuture<T>) future, sourceFile, line);
        }
        if (!RewindScheduler.isActive()
                || future instanceof RewindCooperativeFuture
                || isMockitoMock(future)
                || isCustomNonJdkFuture(future)) {
            return future.get();
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || sched.liveThreadCount <= 1) {
            return future.get();
        }
        if (Thread.interrupted()) {
            throw new InterruptedException();
        }
        if (future.isDone()) {
            return future.get();
        }
        sched.awaitFuture(future, false, 0L, true, fileLoc(sourceFile, line));
        return future.get();
    }

    public static <T> T futureGet(Future<T> future, long timeout, TimeUnit unit)
            throws InterruptedException, ExecutionException, TimeoutException {
        return futureGet(future, timeout, unit, "", 0);
    }

    @SuppressWarnings("unchecked")
    public static <T> T futureGet(Future<T> future, long timeout, TimeUnit unit, String sourceFile, int line)
            throws InterruptedException, ExecutionException, TimeoutException {
        if (future instanceof CompletableFuture<?>) {
            return cfGet((CompletableFuture<T>) future, timeout, unit, sourceFile, line);
        }
        if (!RewindScheduler.isActive()
                || future instanceof RewindCooperativeFuture
                || isMockitoMock(future)
                || isCustomNonJdkFuture(future)) {
            return future.get(timeout, unit);
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || (sched.liveThreadCount <= 1 && !sched.isTimeoutChaosEnabled())) {
            return future.get(timeout, unit);
        }
        if (Thread.interrupted()) {
            throw new InterruptedException();
        }
        if (future.isDone()) {
            return future.get(timeout, unit);
        }
        long timeoutNs = unit.toNanos(timeout);
        if (timeoutNs <= 0L) {
            throw new TimeoutException();
        }
        boolean done = sched.awaitFuture(future, true, timeoutNs, true, fileLoc(sourceFile, line));
        if (!done && !future.isDone()) {
            throw new TimeoutException();
        }
        return future.get();
    }

    public static void onThreadBodyEnter() {
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onThreadBodyEnter();
        }
    }

    public static void onThreadBodyExit() {
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onThreadBodyExit();
        }
    }

    public static void onClinitEnter() {
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onClinitEnter();
        }
    }

    public static void onClinitExit() {
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onClinitExit();
        }
    }

    public static boolean lockHasQueuedThreads(java.util.concurrent.locks.ReentrantLock lock) {
        if (lock instanceof RewindReentrantLock) {
            return ((RewindReentrantLock) lock).rewindHasQueuedThreads();
        }
        return lock.hasQueuedThreads();
    }

    public static boolean lockHasQueuedThread(java.util.concurrent.locks.ReentrantLock lock, Thread thread) {
        if (lock instanceof RewindReentrantLock) {
            return ((RewindReentrantLock) lock).rewindHasQueuedThread(thread);
        }
        return lock.hasQueuedThread(thread);
    }

    public static int lockGetQueueLength(java.util.concurrent.locks.ReentrantLock lock) {
        if (lock instanceof RewindReentrantLock) {
            return ((RewindReentrantLock) lock).rewindGetQueueLength();
        }
        return lock.getQueueLength();
    }

    public static boolean semaphoreHasQueuedThreads(java.util.concurrent.Semaphore sem) {
        if (sem instanceof RewindSemaphore) {
            return ((RewindSemaphore) sem).rewindHasQueuedThreads();
        }
        return sem.hasQueuedThreads();
    }

    public static int semaphoreGetQueueLength(java.util.concurrent.Semaphore sem) {
        if (sem instanceof RewindSemaphore) {
            return ((RewindSemaphore) sem).rewindGetQueueLength();
        }
        return sem.getQueueLength();
    }

    public static int phaserGetPhase(Phaser phaser) {
        if (phaser instanceof RewindPhaser) {
            return ((RewindPhaser) phaser).rewindGetPhase();
        }
        return phaser.getPhase();
    }

    public static void socketConnect(java.net.Socket socket, java.net.SocketAddress endpoint, String sourceFile, int line)
            throws java.io.IOException {
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onNetworkIo("socket.connect", fileLoc(sourceFile, line), String.valueOf(endpoint));
            }
        }
        socket.connect(endpoint);
    }

    public static void socketConnect(java.net.Socket socket, java.net.SocketAddress endpoint, int timeout, String sourceFile, int line)
            throws java.io.IOException {
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onNetworkIo("socket.connect", fileLoc(sourceFile, line), String.valueOf(endpoint));
            }
        }
        socket.connect(endpoint, timeout);
    }

    public static boolean socketChannelConnect(
            java.nio.channels.SocketChannel channel,
            java.net.SocketAddress endpoint,
            String sourceFile,
            int line) throws java.io.IOException {
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onNetworkIo("socket.connect", fileLoc(sourceFile, line), String.valueOf(endpoint));
            }
        }
        return channel.connect(endpoint);
    }

    public static java.nio.channels.SocketChannel serverSocketChannelAccept(
            java.nio.channels.ServerSocketChannel channel,
            String sourceFile,
            int line) throws java.io.IOException {
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                String detail;
                try {
                    detail = String.valueOf(channel.getLocalAddress());
                } catch (java.io.IOException ignored) {
                    detail = String.valueOf(channel);
                }
                sched.onNetworkIo("socket.accept", fileLoc(sourceFile, line), detail);
            }
        }
        return channel.accept();
    }

    private static void restoreSoTimeout(java.net.ServerSocket server, int origTimeout) {
        try {
            server.setSoTimeout(origTimeout);
        } catch (java.net.SocketException ignored) {
            // ServerSocket may have been closed concurrently
        }
    }

    public static java.net.Socket serverSocketAccept(
            java.net.ServerSocket server,
            String sourceFile,
            int line) throws java.io.IOException {
        String loc = fileLoc(sourceFile, line);
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onNetworkIo("socket.accept", loc,
                        String.valueOf(server.getLocalSocketAddress()));
            }
        }
        if (RewindScheduler.isActive() && !isMockitoMock(server)) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null && sched.liveThreadCount > 1) {
                int origTimeout = server.getSoTimeout();
                long virtualDeadlineNs = origTimeout > 0
                        ? RewindScheduler.satAdd(sched.getVirtualTimeNs(), RewindScheduler.satMul(origTimeout, 1_000_000L))
                        : Long.MAX_VALUE;
                try {
                    while (RewindScheduler.isActive()) {
                        server.setSoTimeout(1);
                        try {
                            return server.accept();
                        } catch (java.net.SocketTimeoutException ste) {
                            restoreSoTimeout(server, origTimeout);
                            if (origTimeout > 0 && sched.getVirtualTimeNs() >= virtualDeadlineNs) {
                                throw ste;
                            }
                            if (Thread.interrupted()) {
                                Thread.currentThread().interrupt();
                                java.io.InterruptedIOException iio = new java.io.InterruptedIOException("accept interrupted");
                                iio.initCause(new InterruptedException());
                                throw iio;
                            }
                            sched.yieldForBlockingIo("socket.accept.yield", loc);
                        }
                    }
                } finally {
                    restoreSoTimeout(server, origTimeout);
                }
            }
        }
        return server.accept();
    }

    public static java.net.URLConnection urlOpenConnection(java.net.URL url, String sourceFile, int line)
            throws java.io.IOException {
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onNetworkIo("url.open", fileLoc(sourceFile, line), String.valueOf(url));
            }
        }
        return url.openConnection();
    }

    public static java.net.URLConnection urlOpenConnection(java.net.URL url, java.net.Proxy proxy, String sourceFile, int line)
            throws java.io.IOException {
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onNetworkIo("url.open", fileLoc(sourceFile, line), String.valueOf(url));
            }
        }
        return url.openConnection(proxy);
    }

    public static void onHttpSend(Object request, String sourceFile, int line) throws java.io.IOException {
        if (!RewindScheduler.isExternalBoundaryActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onNetworkIo("http.send", fileLoc(sourceFile, line), String.valueOf(request));
        }
    }

    public static DatagramChannel datagramChannelOpen(String sourceFile, int line) throws java.io.IOException {
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onNetworkIo("datagram.open", fileLoc(sourceFile, line), "");
            }
        }
        return DatagramChannel.open();
    }

    public static DatagramChannel datagramChannelOpen(ProtocolFamily family, String sourceFile, int line)
            throws java.io.IOException {
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onNetworkIo("datagram.open", fileLoc(sourceFile, line), String.valueOf(family));
            }
        }
        return DatagramChannel.open(family);
    }

    public static DatagramChannel datagramChannelBind(
            DatagramChannel ch, SocketAddress local, String sourceFile, int line) throws java.io.IOException {
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                if (local instanceof InetSocketAddress && ((InetSocketAddress) local).getPort() > 0) {
                    sched.onHardcodedPortBind(fileLoc(sourceFile, line), local, ((InetSocketAddress) local).getPort());
                } else {
                    sched.onNetworkIo("datagram.bind", fileLoc(sourceFile, line), String.valueOf(local));
                }
            }
        }
        return ch.bind(local);
    }

    public static DatagramChannel datagramChannelBind(DatagramChannel ch, SocketAddress local) throws IOException {
        return datagramChannelBind(ch, local, "", 0);
    }

    private static void auditHardcodedBind(SocketAddress addr, String sourceFile, int line) throws IOException {
        if (addr instanceof InetSocketAddress && ((InetSocketAddress) addr).getPort() > 0
                && RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onHardcodedPortBind(fileLoc(sourceFile, line), addr, ((InetSocketAddress) addr).getPort());
            }
        }
    }

    public static int auditServerSocketCtorPort(int port, InetAddress bindAddr) throws IOException {
        if (port > 0 && RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onHardcodedPortBind("", new InetSocketAddress(bindAddr, port), port);
            }
        }
        return port;
    }

    public static void socketBind(Socket socket, SocketAddress bindpoint, String sourceFile, int line)
            throws IOException {
        auditHardcodedBind(bindpoint, sourceFile, line);
        socket.bind(bindpoint);
    }

    public static void socketBind(Socket socket, SocketAddress bindpoint) throws IOException {
        socketBind(socket, bindpoint, "", 0);
    }

    public static void serverSocketBind(ServerSocket server, SocketAddress endpoint, String sourceFile, int line)
            throws IOException {
        auditHardcodedBind(endpoint, sourceFile, line);
        server.bind(endpoint);
    }

    public static void serverSocketBind(ServerSocket server, SocketAddress endpoint) throws IOException {
        serverSocketBind(server, endpoint, "", 0);
    }

    public static void serverSocketBind(
            ServerSocket server, SocketAddress endpoint, int backlog, String sourceFile, int line)
            throws IOException {
        auditHardcodedBind(endpoint, sourceFile, line);
        server.bind(endpoint, backlog);
    }

    public static void serverSocketBind(ServerSocket server, SocketAddress endpoint, int backlog) throws IOException {
        serverSocketBind(server, endpoint, backlog, "", 0);
    }

    public static ServerSocketChannel serverSocketChannelBind(
            ServerSocketChannel channel, SocketAddress local, String sourceFile, int line) throws IOException {
        auditHardcodedBind(local, sourceFile, line);
        return channel.bind(local);
    }

    public static ServerSocketChannel serverSocketChannelBind(ServerSocketChannel channel, SocketAddress local)
            throws IOException {
        return serverSocketChannelBind(channel, local, "", 0);
    }

    public static ServerSocketChannel serverSocketChannelBind(
            ServerSocketChannel channel, SocketAddress local, int backlog, String sourceFile, int line)
            throws IOException {
        auditHardcodedBind(local, sourceFile, line);
        return channel.bind(local, backlog);
    }

    public static ServerSocketChannel serverSocketChannelBind(
            ServerSocketChannel channel, SocketAddress local, int backlog) throws IOException {
        return serverSocketChannelBind(channel, local, backlog, "", 0);
    }

    public static SocketChannel socketChannelBind(
            SocketChannel channel, SocketAddress local, String sourceFile, int line) throws IOException {
        auditHardcodedBind(local, sourceFile, line);
        return channel.bind(local);
    }

    public static SocketChannel socketChannelBind(SocketChannel channel, SocketAddress local) throws IOException {
        return socketChannelBind(channel, local, "", 0);
    }

    public static InputStream socketGetInputStream(Socket socket) throws IOException {
        return socketGetInputStream(socket, "", 0);
    }

    public static InputStream socketGetInputStream(Socket socket, String sourceFile, int line) throws IOException {
        InputStream raw = socket.getInputStream();
        if (!RewindScheduler.isActive()) {
            return raw;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || !sched.isTcpPartialReadEnabled()) {
            return raw;
        }
        return new RewindPartialReadInputStream(raw, fileLoc(sourceFile, line));
    }

    public static int socketChannelRead(SocketChannel channel, ByteBuffer dst) throws IOException {
        return socketChannelRead(channel, dst, "", 0);
    }

    public static int socketChannelRead(SocketChannel channel, ByteBuffer dst, String sourceFile, int line)
            throws IOException {
        if (dst == null || !RewindScheduler.isActive()) {
            return channel.read(dst);
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || !sched.isTcpPartialReadEnabled()) {
            return channel.read(dst);
        }
        int rem = dst.remaining();
        if (rem <= 1) {
            return channel.read(dst);
        }
        int cap = sched.choosePartialReadCap(rem, fileLoc(sourceFile, line));
        if (cap >= rem) {
            return channel.read(dst);
        }
        int oldLimit = dst.limit();
        dst.limit(dst.position() + cap);
        try {
            return channel.read(dst);
        } finally {
            dst.limit(oldLimit);
        }
    }

    private static final class RewindPartialReadInputStream extends FilterInputStream {
        private final String openLoc;

        RewindPartialReadInputStream(InputStream in, String openLoc) {
            super(in);
            this.openLoc = openLoc;
        }

        @Override
        public int read(byte[] b) throws IOException {
            if (b == null) {
                throw new NullPointerException();
            }
            return read(b, 0, b.length);
        }

        @Override
        public int read(byte[] b, int off, int len) throws IOException {
            if (b == null) {
                throw new NullPointerException();
            }
            if (off < 0 || len < 0 || len > b.length - off) {
                throw new IndexOutOfBoundsException();
            }
            if (len <= 1 || !RewindScheduler.isActive()) {
                return in.read(b, off, len);
            }
            RewindScheduler sched = RewindScheduler.current();
            if (sched == null || !sched.isTcpPartialReadEnabled()) {
                return in.read(b, off, len);
            }
            int cap = sched.choosePartialReadCap(len, openLoc);
            return in.read(b, off, Math.min(len, cap));
        }
    }

    public static DatagramChannel datagramChannelConnect(
            DatagramChannel ch, SocketAddress remote, String sourceFile, int line) throws java.io.IOException {
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onNetworkIo("datagram.connect", fileLoc(sourceFile, line), String.valueOf(remote));
            }
        }
        return ch.connect(remote);
    }

    public static int datagramChannelSend(
            DatagramChannel ch, ByteBuffer src, SocketAddress target, String sourceFile, int line)
            throws java.io.IOException {
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onNetworkIo("datagram.send", fileLoc(sourceFile, line), String.valueOf(target));
            }
        }
        return ch.send(src, target);
    }

    public static SocketAddress datagramChannelReceive(
            DatagramChannel ch, ByteBuffer dst, String sourceFile, int line) throws java.io.IOException {
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                String detail;
                try {
                    detail = String.valueOf(ch.getLocalAddress());
                } catch (java.io.IOException ignored) {
                    detail = String.valueOf(ch);
                }
                sched.onNetworkIo("datagram.receive", fileLoc(sourceFile, line), detail);
            }
        }
        return ch.receive(dst);
    }

    public static Selector selectorOpen(String sourceFile, int line) throws java.io.IOException {
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onNetworkIo("selector.open", fileLoc(sourceFile, line), "");
            }
        }
        return Selector.open();
    }

    public static Selector selectorWakeup(Selector sel) {
        if (sel != null) {
            markSelectorWokenUp(sel);
        }
        return sel.wakeup();
    }

    public static int selectorSelect(Selector sel, String sourceFile, int line) throws java.io.IOException {
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onNetworkIo("selector.select", fileLoc(sourceFile, line), "");
            }
        }
        if (RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null && sched.liveThreadCount > 1) {
                return sched.cooperativeSelect(sel, null, 0L, fileLoc(sourceFile, line));
            }
        }
        return sel.select();
    }

    public static int selectorSelect(Selector sel, long timeout, String sourceFile, int line) throws java.io.IOException {
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onNetworkIo("selector.select", fileLoc(sourceFile, line), "timeout=" + timeout);
            }
        }
        if (RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null && sched.liveThreadCount > 1) {
                return sched.cooperativeSelect(sel, null, timeout, fileLoc(sourceFile, line));
            }
        }
        return sel.select(timeout);
    }

    public static int selectorSelect(Selector sel, Consumer<SelectionKey> action, String sourceFile, int line)
            throws java.io.IOException {
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onNetworkIo("selector.select", fileLoc(sourceFile, line), "");
            }
        }
        if (RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null && sched.liveThreadCount > 1) {
                return sched.cooperativeSelect(sel, action, 0L, fileLoc(sourceFile, line));
            }
        }
        return sel.select(action);
    }

    public static int selectorSelect(
            Selector sel, Consumer<SelectionKey> action, long timeout, String sourceFile, int line)
            throws java.io.IOException {
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onNetworkIo("selector.select", fileLoc(sourceFile, line), "timeout=" + timeout);
            }
        }
        if (RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null && sched.liveThreadCount > 1) {
                return sched.cooperativeSelect(sel, action, timeout, fileLoc(sourceFile, line));
            }
        }
        return sel.select(action, timeout);
    }

    public static int selectorSelectNow(Selector sel, String sourceFile, int line) throws java.io.IOException {
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onNetworkIo("selector.selectNow", fileLoc(sourceFile, line), "");
            }
        }
        return sel.selectNow();
    }

    public static int selectorSelectNow(Selector sel, Consumer<SelectionKey> action, String sourceFile, int line)
            throws java.io.IOException {
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onNetworkIo("selector.selectNow", fileLoc(sourceFile, line), "");
            }
        }
        return sel.selectNow(action);
    }

    public static Process processBuilderStart(ProcessBuilder pb, String sourceFile, int line) throws java.io.IOException {
        RewindScheduler sched = RewindScheduler.isSubprocessBoundaryActive() ? RewindScheduler.current() : null;
        String loc = fileLoc(sourceFile, line);
        String cmd = pb.command() != null ? String.join(" ", pb.command()) : "";
        if (sched != null) {
            sched.onSubprocessBefore("subprocess.spawn", loc, cmd);
        }
        Process proc = pb.start();
        if (sched != null) {
            sched.trackSubprocess(proc, loc, cmd);
        }
        return proc;
    }

    public static Process runtimeExec(Runtime runtime, String command, String sourceFile, int line)
            throws java.io.IOException {
        RewindScheduler sched = RewindScheduler.isSubprocessBoundaryActive() ? RewindScheduler.current() : null;
        String loc = fileLoc(sourceFile, line);
        if (sched != null) {
            sched.onSubprocessBefore("subprocess.spawn", loc, command);
        }
        Process proc = runtime.exec(command);
        if (sched != null) {
            sched.trackSubprocess(proc, loc, command);
        }
        return proc;
    }

    public static Process runtimeExec(Runtime runtime, String command, String[] envp, String sourceFile, int line)
            throws java.io.IOException {
        RewindScheduler sched = RewindScheduler.isSubprocessBoundaryActive() ? RewindScheduler.current() : null;
        String loc = fileLoc(sourceFile, line);
        if (sched != null) {
            sched.onSubprocessBefore("subprocess.spawn", loc, command);
        }
        Process proc = runtime.exec(command, envp);
        if (sched != null) {
            sched.trackSubprocess(proc, loc, command);
        }
        return proc;
    }

    public static Process runtimeExec(Runtime runtime, String command, String[] envp, java.io.File dir, String sourceFile, int line)
            throws java.io.IOException {
        RewindScheduler sched = RewindScheduler.isSubprocessBoundaryActive() ? RewindScheduler.current() : null;
        String loc = fileLoc(sourceFile, line);
        if (sched != null) {
            sched.onSubprocessBefore("subprocess.spawn", loc, command);
        }
        Process proc = runtime.exec(command, envp, dir);
        if (sched != null) {
            sched.trackSubprocess(proc, loc, command);
        }
        return proc;
    }

    public static Process runtimeExec(Runtime runtime, String[] cmdarray, String sourceFile, int line)
            throws java.io.IOException {
        RewindScheduler sched = RewindScheduler.isSubprocessBoundaryActive() ? RewindScheduler.current() : null;
        String loc = fileLoc(sourceFile, line);
        String cmd = cmdarray != null ? String.join(" ", cmdarray) : "";
        if (sched != null) {
            sched.onSubprocessBefore("subprocess.spawn", loc, cmd);
        }
        Process proc = runtime.exec(cmdarray);
        if (sched != null) {
            sched.trackSubprocess(proc, loc, cmd);
        }
        return proc;
    }

    public static Process runtimeExec(Runtime runtime, String[] cmdarray, String[] envp, String sourceFile, int line)
            throws java.io.IOException {
        RewindScheduler sched = RewindScheduler.isSubprocessBoundaryActive() ? RewindScheduler.current() : null;
        String loc = fileLoc(sourceFile, line);
        String cmd = cmdarray != null ? String.join(" ", cmdarray) : "";
        if (sched != null) {
            sched.onSubprocessBefore("subprocess.spawn", loc, cmd);
        }
        Process proc = runtime.exec(cmdarray, envp);
        if (sched != null) {
            sched.trackSubprocess(proc, loc, cmd);
        }
        return proc;
    }

    public static Process runtimeExec(Runtime runtime, String[] cmdarray, String[] envp, java.io.File dir, String sourceFile, int line)
            throws java.io.IOException {
        RewindScheduler sched = RewindScheduler.isSubprocessBoundaryActive() ? RewindScheduler.current() : null;
        String loc = fileLoc(sourceFile, line);
        String cmd = cmdarray != null ? String.join(" ", cmdarray) : "";
        if (sched != null) {
            sched.onSubprocessBefore("subprocess.spawn", loc, cmd);
        }
        Process proc = runtime.exec(cmdarray, envp, dir);
        if (sched != null) {
            sched.trackSubprocess(proc, loc, cmd);
        }
        return proc;
    }

    // ---- Listdir shuffle hooks ----

    public static String[] fileList(File dir) {
        return fileList(dir, "", 0);
    }

    public static String[] fileList(File dir, String sourceFile, int line) {
        String[] entries = dir.list();
        return maybeShuffleNames(entries, dir, sourceFile, line);
    }

    public static String[] fileList(File dir, FilenameFilter filter) {
        return fileList(dir, filter, "", 0);
    }

    public static String[] fileList(File dir, FilenameFilter filter, String sourceFile, int line) {
        String[] entries = dir.list(filter);
        return maybeShuffleNames(entries, dir, sourceFile, line);
    }

    private static String[] maybeShuffleNames(String[] entries, File dir, String sourceFile, int line) {
        if (entries == null || !RewindScheduler.isListdirShuffleActive()) {
            return entries;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return entries;
        }
        Arrays.sort(entries, String::compareTo);
        if (entries.length > 1) {
            sched.shuffleWithFsRng(Arrays.asList(entries), dir.getPath(), fileLoc(sourceFile, line));
        }
        return entries;
    }

    public static File[] fileListFiles(File dir) {
        return fileListFiles(dir, "", 0);
    }

    public static File[] fileListFiles(File dir, String sourceFile, int line) {
        File[] entries = dir.listFiles();
        return maybeShuffleFiles(entries, dir, sourceFile, line);
    }

    public static File[] fileListFiles(File dir, FilenameFilter filter) {
        return fileListFiles(dir, filter, "", 0);
    }

    public static File[] fileListFiles(File dir, FilenameFilter filter, String sourceFile, int line) {
        File[] entries = dir.listFiles(filter);
        return maybeShuffleFiles(entries, dir, sourceFile, line);
    }

    public static File[] fileListFiles(File dir, FileFilter filter) {
        return fileListFiles(dir, filter, "", 0);
    }

    public static File[] fileListFiles(File dir, FileFilter filter, String sourceFile, int line) {
        File[] entries = dir.listFiles(filter);
        return maybeShuffleFiles(entries, dir, sourceFile, line);
    }

    private static File[] maybeShuffleFiles(File[] entries, File dir, String sourceFile, int line) {
        if (entries == null || !RewindScheduler.isListdirShuffleActive()) {
            return entries;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return entries;
        }
        Arrays.sort(entries, Comparator.comparing(File::getName));
        if (entries.length > 1) {
            sched.shuffleWithFsRng(Arrays.asList(entries), dir.getPath(), fileLoc(sourceFile, line));
        }
        return entries;
    }

    public static Stream<Path> filesList(Path dir) throws IOException {
        return filesList(dir, "", 0);
    }

    public static Stream<Path> filesList(Path dir, String sourceFile, int line) throws IOException {
        if (!RewindScheduler.isListdirShuffleActive()) {
            return Files.list(dir);
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return Files.list(dir);
        }
        List<Path> list;
        try (Stream<Path> s = Files.list(dir)) {
            list = s.collect(Collectors.toCollection(ArrayList::new));
        }
        list.sort(Comparator.comparing(Path::toString));
        if (list.size() > 1) {
            sched.shuffleWithFsRng(list, dir.toString(), fileLoc(sourceFile, line));
        }
        return list.stream();
    }

    public static DirectoryStream<Path> filesNewDirectoryStream(Path dir) throws IOException {
        return filesNewDirectoryStream(dir, "", 0);
    }

    public static DirectoryStream<Path> filesNewDirectoryStream(Path dir, String sourceFile, int line)
            throws IOException {
        if (!RewindScheduler.isListdirShuffleActive()) {
            return Files.newDirectoryStream(dir);
        }
        try (DirectoryStream<Path> ds = Files.newDirectoryStream(dir)) {
            return shuffleDirectoryStream(ds, dir, fileLoc(sourceFile, line));
        }
    }

    public static DirectoryStream<Path> filesNewDirectoryStream(Path dir, String glob) throws IOException {
        return filesNewDirectoryStream(dir, glob, "", 0);
    }

    public static DirectoryStream<Path> filesNewDirectoryStream(Path dir, String glob, String sourceFile, int line)
            throws IOException {
        if (!RewindScheduler.isListdirShuffleActive()) {
            return Files.newDirectoryStream(dir, glob);
        }
        try (DirectoryStream<Path> ds = Files.newDirectoryStream(dir, glob)) {
            return shuffleDirectoryStream(ds, dir, fileLoc(sourceFile, line));
        }
    }

    public static DirectoryStream<Path> filesNewDirectoryStream(
            Path dir, DirectoryStream.Filter<? super Path> filter) throws IOException {
        return filesNewDirectoryStream(dir, filter, "", 0);
    }

    public static DirectoryStream<Path> filesNewDirectoryStream(
            Path dir, DirectoryStream.Filter<? super Path> filter, String sourceFile, int line) throws IOException {
        if (!RewindScheduler.isListdirShuffleActive()) {
            return Files.newDirectoryStream(dir, filter);
        }
        try (DirectoryStream<Path> ds = Files.newDirectoryStream(dir, filter)) {
            return shuffleDirectoryStream(ds, dir, fileLoc(sourceFile, line));
        }
    }

    private static DirectoryStream<Path> shuffleDirectoryStream(
            DirectoryStream<Path> ds, Path dir, String loc) {
        List<Path> list = new ArrayList<>();
        for (Path p : ds) {
            list.add(p);
        }
        list.sort(Comparator.comparing(Path::toString));
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && list.size() > 1) {
            sched.shuffleWithFsRng(list, dir.toString(), loc);
        }
        List<Path> immutable = Collections.unmodifiableList(list);
        return new DirectoryStream<>() {
            private boolean iteratorReturned = false;
            private boolean closed = false;

            @Override
            public Iterator<Path> iterator() {
                if (closed) {
                    throw new IllegalStateException("DirectoryStream is closed");
                }
                if (iteratorReturned) {
                    throw new IllegalStateException("Iterator already obtained");
                }
                iteratorReturned = true;
                return immutable.iterator();
            }

            @Override
            public void close() {
                closed = true;
            }
        };
    }

    // ---- Hermetic FS hooks ----

    private static void auditFs(String op, Path path, String sourceFile, int line) {
        if (path != null && RewindScheduler.isHermeticFsActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.auditFsAccess(op, path, fileLoc(sourceFile, line));
            }
        }
    }

    private static void auditFs(String op, File file, String sourceFile, int line) {
        if (file != null && RewindScheduler.isHermeticFsActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                try {
                    sched.auditFsAccess(op, file.toPath(), fileLoc(sourceFile, line));
                } catch (InvalidPathException ignored) {
                }
            }
        }
    }

    public static String auditFsReadPath(String name) {
        if (name != null && RewindScheduler.isHermeticFsActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                try {
                    sched.auditFsAccess("fs.read", Path.of(name), "");
                } catch (InvalidPathException ignored) {
                }
            }
        }
        return name;
    }

    public static File auditFsReadFile(File file) {
        auditFs("fs.read", file, "", 0);
        return file;
    }

    public static String auditFsWritePath(String name) {
        if (name != null && RewindScheduler.isHermeticFsActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                try {
                    sched.auditFsAccess("fs.write", Path.of(name), "");
                } catch (InvalidPathException ignored) {
                }
            }
        }
        return name;
    }

    public static File auditFsWriteFile(File file) {
        auditFs("fs.write", file, "", 0);
        return file;
    }

    public static String auditFsRandomAccess(String name, String mode) {
        if (name != null && RewindScheduler.isHermeticFsActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                String op = (mode != null && mode.contains("w")) ? "fs.write" : "fs.read";
                try {
                    sched.auditFsAccess(op, Path.of(name), "");
                } catch (InvalidPathException ignored) {
                }
            }
        }
        return name;
    }

    public static File auditFsRandomAccess(File file, String mode) {
        String op = (mode != null && mode.contains("w")) ? "fs.write" : "fs.read";
        auditFs(op, file, "", 0);
        return file;
    }

    private static String openOptionsOp(OpenOption[] options) {
        if (options != null) {
            for (OpenOption opt : options) {
                if (isWriteOption(opt)) {
                    return "fs.write";
                }
            }
        }
        return "fs.read";
    }

    private static String openOptionsOp(Set<? extends OpenOption> options) {
        if (options != null) {
            for (OpenOption opt : options) {
                if (isWriteOption(opt)) {
                    return "fs.write";
                }
            }
        }
        return "fs.read";
    }

    private static boolean isWriteOption(OpenOption opt) {
        return opt == StandardOpenOption.WRITE
                || opt == StandardOpenOption.APPEND
                || opt == StandardOpenOption.CREATE
                || opt == StandardOpenOption.CREATE_NEW
                || opt == StandardOpenOption.TRUNCATE_EXISTING
                || opt == StandardOpenOption.DELETE_ON_CLOSE;
    }

    public static boolean fileCreateNewFile(File f) throws IOException {
        return fileCreateNewFile(f, "", 0);
    }

    public static boolean fileCreateNewFile(File f, String sourceFile, int line) throws IOException {
        auditFs("fs.write", f, sourceFile, line);
        return f.createNewFile();
    }

    public static boolean fileMkdir(File f) {
        return fileMkdir(f, "", 0);
    }

    public static boolean fileMkdir(File f, String sourceFile, int line) {
        auditFs("fs.mkdir", f, sourceFile, line);
        return f.mkdir();
    }

    public static boolean fileMkdirs(File f) {
        return fileMkdirs(f, "", 0);
    }

    public static boolean fileMkdirs(File f, String sourceFile, int line) {
        auditFs("fs.mkdir", f, sourceFile, line);
        return f.mkdirs();
    }

    public static boolean fileDelete(File f) {
        return fileDelete(f, "", 0);
    }

    public static boolean fileDelete(File f, String sourceFile, int line) {
        auditFs("fs.delete", f, sourceFile, line);
        return f.delete();
    }

    public static boolean fileRenameTo(File src, File dest) {
        return fileRenameTo(src, dest, "", 0);
    }

    public static boolean fileRenameTo(File src, File dest, String sourceFile, int line) {
        auditFs("fs.delete", src, sourceFile, line);
        auditFs("fs.write", dest, sourceFile, line);
        return src.renameTo(dest);
    }

    public static FileChannel fileChannelOpen(Path path, OpenOption[] options) throws IOException {
        return fileChannelOpen(path, options, "", 0);
    }

    public static FileChannel fileChannelOpen(Path path, OpenOption[] options, String sourceFile, int line)
            throws IOException {
        auditFs(openOptionsOp(options), path, sourceFile, line);
        return FileChannel.open(path, options);
    }

    public static FileChannel fileChannelOpen(
            Path path, Set<? extends OpenOption> options, FileAttribute<?>[] attrs) throws IOException {
        return fileChannelOpen(path, options, attrs, "", 0);
    }

    public static FileChannel fileChannelOpen(
            Path path, Set<? extends OpenOption> options, FileAttribute<?>[] attrs, String sourceFile, int line)
            throws IOException {
        auditFs(openOptionsOp(options), path, sourceFile, line);
        return FileChannel.open(path, options, attrs);
    }

    public static String filesReadString(Path path) throws IOException {
        return filesReadString(path, "", 0);
    }

    public static String filesReadString(Path path, String sourceFile, int line) throws IOException {
        auditFs("fs.read", path, sourceFile, line);
        return Files.readString(path);
    }

    public static String filesReadString(Path path, Charset cs) throws IOException {
        return filesReadString(path, cs, "", 0);
    }

    public static String filesReadString(Path path, Charset cs, String sourceFile, int line) throws IOException {
        auditFs("fs.read", path, sourceFile, line);
        return Files.readString(path, cs);
    }

    public static byte[] filesReadAllBytes(Path path) throws IOException {
        return filesReadAllBytes(path, "", 0);
    }

    public static byte[] filesReadAllBytes(Path path, String sourceFile, int line) throws IOException {
        auditFs("fs.read", path, sourceFile, line);
        return Files.readAllBytes(path);
    }

    public static List<String> filesReadAllLines(Path path) throws IOException {
        return filesReadAllLines(path, "", 0);
    }

    public static List<String> filesReadAllLines(Path path, String sourceFile, int line) throws IOException {
        auditFs("fs.read", path, sourceFile, line);
        return Files.readAllLines(path);
    }

    public static List<String> filesReadAllLines(Path path, Charset cs) throws IOException {
        return filesReadAllLines(path, cs, "", 0);
    }

    public static List<String> filesReadAllLines(Path path, Charset cs, String sourceFile, int line)
            throws IOException {
        auditFs("fs.read", path, sourceFile, line);
        return Files.readAllLines(path, cs);
    }

    public static Stream<String> filesLines(Path path) throws IOException {
        return filesLines(path, "", 0);
    }

    public static Stream<String> filesLines(Path path, String sourceFile, int line) throws IOException {
        auditFs("fs.read", path, sourceFile, line);
        return Files.lines(path);
    }

    public static Stream<String> filesLines(Path path, Charset cs) throws IOException {
        return filesLines(path, cs, "", 0);
    }

    public static Stream<String> filesLines(Path path, Charset cs, String sourceFile, int line) throws IOException {
        auditFs("fs.read", path, sourceFile, line);
        return Files.lines(path, cs);
    }

    public static BufferedReader filesNewBufferedReader(Path path) throws IOException {
        return filesNewBufferedReader(path, "", 0);
    }

    public static BufferedReader filesNewBufferedReader(Path path, String sourceFile, int line) throws IOException {
        auditFs("fs.read", path, sourceFile, line);
        return Files.newBufferedReader(path);
    }

    public static BufferedReader filesNewBufferedReader(Path path, Charset cs) throws IOException {
        return filesNewBufferedReader(path, cs, "", 0);
    }

    public static BufferedReader filesNewBufferedReader(Path path, Charset cs, String sourceFile, int line)
            throws IOException {
        auditFs("fs.read", path, sourceFile, line);
        return Files.newBufferedReader(path, cs);
    }

    public static InputStream filesNewInputStream(Path path, OpenOption[] options) throws IOException {
        return filesNewInputStream(path, options, "", 0);
    }

    public static InputStream filesNewInputStream(Path path, OpenOption[] options, String sourceFile, int line)
            throws IOException {
        auditFs("fs.read", path, sourceFile, line);
        return Files.newInputStream(path, options);
    }

    public static SeekableByteChannel filesNewByteChannel(Path path, OpenOption[] options) throws IOException {
        return filesNewByteChannel(path, options, "", 0);
    }

    public static SeekableByteChannel filesNewByteChannel(
            Path path, OpenOption[] options, String sourceFile, int line) throws IOException {
        auditFs(openOptionsOp(options), path, sourceFile, line);
        return Files.newByteChannel(path, options);
    }

    public static SeekableByteChannel filesNewByteChannel(
            Path path, Set<? extends OpenOption> options, FileAttribute<?>[] attrs) throws IOException {
        return filesNewByteChannel(path, options, attrs, "", 0);
    }

    public static SeekableByteChannel filesNewByteChannel(
            Path path, Set<? extends OpenOption> options, FileAttribute<?>[] attrs, String sourceFile, int line)
            throws IOException {
        auditFs(openOptionsOp(options), path, sourceFile, line);
        return Files.newByteChannel(path, options, attrs);
    }

    public static Path filesWriteString(Path path, CharSequence csq, OpenOption[] options) throws IOException {
        return filesWriteString(path, csq, options, "", 0);
    }

    public static Path filesWriteString(
            Path path, CharSequence csq, OpenOption[] options, String sourceFile, int line) throws IOException {
        auditFs("fs.write", path, sourceFile, line);
        return Files.writeString(path, csq, options);
    }

    public static Path filesWriteString(Path path, CharSequence csq, Charset cs, OpenOption[] options)
            throws IOException {
        return filesWriteString(path, csq, cs, options, "", 0);
    }

    public static Path filesWriteString(
            Path path, CharSequence csq, Charset cs, OpenOption[] options, String sourceFile, int line)
            throws IOException {
        auditFs("fs.write", path, sourceFile, line);
        return Files.writeString(path, csq, cs, options);
    }

    public static Path filesWrite(Path path, byte[] bytes, OpenOption[] options) throws IOException {
        return filesWrite(path, bytes, options, "", 0);
    }

    public static Path filesWrite(Path path, byte[] bytes, OpenOption[] options, String sourceFile, int line)
            throws IOException {
        auditFs("fs.write", path, sourceFile, line);
        return Files.write(path, bytes, options);
    }

    public static Path filesWrite(
            Path path, Iterable<? extends CharSequence> lines, OpenOption[] options) throws IOException {
        return filesWrite(path, lines, options, "", 0);
    }

    public static Path filesWrite(
            Path path, Iterable<? extends CharSequence> lines, OpenOption[] options, String sourceFile, int line)
            throws IOException {
        auditFs("fs.write", path, sourceFile, line);
        return Files.write(path, lines, options);
    }

    public static Path filesWrite(
            Path path, Iterable<? extends CharSequence> lines, Charset cs, OpenOption[] options) throws IOException {
        return filesWrite(path, lines, cs, options, "", 0);
    }

    public static Path filesWrite(
            Path path, Iterable<? extends CharSequence> lines, Charset cs, OpenOption[] options,
            String sourceFile, int line) throws IOException {
        auditFs("fs.write", path, sourceFile, line);
        return Files.write(path, lines, cs, options);
    }

    public static BufferedWriter filesNewBufferedWriter(Path path, OpenOption[] options) throws IOException {
        return filesNewBufferedWriter(path, options, "", 0);
    }

    public static BufferedWriter filesNewBufferedWriter(
            Path path, OpenOption[] options, String sourceFile, int line) throws IOException {
        auditFs("fs.write", path, sourceFile, line);
        return Files.newBufferedWriter(path, options);
    }

    public static BufferedWriter filesNewBufferedWriter(
            Path path, Charset cs, OpenOption[] options) throws IOException {
        return filesNewBufferedWriter(path, cs, options, "", 0);
    }

    public static BufferedWriter filesNewBufferedWriter(
            Path path, Charset cs, OpenOption[] options, String sourceFile, int line) throws IOException {
        auditFs("fs.write", path, sourceFile, line);
        return Files.newBufferedWriter(path, cs, options);
    }

    public static OutputStream filesNewOutputStream(Path path, OpenOption[] options) throws IOException {
        return filesNewOutputStream(path, options, "", 0);
    }

    public static OutputStream filesNewOutputStream(
            Path path, OpenOption[] options, String sourceFile, int line) throws IOException {
        auditFs("fs.write", path, sourceFile, line);
        return Files.newOutputStream(path, options);
    }

    public static Path filesCreateFile(Path path, FileAttribute<?>[] attrs) throws IOException {
        return filesCreateFile(path, attrs, "", 0);
    }

    public static Path filesCreateFile(Path path, FileAttribute<?>[] attrs, String sourceFile, int line)
            throws IOException {
        auditFs("fs.write", path, sourceFile, line);
        return Files.createFile(path, attrs);
    }

    public static Path filesCreateDirectory(Path path, FileAttribute<?>[] attrs) throws IOException {
        return filesCreateDirectory(path, attrs, "", 0);
    }

    public static Path filesCreateDirectory(Path path, FileAttribute<?>[] attrs, String sourceFile, int line)
            throws IOException {
        auditFs("fs.mkdir", path, sourceFile, line);
        return Files.createDirectory(path, attrs);
    }

    public static Path filesCreateDirectories(Path path, FileAttribute<?>[] attrs) throws IOException {
        return filesCreateDirectories(path, attrs, "", 0);
    }

    public static Path filesCreateDirectories(Path path, FileAttribute<?>[] attrs, String sourceFile, int line)
            throws IOException {
        auditFs("fs.mkdir", path, sourceFile, line);
        return Files.createDirectories(path, attrs);
    }

    public static void filesDelete(Path path) throws IOException {
        filesDelete(path, "", 0);
    }

    public static void filesDelete(Path path, String sourceFile, int line) throws IOException {
        auditFs("fs.delete", path, sourceFile, line);
        Files.delete(path);
    }

    public static boolean filesDeleteIfExists(Path path) throws IOException {
        return filesDeleteIfExists(path, "", 0);
    }

    public static boolean filesDeleteIfExists(Path path, String sourceFile, int line) throws IOException {
        auditFs("fs.delete", path, sourceFile, line);
        return Files.deleteIfExists(path);
    }

    public static Path filesCopy(Path source, Path target, CopyOption[] options) throws IOException {
        return filesCopy(source, target, options, "", 0);
    }

    public static Path filesCopy(Path source, Path target, CopyOption[] options, String sourceFile, int line)
            throws IOException {
        auditFs("fs.read", source, sourceFile, line);
        auditFs("fs.write", target, sourceFile, line);
        return Files.copy(source, target, options);
    }

    public static long filesCopy(InputStream in, Path target, CopyOption[] options) throws IOException {
        return filesCopy(in, target, options, "", 0);
    }

    public static long filesCopy(InputStream in, Path target, CopyOption[] options, String sourceFile, int line)
            throws IOException {
        auditFs("fs.write", target, sourceFile, line);
        return Files.copy(in, target, options);
    }

    public static long filesCopy(Path source, OutputStream out) throws IOException {
        return filesCopy(source, out, "", 0);
    }

    public static long filesCopy(Path source, OutputStream out, String sourceFile, int line) throws IOException {
        auditFs("fs.read", source, sourceFile, line);
        return Files.copy(source, out);
    }

    public static Path filesMove(Path source, Path target, CopyOption[] options) throws IOException {
        return filesMove(source, target, options, "", 0);
    }

    public static Path filesMove(Path source, Path target, CopyOption[] options, String sourceFile, int line)
            throws IOException {
        auditFs("fs.delete", source, sourceFile, line);
        auditFs("fs.write", target, sourceFile, line);
        return Files.move(source, target, options);
    }

    public static Object methodInvoke(Method method, Object target, Object[] args)
            throws IllegalAccessException, IllegalArgumentException, InvocationTargetException {
        if (RewindScheduler.isActive() && method != null && method.getDeclaringClass() == Executors.class) {
            Class<?>[] params = method.getParameterTypes();
            String name = method.getName();
            if (isInterceptedExecutorsFactory(name, params)) {
                int actualLen = args == null ? 0 : args.length;
                if (actualLen != params.length) {
                    throw new IllegalArgumentException("wrong number of arguments");
                }
                return invokeExecutorsFactory(name, params, args);
            }
        }
        return method.invoke(target, args);
    }

    private static boolean isInterceptedExecutorsFactory(String name, Class<?>[] params) {
        switch (name) {
            case "newCachedThreadPool":
            case "newSingleThreadExecutor":
            case "newSingleThreadScheduledExecutor":
                return params.length == 0 || (params.length == 1 && params[0] == ThreadFactory.class);
            case "newFixedThreadPool":
            case "newScheduledThreadPool":
                return (params.length == 1 && params[0] == int.class)
                        || (params.length == 2 && params[0] == int.class && params[1] == ThreadFactory.class);
            case "newVirtualThreadPerTaskExecutor":
            case "defaultThreadFactory":
            case "privilegedThreadFactory":
                return params.length == 0;
            case "newThreadPerTaskExecutor":
                return params.length == 1 && params[0] == ThreadFactory.class;
            default:
                return false;
        }
    }

    private static int unboxIntArg(Object arg) {
        if (arg instanceof Integer) return (Integer) arg;
        if (arg instanceof Short) return (Short) arg;
        if (arg instanceof Byte) return (Byte) arg;
        if (arg instanceof Character) return (Character) arg;
        throw new IllegalArgumentException("argument type mismatch");
    }

    private static ThreadFactory checkThreadFactoryArg(Object arg) {
        if (arg != null && !(arg instanceof ThreadFactory)) {
            throw new IllegalArgumentException("argument type mismatch");
        }
        return (ThreadFactory) arg;
    }

    private static Object invokeExecutorsFactory(String name, Class<?>[] params, Object[] args)
            throws InvocationTargetException {
        int nThreads = 0;
        ThreadFactory tf = null;
        if (params.length == 1) {
            if (params[0] == int.class) {
                nThreads = unboxIntArg(args[0]);
            } else {
                tf = checkThreadFactoryArg(args[0]);
            }
        } else if (params.length == 2) {
            nThreads = unboxIntArg(args[0]);
            tf = checkThreadFactoryArg(args[1]);
        }
        try {
            switch (name) {
                case "newCachedThreadPool":
                    return params.length == 0 ? newCachedThreadPool() : newCachedThreadPool(tf);
                case "newFixedThreadPool":
                    return params.length == 1 ? newFixedThreadPool(nThreads) : newFixedThreadPool(nThreads, tf);
                case "newSingleThreadExecutor":
                    return params.length == 0 ? newSingleThreadExecutor() : newSingleThreadExecutor(tf);
                case "newScheduledThreadPool":
                    return params.length == 1 ? newScheduledThreadPool(nThreads) : newScheduledThreadPool(nThreads, tf);
                case "newSingleThreadScheduledExecutor":
                    return params.length == 0 ? newSingleThreadScheduledExecutor() : newSingleThreadScheduledExecutor(tf);
                case "newVirtualThreadPerTaskExecutor":
                    return newVirtualThreadPerTaskExecutor();
                case "newThreadPerTaskExecutor":
                    return newThreadPerTaskExecutor(tf);
                case "defaultThreadFactory":
                    return defaultThreadFactory();
                case "privilegedThreadFactory":
                    return privilegedThreadFactory();
                default:
                    throw new AssertionError("unreachable: " + name);
            }
        } catch (RewindAbortError err) {
            throw err;
        } catch (Throwable t) {
            throw new InvocationTargetException(t);
        }
    }

    static String captureUserCallerLoc() {
        return USER_CALLER_WALKER.walk(frames -> frames
                .filter(f -> {
                    String cls = f.getClassName();
                    return (!cls.startsWith("dev.rewind.rt.") || cls.endsWith("Test") || cls.contains("Test$"))
                            && !cls.startsWith("java.")
                            && !cls.startsWith("jdk.")
                            && !cls.startsWith("sun.");
                })
                .findFirst()
                .map(f -> {
                    String file = f.getFileName();
                    int line = f.getLineNumber();
                    if (file != null && !file.isEmpty()) {
                        return line > 0 ? file + ":" + line : file;
                    }
                    return f.getClassName() + (line > 0 ? ":" + line : "");
                })
                .orElse(""));
    }

    public static void onServerSocketCreated(ServerSocket sock) {
        if (sock == null || !RewindScheduler.isCheckResourceLeaksActive()) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.registerServerSocketForLeakCheck(sock, captureUserCallerLoc());
        }
    }

    @SuppressWarnings("unchecked")
    public static void threadLocalSet(ThreadLocal<?> tl, Object value, String sourceFile, int line) {
        ((ThreadLocal<Object>) tl).set(value);
        if (RewindScheduler.isCheckResourceLeaksActive()) {
            IdentityHashMap<ThreadLocal<?>, String> map = WORKER_TASK_TLS.get();
            if (map != null && tl != WORKER_TASK_TLS) {
                map.put(tl, fileLoc(sourceFile, line));
            }
        }
    }

    public static void threadLocalRemove(ThreadLocal<?> tl) {
        tl.remove();
        if (RewindScheduler.isCheckResourceLeaksActive()) {
            IdentityHashMap<ThreadLocal<?>, String> map = WORKER_TASK_TLS.get();
            if (map != null) {
                map.remove(tl);
            }
        }
    }

    public static void onWorkerTaskBegin() {
        if (RewindScheduler.isCheckResourceLeaksActive()) {
            WORKER_TASK_TLS.set(new IdentityHashMap<>());
        }
    }

    public static void onWorkerTaskEnd() {
        if (!RewindScheduler.isCheckResourceLeaksActive()) {
            WORKER_TASK_TLS.remove();
            return;
        }
        try {
            IdentityHashMap<ThreadLocal<?>, String> map = WORKER_TASK_TLS.get();
            if (map != null && !map.isEmpty()) {
                RewindScheduler sched = RewindScheduler.current();
                if (sched != null) {
                    for (Map.Entry<ThreadLocal<?>, String> e : map.entrySet()) {
                        ThreadLocal<?> tl = e.getKey();
                        String loc = e.getValue();
                        String tlDesc = tl != null ? tl.getClass().getName() : "ThreadLocal";
                        sched.recordWorkerThreadLocalLeak(loc, tlDesc);
                    }
                }
            }
        } finally {
            WORKER_TASK_TLS.remove();
        }
    }
}
