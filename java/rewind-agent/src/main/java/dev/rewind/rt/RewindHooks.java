package dev.rewind.rt;

import java.lang.ref.ReferenceQueue;
import java.lang.ref.WeakReference;
import java.lang.reflect.Method;
import java.net.ProtocolFamily;
import java.net.SocketAddress;
import java.nio.ByteBuffer;
import java.nio.channels.DatagramChannel;
import java.nio.channels.SelectionKey;
import java.nio.channels.Selector;
import java.time.Clock;
import java.time.Instant;
import java.time.LocalDate;
import java.time.LocalDateTime;
import java.time.OffsetDateTime;
import java.time.ZoneId;
import java.time.ZoneOffset;
import java.time.ZonedDateTime;
import java.util.Collections;
import java.util.HashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Objects;
import java.util.Random;
import java.util.TimeZone;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Executor;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.ForkJoinPool;
import java.util.concurrent.ForkJoinTask;
import java.util.concurrent.Future;
import java.util.concurrent.Phaser;
import java.util.concurrent.ScheduledExecutorService;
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

/**
 * Static hook methods called by ASM-instrumented user/test bytecode.
 * Bootstrap-loaded (java.base dependencies only).
 */
public final class RewindHooks {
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
        if (sched == null || sched.liveThreadCount <= 1) return;
        sched.checkStep(normalizeLoc(owner, sourceFile, line), op);
    }

    public static void onFieldAccess(String owner, String name, boolean isWrite, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || sched.liveThreadCount <= 1) return;
        sched.onFieldAccess(owner, name, isWrite, normalizeLoc(owner, sourceFile, line));
    }

    public static void onAtomicAccess(String owner, String methodName, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onAtomicAccess(owner, methodName, fileLoc(sourceFile, line));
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
        if (sched == null || sched.liveThreadCount <= 1) {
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
        if (sched == null || sched.liveThreadCount <= 1) {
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
                sched.onNetworkIo("datagram.bind", fileLoc(sourceFile, line), String.valueOf(local));
            }
        }
        return ch.bind(local);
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
        RewindScheduler sched = RewindScheduler.isExternalBoundaryActive() ? RewindScheduler.current() : null;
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
        RewindScheduler sched = RewindScheduler.isExternalBoundaryActive() ? RewindScheduler.current() : null;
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
        RewindScheduler sched = RewindScheduler.isExternalBoundaryActive() ? RewindScheduler.current() : null;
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
        RewindScheduler sched = RewindScheduler.isExternalBoundaryActive() ? RewindScheduler.current() : null;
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
        RewindScheduler sched = RewindScheduler.isExternalBoundaryActive() ? RewindScheduler.current() : null;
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
        RewindScheduler sched = RewindScheduler.isExternalBoundaryActive() ? RewindScheduler.current() : null;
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
        RewindScheduler sched = RewindScheduler.isExternalBoundaryActive() ? RewindScheduler.current() : null;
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
}
