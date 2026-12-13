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
import java.io.PrintStream;
import java.io.PrintWriter;
import java.lang.ref.Reference;
import java.lang.ref.ReferenceQueue;
import java.lang.ref.WeakReference;
import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.lang.reflect.InvocationHandler;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.lang.reflect.Modifier;
import java.lang.reflect.Proxy;
import java.math.BigDecimal;
import java.math.BigInteger;
import java.net.BindException;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.ProtocolFamily;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.SocketAddress;
import java.nio.ByteBuffer;
import java.nio.channels.Channel;
import java.nio.channels.DatagramChannel;
import java.nio.channels.FileChannel;
import java.nio.channels.SeekableByteChannel;
import java.nio.channels.SelectionKey;
import java.nio.channels.Selector;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.nio.charset.Charset;
import java.nio.charset.StandardCharsets;
import java.nio.file.CopyOption;
import java.nio.file.DirectoryStream;
import java.nio.file.Files;
import java.nio.file.InvalidPathException;
import java.nio.file.LinkOption;
import java.nio.file.OpenOption;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.StandardOpenOption;
import java.nio.file.attribute.FileAttribute;
import java.nio.file.attribute.FileTime;
import java.security.SecureRandom;
import java.time.Clock;
import java.time.Duration;
import java.time.Instant;
import java.time.LocalDate;
import java.time.LocalDateTime;
import java.time.OffsetDateTime;
import java.time.ZoneId;
import java.time.ZoneOffset;
import java.time.ZonedDateTime;
import java.util.AbstractCollection;
import java.util.AbstractSet;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Calendar;
import java.util.Collection;
import java.util.Collections;
import java.util.Comparator;
import java.util.Date;
import java.util.HashMap;
import java.util.HashSet;
import java.util.IdentityHashMap;
import java.util.Iterator;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.NoSuchElementException;
import java.util.Objects;
import java.util.Properties;
import java.util.Random;
import java.util.ServiceLoader;
import java.util.Set;
import java.util.TimeZone;
import java.util.UUID;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.Callable;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Executor;
import java.util.concurrent.ExecutorCompletionService;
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
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.locks.Condition;
import java.util.concurrent.locks.LockSupport;
import java.util.concurrent.locks.ReentrantLock;
import java.util.function.BiConsumer;
import java.util.function.Consumer;
import java.util.function.DoubleConsumer;
import java.util.function.IntConsumer;
import java.util.function.LongConsumer;
import java.util.function.Supplier;
import java.util.stream.Collectors;
import java.util.stream.DoubleStream;
import java.util.stream.IntStream;
import java.util.stream.LongStream;
import java.util.stream.Stream;

/**
 * Static hook methods called by ASM-instrumented user/test bytecode.
 * Bootstrap-loaded (java.base dependencies only).
 */
public final class RewindHooks {
    public static volatile boolean STALE_READS_ACTIVE = false;

    private RewindHooks() {}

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
    private static final AtomicLong TEST_ENGINE_EXECUTE_HOOK_COUNT = new AtomicLong(0L);
    private static final AtomicLong PARENT_RUNNER_RUN_LEAF_HOOK_COUNT = new AtomicLong(0L);

    static boolean isMockitoMock(Object obj) {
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

    static Method resolveMethod(Class<?> owner, String name, Class<?>... params) {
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


    public static void clearSession() {
        synchronized (SELECTOR_LOCK) {
            SELECTOR_WAKEUPS.clear();
            expungeStaleSelectorsLocked();
        }
        synchronized (TIMER_TASK_LOCK) {
            TIMER_TASKS.clear();
            expungeStaleTimerTasksLocked();
        }
        CURRENT_FJ_EXECUTOR.remove();
        WORKER_TASK_TLS.remove();
        LOOP_TICKS.remove();
        RewindLoc.clear();
    }

    public static String normalizeLoc(String owner, String sourceFile, int line) {
        return RewindLoc.normalizeLoc(owner, sourceFile, line);
    }

    public static String fileLoc(String sourceFile, int line) {
        return RewindLoc.fileLoc(sourceFile, line);
    }

    private static String resolveCallerLoc(String sourceFile, int line) {
        if ((sourceFile != null && !sourceFile.isEmpty()) || line > 0) {
            return fileLoc(sourceFile, line);
        }
        return captureUserCallerLoc();
    }

    public static void onStep(String owner, String sourceFile, int line, String op) {
        if (Thread.currentThread() == RewindScheduler.FAST_SINGLE_THREAD) return;
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return;
        if (!sched.canFastSkipSingleThreadStep()) {
            sched.checkStep(normalizeLoc(owner, sourceFile, line), op);
        } else if (sched.isGcChaosEnabled()) {
            sched.maybeTriggerGcChaos(normalizeLoc(owner, sourceFile, line));
        }
    }

    public static void onObservationPoint(String op, String loc) {
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return;
        sched.onObservationPoint(loc != null ? loc : "", op != null ? op : "");
    }

    public static void onObservationPoint(String detail, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return;
        sched.onObservationPoint(RewindLoc.fileLoc(sourceFile, line), detail != null ? detail : "");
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
        if (Thread.currentThread() == RewindScheduler.FAST_SINGLE_THREAD) return;
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || sched.canFastSkipSingleThreadFieldAccess()) {
            return;
        }
        sched.onFieldAccess(target, owner, name, isWrite, isVolatile, normalizeLoc(owner, sourceFile, line));
    }

    // --- Reflective field invalidation bitmap/set ---

    public static volatile boolean ANY_FIELD_INVALIDATED = false;
    private static volatile boolean ALL_FIELDS_INVALIDATED = false;
    private static final ConcurrentHashMap<String, Boolean> INVALIDATED_FIELDS = new ConcurrentHashMap<>();

    private static String normalizeFieldKey(String ownerInternalName, String fieldName) {
        String owner = ownerInternalName != null ? ownerInternalName.replace('.', '/') : "";
        String name = fieldName != null ? fieldName : "";
        return owner + "#" + name;
    }

    public static void invalidateField(String ownerInternalName, String fieldName) {
        boolean added = INVALIDATED_FIELDS.put(normalizeFieldKey(ownerInternalName, fieldName), Boolean.TRUE) == null;
        ANY_FIELD_INVALIDATED = true;
        if (added) {
            INVALIDATION_GENERATION.incrementAndGet();
        }
    }

    public static void invalidateAllFields() {
        ALL_FIELDS_INVALIDATED = true;
        ANY_FIELD_INVALIDATED = true;
        INVALIDATION_GENERATION.incrementAndGet();
    }

    private static final java.util.concurrent.atomic.AtomicLong INVALIDATION_GENERATION =
            new java.util.concurrent.atomic.AtomicLong();
    private static volatile Object[] invalidationFingerprintCache;

    /**
     * Fingerprint of the invalidated-field state for transform cache keys: equal for equal sets
     * regardless of invalidation order, different for different sets ("none", "all", or count:hash).
     */
    public static String invalidatedFieldsFingerprint() {
        if (!ANY_FIELD_INVALIDATED) {
            return "none";
        }
        long gen = INVALIDATION_GENERATION.get();
        Object[] cached = invalidationFingerprintCache;
        if (cached != null && ((Long) cached[0]).longValue() == gen) {
            return (String) cached[1];
        }
        String fp;
        if (ALL_FIELDS_INVALIDATED) {
            fp = "all";
        } else {
            String[] keys = INVALIDATED_FIELDS.keySet().toArray(new String[0]);
            java.util.Arrays.sort(keys);
            StringBuilder sb = new StringBuilder().append(keys.length).append(':');
            try {
                java.security.MessageDigest md = java.security.MessageDigest.getInstance("SHA-256");
                for (String k : keys) {
                    md.update(k.getBytes(java.nio.charset.StandardCharsets.UTF_8));
                    md.update((byte) '\n');
                }
                byte[] d = md.digest();
                for (int i = 0; i < 12; i++) {
                    sb.append(Character.forDigit((d[i] >>> 4) & 0xF, 16)).append(Character.forDigit(d[i] & 0xF, 16));
                }
            } catch (java.security.NoSuchAlgorithmException e) {
                sb.append(Integer.toHexString(java.util.Arrays.hashCode(keys)));
            }
            fp = sb.toString();
        }
        invalidationFingerprintCache = new Object[] {Long.valueOf(gen), fp};
        return fp;
    }

    public static boolean isFieldInvalidated(String ownerInternalName, String fieldName) {
        if (!ANY_FIELD_INVALIDATED) {
            return false;
        }
        if (ALL_FIELDS_INVALIDATED) {
            return true;
        }
        return INVALIDATED_FIELDS.containsKey(normalizeFieldKey(ownerInternalName, fieldName));
    }

    public static void resetInvalidatedFieldsForTest() {
        ANY_FIELD_INVALIDATED = false;
        ALL_FIELDS_INVALIDATED = false;
        INVALIDATED_FIELDS.clear();
        INVALIDATION_GENERATION.incrementAndGet();
    }

    public static void onFieldSetAccessible(Field field, boolean flag) {
        if (flag && field != null) {
            invalidateField(field.getDeclaringClass().getName().replace('.', '/'), field.getName());
        }
    }

    public static void onReflectiveFieldWrite(Field field, Object target, String sourceFile, int line) {
        if (field == null) {
            return;
        }
        String owner = field.getDeclaringClass().getName().replace('.', '/');
        String name = field.getName();
        invalidateField(owner, name);
        onFieldAccess(
                target != null ? target : owner,
                owner,
                name,
                true,
                Modifier.isVolatile(field.getModifiers()),
                sourceFile,
                line);
    }

    public static void onLookupFindSetter(Class<?> refc, String name) {
        if (refc != null && name != null) {
            invalidateField(refc.getName().replace('.', '/'), name);
        }
    }

    public static void onUnsafePutField(Object target, long offset) {
        if (target == null) {
            return;
        }
        invalidateAllFields();
        if (Thread.currentThread() == RewindScheduler.FAST_SINGLE_THREAD || !RewindScheduler.isActive()) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || sched.canFastSkipSingleThreadFieldAccess()) {
            return;
        }
        String owner = target.getClass().getName().replace('.', '/');
        sched.onFieldAccess(target, owner, "unsafe@" + offset, true, false, "");
    }

    // --- Dense siteId table and fast hooks ---

    private static final class SiteInfo {
        final String owner;
        final String name;
        final String loc;

        SiteInfo(String owner, String name, String loc) {
            this.owner = owner;
            this.name = name;
            this.loc = loc;
        }
    }

    private static final Object SITE_LOCK = new Object();
    private static volatile SiteInfo[] SITES = new SiteInfo[512];
    private static int SITE_COUNT = 0;
    private static final ConcurrentHashMap<String, Integer> SITE_DEDUP = new ConcurrentHashMap<>();
    private static final ThreadLocal<int[]> LOOP_TICKS = ThreadLocal.withInitial(() -> new int[1]);

    public static int registerSite(String owner, String name, String sourceFile, int line) {
        String safeOwner = owner != null ? owner : "";
        String safeName = name != null ? name : "";
        String safeSource = sourceFile != null ? sourceFile : "";
        String key = safeOwner + "|" + safeName + "|" + safeSource + "|" + line;
        Integer existing = SITE_DEDUP.get(key);
        if (existing != null) {
            return existing.intValue();
        }
        synchronized (SITE_LOCK) {
            existing = SITE_DEDUP.get(key);
            if (existing != null) {
                return existing.intValue();
            }
            int id = SITE_COUNT++;
            String loc = normalizeLoc(safeOwner, safeSource, line);
            SiteInfo info = new SiteInfo(safeOwner, safeName, loc);
            SiteInfo[] arr = SITES;
            if (id >= arr.length) {
                SiteInfo[] grown = Arrays.copyOf(arr, arr.length * 2);
                grown[id] = info;
                SITES = grown;
            } else {
                arr[id] = info;
            }
            SITE_DEDUP.put(key, Integer.valueOf(id));
            return id;
        }
    }

    private static SiteInfo getSite(int siteId) {
        if (siteId < 0) {
            return null;
        }
        SiteInfo[] arr = SITES;
        return siteId < arr.length ? arr[siteId] : null;
    }

    public static void onFieldAccessSite(Object target, int siteId, boolean isWrite, boolean isVolatile) {
        if (Thread.currentThread() == RewindScheduler.FAST_SINGLE_THREAD) return;
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || sched.canFastSkipSingleThreadFieldAccess()) {
            return;
        }
        SiteInfo s = getSite(siteId);
        if (s == null) {
            return;
        }
        sched.onFieldAccess(target, s.owner, s.name, isWrite, isVolatile, s.loc);
    }

    public static void beforeArrayRead(Object arrayRef, int index, int siteId) {
        if (Thread.currentThread() == RewindScheduler.FAST_SINGLE_THREAD) return;
        if (!RewindScheduler.isActive() || arrayRef == null) return;
        SiteInfo s = getSite(siteId);
        beforeArrayRead(arrayRef, index, s != null ? s.loc : "");
    }

    public static void beforeArrayRead(Object arrayRef, int index, String loc) {
        if (Thread.currentThread() == RewindScheduler.FAST_SINGLE_THREAD) return;
        if (!RewindScheduler.isActive() || arrayRef == null) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return;
        sched.onArrayAccess(arrayRef, index, false, loc != null ? loc : "");
    }

    public static void beforeArrayWrite(Object arrayRef, int index, int siteId) {
        if (Thread.currentThread() == RewindScheduler.FAST_SINGLE_THREAD) return;
        if (!RewindScheduler.isActive() || arrayRef == null) return;
        SiteInfo s = getSite(siteId);
        beforeArrayWrite(arrayRef, index, s != null ? s.loc : "");
    }

    public static void beforeArrayWrite(Object arrayRef, int index, String loc) {
        if (Thread.currentThread() == RewindScheduler.FAST_SINGLE_THREAD) return;
        if (!RewindScheduler.isActive() || arrayRef == null) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return;
        sched.onArrayAccess(arrayRef, index, true, loc != null ? loc : "");
    }

    public static void onLoopBackEdge(int siteId) {
        onLoopBackEdgeInternal(siteId, null);
    }

    public static void onLoopBackEdge(String loc) {
        onLoopBackEdgeInternal(-1, loc != null ? loc : "");
    }

    private static void onLoopBackEdgeInternal(int siteId, String explicitLoc) {
        if (Thread.currentThread() == RewindScheduler.FAST_SINGLE_THREAD || !RewindScheduler.isActive()) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return;
        }
        int[] tick = LOOP_TICKS.get();
        int count = ++tick[0];
        boolean gcChaos = sched.isGcChaosEnabled();
        if (!gcChaos && (count & 31) != 0) {
            return;
        }
        String loc;
        if (explicitLoc != null) {
            loc = explicitLoc;
        } else {
            SiteInfo s = getSite(siteId);
            loc = s != null ? s.loc : "";
        }
        // Fast path debits the iterations since the last sample against max_steps (A2:TIME-02).
        if (!sched.canFastSkipSingleThreadLoopBackEdge(gcChaos ? 1 : 32, loc)) {
            if ((count & 31) == 0) {
                sched.checkStep(loc, "loop.backedge");
            } else if (gcChaos) {
                sched.maybeTriggerGcChaos(loc);
            }
        } else if (gcChaos) {
            sched.maybeTriggerGcChaos(loc);
        }
    }

    public static void onSurgicalPoint(String siteKey, int roleCode) {
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onSurgicalPoint(siteKey, roleCode);
        }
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
        if ((!STALE_READS_ACTIVE && !RewindScheduler.isDetectRacesActive()) || !RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onAtomicAfter(target, methodName, succeeded);
        }
    }

    public static void onVarHandleAccess(String owner, String methodName, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onWeakMemOpAccess("varhandle.", owner, methodName, fileLoc(sourceFile, line));
        }
    }

    public static boolean shouldInjectWeakCasBefore(String owner, String methodName, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            return false;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return false;
        }
        String prefix = (owner != null && owner.contains("VarHandle")) ? "varhandle." : "atomic.";
        String loc = fileLoc(sourceFile, line);
        sched.onWeakMemOpAccess(prefix, owner, methodName, loc);
        Object targetSentinel = owner != null ? owner : RewindHooks.class;
        return sched.shouldInjectWeakCasFailure(targetSentinel, prefix, methodName, loc);
    }

    public static void onAtomicTarget(Object target, String owner, String methodName, String sourceFile, int line) {
        if (target == null || methodName == null || !RewindScheduler.isDetectCheckThenActEnabled()) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return;
        }
        boolean isWrite;
        boolean isAtomicRmw;
        if ("get".equals(methodName) || "getPlain".equals(methodName)
                || "getAcquire".equals(methodName) || "getOpaque".equals(methodName)
                || "getVolatile".equals(methodName)) {
            isWrite = false;
            isAtomicRmw = false;
        } else if ("set".equals(methodName) || "lazySet".equals(methodName)
                || "setPlain".equals(methodName) || "setOpaque".equals(methodName)
                || "setRelease".equals(methodName) || "setVolatile".equals(methodName)) {
            isWrite = true;
            isAtomicRmw = false;
        } else if ("compareAndSet".equals(methodName)
                || methodName.startsWith("weakCompareAndSet")
                || methodName.startsWith("compareAndExchange")
                || methodName.startsWith("getAnd")
                || methodName.endsWith("AndGet")) {
            isWrite = true;
            isAtomicRmw = true;
        } else {
            return;
        }
        sched.onAtomicCheckThenAct(target, methodName, isWrite, isAtomicRmw, fileLoc(sourceFile, line));
    }

    public static void varHandleRecordWrite(
            Object vh, Object target, Object oldVal, Object boxedVal, String methodName,
            boolean establishHb, String sourceFile, int line) {
        String opName = (methodName != null && !methodName.isEmpty()) ? methodName : "set";
        Object keyTarget = target != null ? target : vh;
        onVarHandleAccess("java/lang/invoke/VarHandle", opName, sourceFile, line);
        onAtomicTarget(keyTarget, "java/lang/invoke/VarHandle", opName, sourceFile, line);
        if ((!STALE_READS_ACTIVE && !(establishHb && RewindScheduler.isDetectRacesActive()))
                || !RewindScheduler.isActive() || keyTarget == null) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            String fieldId = "vh#" + identityHashCode(vh);
            sched.recordWeakWrite(
                    keyTarget, fieldId, oldVal, boxedVal,
                    establishHb, fileLoc(sourceFile, line));
        }
    }

    public static Object varHandleMaybeStaleObject(
            Object vh, Object target, Object actualVal, boolean establishHb, String sourceFile, int line) {
        String opName = establishHb ? "getVolatile" : "get";
        Object keyTarget = target != null ? target : vh;
        onVarHandleAccess("java/lang/invoke/VarHandle", opName, sourceFile, line);
        onAtomicTarget(keyTarget, "java/lang/invoke/VarHandle", opName, sourceFile, line);
        if ((!STALE_READS_ACTIVE && !(establishHb && RewindScheduler.isDetectRacesActive()))
                || !RewindScheduler.isActive() || keyTarget == null) {
            return actualVal;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return actualVal;
        }
        String fieldId = "vh#" + identityHashCode(vh);
        return sched.maybeStaleWeakRead(keyTarget, fieldId, actualVal, establishHb, fileLoc(sourceFile, line));
    }

    public static int varHandleMaybeStaleInt(
            Object vh, Object target, int actualVal, boolean establishHb, String sourceFile, int line) {
        Object res = varHandleMaybeStaleObject(vh, target, Integer.valueOf(actualVal), establishHb, sourceFile, line);
        return res instanceof Integer ? (Integer) res : actualVal;
    }

    public static long varHandleMaybeStaleLong(
            Object vh, Object target, long actualVal, boolean establishHb, String sourceFile, int line) {
        Object res = varHandleMaybeStaleObject(vh, target, Long.valueOf(actualVal), establishHb, sourceFile, line);
        return res instanceof Long ? (Long) res : actualVal;
    }

    public static boolean varHandleMaybeStaleBoolean(
            Object vh, Object target, boolean actualVal, boolean establishHb, String sourceFile, int line) {
        Object res = varHandleMaybeStaleObject(vh, target, Boolean.valueOf(actualVal), establishHb, sourceFile, line);
        return res instanceof Boolean ? (Boolean) res : actualVal;
    }

    public static void varHandleFence(String fenceName, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onVarHandleFence(fenceName, fileLoc(sourceFile, line));
        }
    }

    public static void enterJdkMonitorCallback() {
        if (!RewindScheduler.isActive()) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.enterJdkMonitorCallback();
        }
    }

    public static void exitJdkMonitorCallback() {
        if (!RewindScheduler.isActive()) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.exitJdkMonitorCallback();
        }
    }

    public static void printStreamPrint(PrintStream ps, Object x) {
        enterJdkMonitorCallback();
        try {
            ps.print(x);
        } finally {
            exitJdkMonitorCallback();
        }
    }

    public static void printStreamPrintln(PrintStream ps, Object x) {
        enterJdkMonitorCallback();
        try {
            ps.println(x);
        } finally {
            exitJdkMonitorCallback();
        }
    }

    public static PrintStream printStreamPrintf(PrintStream ps, String format, Object... args) {
        enterJdkMonitorCallback();
        try {
            return ps.printf(format, args);
        } finally {
            exitJdkMonitorCallback();
        }
    }

    public static PrintStream printStreamPrintf(
            PrintStream ps, Locale l, String format, Object... args) {
        enterJdkMonitorCallback();
        try {
            return ps.printf(l, format, args);
        } finally {
            exitJdkMonitorCallback();
        }
    }

    public static PrintStream printStreamFormat(PrintStream ps, String format, Object... args) {
        enterJdkMonitorCallback();
        try {
            return ps.format(format, args);
        } finally {
            exitJdkMonitorCallback();
        }
    }

    public static PrintStream printStreamFormat(
            PrintStream ps, Locale l, String format, Object... args) {
        enterJdkMonitorCallback();
        try {
            return ps.format(l, format, args);
        } finally {
            exitJdkMonitorCallback();
        }
    }

    public static void printWriterPrint(PrintWriter pw, Object x) {
        enterJdkMonitorCallback();
        try {
            pw.print(x);
        } finally {
            exitJdkMonitorCallback();
        }
    }

    public static void printWriterPrintln(PrintWriter pw, Object x) {
        enterJdkMonitorCallback();
        try {
            pw.println(x);
        } finally {
            exitJdkMonitorCallback();
        }
    }

    public static PrintWriter printWriterPrintf(PrintWriter pw, String format, Object... args) {
        enterJdkMonitorCallback();
        try {
            return pw.printf(format, args);
        } finally {
            exitJdkMonitorCallback();
        }
    }

    public static PrintWriter printWriterPrintf(
            PrintWriter pw, Locale l, String format, Object... args) {
        enterJdkMonitorCallback();
        try {
            return pw.printf(l, format, args);
        } finally {
            exitJdkMonitorCallback();
        }
    }

    public static PrintWriter printWriterFormat(PrintWriter pw, String format, Object... args) {
        enterJdkMonitorCallback();
        try {
            return pw.format(format, args);
        } finally {
            exitJdkMonitorCallback();
        }
    }

    public static PrintWriter printWriterFormat(
            PrintWriter pw, Locale l, String format, Object... args) {
        enterJdkMonitorCallback();
        try {
            return pw.format(l, format, args);
        } finally {
            exitJdkMonitorCallback();
        }
    }

    public static void arraysSort(Object[] a) {
        enterJdkMonitorCallback();
        try {
            Arrays.sort(a);
        } finally {
            exitJdkMonitorCallback();
        }
    }

    public static void arraysSort(Object[] a, int fromIndex, int toIndex) {
        enterJdkMonitorCallback();
        try {
            Arrays.sort(a, fromIndex, toIndex);
        } finally {
            exitJdkMonitorCallback();
        }
    }

    public static <T> void arraysSort(T[] a, Comparator<? super T> c) {
        enterJdkMonitorCallback();
        try {
            Arrays.sort(a, c);
        } finally {
            exitJdkMonitorCallback();
        }
    }

    public static <T> void arraysSort(T[] a, int fromIndex, int toIndex, Comparator<? super T> c) {
        enterJdkMonitorCallback();
        try {
            Arrays.sort(a, fromIndex, toIndex, c);
        } finally {
            exitJdkMonitorCallback();
        }
    }

    public static <T> void arraysParallelSort(T[] a, Comparator<? super T> c) {
        enterJdkMonitorCallback();
        try {
            if (RewindScheduler.isActive()) {
                Arrays.sort(a, c);
            } else {
                Arrays.parallelSort(a, c);
            }
        } finally {
            exitJdkMonitorCallback();
        }
    }

    public static <T> void arraysParallelSort(
            T[] a, int fromIndex, int toIndex, Comparator<? super T> c) {
        enterJdkMonitorCallback();
        try {
            if (RewindScheduler.isActive()) {
                Arrays.sort(a, fromIndex, toIndex, c);
            } else {
                Arrays.parallelSort(a, fromIndex, toIndex, c);
            }
        } finally {
            exitJdkMonitorCallback();
        }
    }

    public static <T extends Comparable<? super T>> void collectionsSort(
            List<T> list, String sourceFile, int line) {
        enterJdkMonitorCallback();
        try {
            RewindCollectionHooks.listSort(list, null, sourceFile, line);
        } finally {
            exitJdkMonitorCallback();
        }
    }

    public static <T> void collectionsSort(
            List<T> list, Comparator<? super T> c, String sourceFile, int line) {
        enterJdkMonitorCallback();
        try {
            RewindCollectionHooks.listSort(list, c, sourceFile, line);
        } finally {
            exitJdkMonitorCallback();
        }
    }

    /*
     * Monitors. Instrumented code keeps the physical JVM monitor (F-JVMSEM-03): a MONITORENTER site becomes
     * `ref = monitorEnterRef(obj); MONITORENTER ref` and its exit `monitorExit(obj); MONITOREXIT ref` (or
     * `MONITOREXIT monitorExitRef(obj)` when the transformer cannot pair the sites statically). `ref` is `obj`
     * itself unless the active scheduler models the acquisition for a managed thread; then it is a private,
     * never-contended per-thread token, so the virtual monitor stays the source of truth for scheduling and the
     * thread can never block physically behind another managed thread. Known gap: a managed thread inside a
     * session holds the token, not the object's real monitor.
     */
    private static final ThreadLocal<Object> MONITOR_TOKEN = new ThreadLocal<>();
    /** Real wait slice for an unmanaged thread in an active session (its notifier may be a managed thread). */
    private static final long UNMANAGED_WAIT_SLICE_MS = 10L;

    private static Object monitorToken() {
        Object t = MONITOR_TOKEN.get();
        if (t == null) {
            t = new Object();
            MONITOR_TOKEN.set(t);
        }
        return t;
    }

    /** True while the current thread is inside a block it entered as a managed thread of a (possibly ended) session. */
    private static boolean holdsMonitorToken() {
        Object t = MONITOR_TOKEN.get();
        return t != null && Thread.holdsLock(t);
    }

    /** Returns the reference the caller must lock with MONITORENTER (see the comment above). */
    public static Object monitorEnterRef(Object obj, String sourceFile, int line) {
        if (obj == null) {
            throw new NullPointerException("Cannot enter synchronized block on null");
        }
        if (!RewindScheduler.isActive()) {
            return obj;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && sched.monitorEnter(obj, fileLoc(sourceFile, line))) {
            return monitorToken();
        }
        return obj;
    }

    /** Virtual acquisition only (no physical monitor); used by tests and direct callers. */
    public static void monitorEnter(Object obj, String sourceFile, int line) {
        if (obj == null) {
            throw new NullPointerException("Cannot enter synchronized block on null");
        }
        if (!RewindScheduler.isActive()) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.monitorEnter(obj, fileLoc(sourceFile, line));
        }
    }

    /**
     * Virtual release, emitted before the physical MONITOREXIT. A no-op when the scheduler is inactive or the
     * thread does not virtually own {@code obj}; never throws for non-ownership.
     */
    public static void monitorExit(Object obj, String sourceFile, int line) {
        if (obj == null) {
            throw new NullPointerException("Cannot exit synchronized block on null");
        }
        if (!RewindScheduler.isActive()) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.monitorExit(obj, fileLoc(sourceFile, line));
        }
    }

    /**
     * Exit for sites the transformer could not pair: performs the virtual release and returns the reference to
     * unlock with MONITOREXIT. Stateless: the token if the virtual monitor was released or the thread holds the
     * token but not {@code obj}, else {@code obj} (whose MONITOREXIT reports any real ownership error).
     */
    public static Object monitorExitRef(Object obj, String sourceFile, int line) {
        if (obj == null) {
            throw new NullPointerException("Cannot exit synchronized block on null");
        }
        if (RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null && sched.monitorExit(obj, fileLoc(sourceFile, line))) {
                return monitorToken();
            }
        }
        if (Thread.holdsLock(obj)) {
            return obj;
        }
        Object t = MONITOR_TOKEN.get();
        return (t != null && Thread.holdsLock(t)) ? t : obj;
    }

    private static void realWait(Object obj, long timeoutMs, int nanos) throws InterruptedException {
        try {
            if (timeoutMs == 0L && nanos == 0) {
                obj.wait();
            } else {
                obj.wait(timeoutMs, nanos);
            }
        } catch (IllegalMonitorStateException e) {
            // Inside a block entered during a session that has since ended: behave as a spurious wakeup.
            if (!holdsMonitorToken()) {
                throw e;
            }
            if (Thread.interrupted()) {
                throw new InterruptedException();
            }
        }
    }

    private static void realNotify(Object obj, boolean all) {
        try {
            if (all) {
                obj.notifyAll();
            } else {
                obj.notify();
            }
        } catch (IllegalMonitorStateException e) {
            if (!holdsMonitorToken()) {
                throw e;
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
        if (!RewindScheduler.isActive()) {
            realWait(obj, timeoutMs, nanos);
            return;
        }
        if (timeoutMs < 0 || nanos < 0 || nanos > 999999) {
            throw new IllegalArgumentException("Invalid wait timeout");
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            realWait(obj, timeoutMs, nanos);
            return;
        }
        if (!sched.objectWait(obj, timeoutMs, nanos, fileLoc(sourceFile, line)) && Thread.holdsLock(obj)) {
            // Unmanaged thread holding the real monitor: its notifier may be a managed thread that only
            // notifies the virtual monitor, so wait in bounded real slices (a spurious wakeup is legal).
            long sliceMs = (timeoutMs == 0L && nanos == 0) ? UNMANAGED_WAIT_SLICE_MS
                    : Math.min(UNMANAGED_WAIT_SLICE_MS, Math.max(1L, timeoutMs));
            obj.wait(sliceMs);
        }
    }

    public static void objectNotify(Object obj, String sourceFile, int line) {
        objectNotify(obj, false, sourceFile, line);
    }

    public static void objectNotifyAll(Object obj, String sourceFile, int line) {
        objectNotify(obj, true, sourceFile, line);
    }

    private static void objectNotify(Object obj, boolean all, String sourceFile, int line) {
        if (obj == null) {
            throw new NullPointerException();
        }
        if (!RewindScheduler.isActive()) {
            realNotify(obj, all);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            realNotify(obj, all);
            return;
        }
        if (!sched.objectNotify(obj, all, fileLoc(sourceFile, line)) && Thread.holdsLock(obj)) {
            realNotify(obj, all);
        }
    }

    public static void threadJoin(Thread target, String sourceFile, int line) throws InterruptedException {
        if (!RewindScheduler.isActive()) {
            target.join();
            return;
        }
        checkJoinArgs(target, 0L, 0);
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
        checkJoinArgs(target, millis, 0);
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
        checkJoinArgs(target, millis, nanos);
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.joinThread(target, millis, nanos, fileLoc(sourceFile, line));
        }
    }

    /** Thread.join's own argument checks, in its order, for the scheduler path (A1:BC-05 audit). */
    private static void checkJoinArgs(Thread target, long millis, int nanos) {
        if (target == null) {
            throw new NullPointerException();
        }
        if (millis < 0) {
            throw new IllegalArgumentException("timeout value is negative");
        }
        if (nanos < 0 || nanos > 999999) {
            throw new IllegalArgumentException("nanosecond timeout value out of range");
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
            RewindSpinWait.onSpinWait();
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
        // getId() is overridable: an override is what the program asked for, active or not (A1:BC-07).
        if (!RewindScheduler.isActive() || OVERRIDES_THREAD_GET_ID.get(target.getClass())) {
            return target.getId();
        }
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.getThreadId(target) : target.getId();
    }

    /**
     * Rewrite target for the final {@code Thread.threadId()} (JDK 19+): never dispatches to a subclass
     * {@code getId()} override; active sessions keep the deterministic session id of managed threads (A1:BC-07).
     */
    public static long threadThreadId(Thread target) {
        if (target == null) {
            throw new NullPointerException();
        }
        if (!RewindScheduler.isActive()) {
            return realThreadId(target);
        }
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.getThreadId(target) : realThreadId(target);
    }

    private static final ClassValue<Boolean> OVERRIDES_THREAD_GET_ID = new ClassValue<Boolean>() {
        @Override
        protected Boolean computeValue(Class<?> cls) {
            try {
                return cls.getMethod("getId").getDeclaringClass() != Thread.class;
            } catch (NoSuchMethodException | SecurityException ignored) {
                return false;
            }
        }
    };

    private static final class ThreadIdHandle {
        static final java.lang.invoke.MethodHandle MH = resolve();

        private static java.lang.invoke.MethodHandle resolve() {
            try {
                return java.lang.invoke.MethodHandles.publicLookup().findVirtual(Thread.class, "threadId",
                        java.lang.invoke.MethodType.methodType(long.class));
            } catch (Throwable absentBeforeJdk19) {
                return null;
            }
        }
    }

    /** The real thread id: {@code Thread.threadId()} where it exists (final), else the JDK's own {@code getId()}. */
    static long realThreadId(Thread target) {
        java.lang.invoke.MethodHandle mh = ThreadIdHandle.MH;
        if (mh != null) {
            try {
                return (long) mh.invokeExact(target);
            } catch (RuntimeException | Error e) {
                throw e;
            } catch (Throwable t) {
                throw new IllegalStateException(t);
            }
        }
        return target.getId();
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
        if (!RewindScheduler.isActive()) {
            return invokeBuilderThread(builder, THREAD_BUILDER_UNSTARTED_METHOD, "unstarted", task);
        }
        // The template is created only to read the builder's settings and is never started. It consumes the
        // builder's name counter exactly once, and its name is reused, so the counter advances as without the agent.
        Thread template = null;
        try {
            template = invokeBuilderThread(builder, THREAD_BUILDER_UNSTARTED_METHOD, "unstarted", NOOP_RUNNABLE);
        } catch (Throwable ignored) {
        }
        boolean isVirtual = template != null
                ? threadIsVirtual(template)
                : builder.getClass().getName().contains("VirtualThread");
        return rewindThreadFromTemplate(template, task, isVirtual);
    }

    private static Thread invokeBuilderThread(Object builder, Method ifaceMethod, String name, Runnable task) {
        try {
            Method m = resolveBuilderMethod(builder, ifaceMethod, name, Runnable.class);
            return (Thread) m.invoke(builder, task);
        } catch (Throwable t) {
            Throwable cause = t.getCause() != null ? t.getCause() : t;
            if (cause instanceof RuntimeException) throw (RuntimeException) cause;
            if (cause instanceof Error) throw (Error) cause;
            throw new RuntimeException(cause);
        }
    }

    /**
     * The managed RewindThread standing in for a Thread.Builder product: name, thread group, priority, daemon and an
     * explicitly set uncaught-exception handler come from the unstarted template (A1:BC-08). Not carried: stack size
     * and inheritInheritableThreadLocals(false) (no Java 8 API to construct a thread without inherited values).
     */
    private static RewindThread rewindThreadFromTemplate(Thread template, Runnable task, boolean isVirtual) {
        if (template == null) {
            RewindThread rt = new RewindThread(task);
            rt.setDaemon(isVirtual);
            rt.setVirtualFlag(isVirtual);
            return rt;
        }
        RewindThread rt = new RewindThread(isVirtual ? null : template.getThreadGroup(), task, template.getName());
        rt.setDaemon(isVirtual || template.isDaemon());
        if (!isVirtual && rt.getPriority() != template.getPriority()) {
            rt.setPriority(template.getPriority());
        }
        Thread.UncaughtExceptionHandler ueh = template.getUncaughtExceptionHandler();
        if (ueh != null && ueh != template.getThreadGroup()) {
            rt.setUncaughtExceptionHandler(ueh);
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
            return rewindThreadFromTemplate(template, r, isVirtual);
        };
    }

    public static boolean threadHoldsLock(Object obj) {
        if (obj == null) {
            throw new NullPointerException();
        }
        if (!RewindScheduler.isActive()) {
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
        if (sched == null) return System.nanoTime();
        long val = sched.nanoTime();
        sched.recordClockReadForFragileAndManifest("System.nanoTime", val, true, false);
        return val;
    }

    public static long currentTimeMillis() {
        if (!RewindScheduler.isActive()) return System.currentTimeMillis();
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return System.currentTimeMillis();
        long val = sched.currentTimeMillis();
        sched.recordClockReadForFragileAndManifest("System.currentTimeMillis", val, false, true);
        return val;
    }

    public static Instant instantNow() {
        if (!RewindScheduler.isActive()) return Instant.now();
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return Instant.now();
        Instant inst = sched.currentInstant();
        sched.recordClockReadForFragileAndManifest("Instant.now", inst.toEpochMilli(), false, true);
        return inst;
    }

    public static int lcmp(long a, long b) {
        if (RewindScheduler.isFragileAssertsEnabled()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.recordFragileTimingCompare(a, b, RewindLoc.consume());
            }
        }
        return Long.compare(a, b);
    }

    public static int durationCompareTo(Duration a, Duration b) {
        if (RewindScheduler.isFragileAssertsEnabled() && a != null && b != null) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                try {
                    sched.recordFragileTimingCompare(a.toNanos(), b.toNanos(), RewindLoc.consume());
                } catch (ArithmeticException ignored) {
                }
            }
        }
        return a.compareTo(b);
    }

    public static String getenv(String name) {
        String val = System.getenv(name);
        if (RewindScheduler.isManifestActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.recordEnvReadForManifest(name, val);
            }
        }
        return val;
    }

    public static Map<String, String> getenv() {
        Map<String, String> map = System.getenv();
        if (RewindScheduler.isManifestActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.recordEnvReadForManifest("*", "size=" + map.size());
            }
        }
        return map;
    }

    public static String getProperty(String key) {
        String val = System.getProperty(key);
        if (RewindScheduler.isManifestActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.recordSysPropReadForManifest(key, val);
            }
        }
        return val;
    }

    public static String getProperty(String key, String def) {
        String val = System.getProperty(key, def);
        if (RewindScheduler.isManifestActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.recordSysPropReadForManifest(key, val);
            }
        }
        return val;
    }

    public static Properties getProperties() {
        Properties props = System.getProperties();
        if (RewindScheduler.isManifestActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.recordSysPropReadForManifest("*", "size=" + props.size());
            }
        }
        return props;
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
        if (r == null) {
            throw new NullPointerException();
        }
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

    private static void recordEntropyManifest(long count) {
        if (RewindScheduler.MANIFEST_ACTIVE && RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.recordEntropyReadForManifest(count);
            }
        }
    }

    public static long nextUserSeed() {
        if (!RewindScheduler.isActive()) return System.nanoTime();
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return System.nanoTime();
        recordEntropyManifest(1L);
        return sched.nextUserSeed();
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
        if (sched == null) return tlr.nextInt();
        recordEntropyManifest(1L);
        return (int) sched.nextUserLong();
    }

    public static int tlrNextInt(ThreadLocalRandom tlr, int bound) {
        if (!RewindScheduler.isActive()) return tlr.nextInt(bound);
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return tlr.nextInt(bound);
        recordEntropyManifest(1L);
        return sched.nextUserInt(bound);
    }

    public static int tlrNextInt(ThreadLocalRandom tlr, int origin, int bound) {
        if (!RewindScheduler.isActive()) return tlr.nextInt(origin, bound);
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return tlr.nextInt(origin, bound);
        recordEntropyManifest(1L);
        return origin + sched.nextUserInt(bound - origin);
    }

    public static long tlrNextLong(ThreadLocalRandom tlr) {
        if (!RewindScheduler.isActive()) return tlr.nextLong();
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return tlr.nextLong();
        recordEntropyManifest(1L);
        return sched.nextUserLong();
    }

    public static long tlrNextLong(ThreadLocalRandom tlr, long bound) {
        if (!RewindScheduler.isActive()) return tlr.nextLong(bound);
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return tlr.nextLong(bound);
        recordEntropyManifest(1L);
        return sched.nextUserLongBound(bound);
    }

    public static double tlrNextDouble(ThreadLocalRandom tlr) {
        if (!RewindScheduler.isActive()) return tlr.nextDouble();
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return tlr.nextDouble();
        recordEntropyManifest(1L);
        return sched.nextUserDouble();
    }

    public static boolean tlrNextBoolean(ThreadLocalRandom tlr) {
        if (!RewindScheduler.isActive()) return tlr.nextBoolean();
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return tlr.nextBoolean();
        recordEntropyManifest(1L);
        return (sched.nextUserLong() & 1L) != 0L;
    }

    public static double mathRandom() {
        if (!RewindScheduler.isActive()) return Math.random();
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return Math.random();
        recordEntropyManifest(1L);
        return sched.nextUserDouble();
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

    private static final Method CLASS_IS_RECORD_METHOD = resolveMethod(Class.class, "isRecord");

    private static final ClassValue<Boolean> FAST_PURE_HASH_CLASS = new ClassValue<Boolean>() {
        @Override
        protected Boolean computeValue(Class<?> cls) {
            if (cls == String.class
                    || cls == Boolean.class
                    || cls == Byte.class
                    || cls == Short.class
                    || cls == Character.class
                    || cls == Integer.class
                    || cls == Long.class
                    || cls == Float.class
                    || cls == Double.class
                    || cls == BigInteger.class
                    || cls == BigDecimal.class
                    || cls == UUID.class) {
                return Boolean.TRUE;
            }
            if (CLASS_IS_RECORD_METHOD != null) {
                try {
                    if (Boolean.TRUE.equals(CLASS_IS_RECORD_METHOD.invoke(cls))) {
                        return Boolean.TRUE;
                    }
                } catch (Throwable ignored) {
                }
            }
            return Boolean.FALSE;
        }
    };

    private static final ClassValue<Boolean> USES_OBJECT_HASH_CODE = new ClassValue<Boolean>() {
        @Override
        protected Boolean computeValue(Class<?> cls) {
            try {
                return cls.getMethod("hashCode").getDeclaringClass() == Object.class;
            } catch (NoSuchMethodException | SecurityException ignored) {
                return false;
            }
        }
    };

    public static int objectHashCode(Object obj) {
        if (obj == null) return 0;
        if (obj instanceof String) {
            return obj.hashCode();
        }
        if (FAST_PURE_HASH_CLASS.get(obj.getClass())) {
            return obj.hashCode();
        }
        if (RewindScheduler.isActive() && USES_OBJECT_HASH_CODE.get(obj.getClass())) {
            return identityHashCode(obj);
        }
        return obj.hashCode();
    }

    /**
     * Rewrite target for {@code INVOKEVIRTUAL/INVOKEINTERFACE x.hashCode()} and {@code Object::hashCode} handles:
     * like {@link #objectHashCode(Object)}, but a null receiver throws NullPointerException as the original
     * instruction does ({@code objectHashCode} keeps {@code Objects.hashCode(null) == 0}) (A1:BC-05).
     */
    public static int receiverHashCode(Object obj) {
        if (obj == null) {
            throw new NullPointerException();
        }
        return objectHashCode(obj);
    }

    /** Rewrite target for {@code INVOKESPECIAL Object.hashCode()}: null receiver throws NPE (A1:BC-05). */
    public static int receiverIdentityHashCode(Object obj) {
        if (obj == null) {
            throw new NullPointerException();
        }
        return identityHashCode(obj);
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
        recordEntropyManifest(1L);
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
        if (sr == null || bytes == null) {
            throw new NullPointerException();
        }
        recordEntropyManifest(bytes != null ? bytes.length : 1L);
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
        if (sr == null) {
            throw new NullPointerException();
        }
        recordEntropyManifest(1L);
        if (RewindScheduler.isSeedEntropyActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                return sched.nextEntropyInt();
            }
        }
        return sr.nextInt();
    }

    public static int secureRandomNextInt(SecureRandom sr, int bound) {
        if (sr == null) {
            throw new NullPointerException();
        }
        if (bound <= 0) {
            throw new IllegalArgumentException("bound must be positive");
        }
        recordEntropyManifest(1L);
        if (RewindScheduler.isSeedEntropyActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                return sched.nextEntropyIntBound(bound);
            }
        }
        return sr.nextInt(bound);
    }

    public static long secureRandomNextLong(SecureRandom sr) {
        if (sr == null) {
            throw new NullPointerException();
        }
        recordEntropyManifest(1L);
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
        return new RewindPrivilegedThreadFactory();
    }

    /**
     * Executors.privilegedThreadFactory(): threads run with the context class loader captured when the factory was
     * made (A1:BC-21). Inactive at newThread time: the JDK's own factory (same names, ACC and loader handling).
     */
    private static final class RewindPrivilegedThreadFactory implements ThreadFactory {
        private final ThreadFactory jdk = jdkPrivilegedThreadFactory();
        private final ClassLoader ccl = Thread.currentThread().getContextClassLoader();
        private final RewindDefaultThreadFactory rewind = new RewindDefaultThreadFactory();

        @Override
        public Thread newThread(Runnable r) {
            if (jdk != null && !RewindScheduler.isActive()) {
                return jdk.newThread(r);
            }
            Thread t = rewind.newThread(r);
            t.setContextClassLoader(ccl);
            return t;
        }
    }

    @SuppressWarnings("deprecation")
    private static ThreadFactory jdkPrivilegedThreadFactory() {
        try {
            return Executors.privilegedThreadFactory();
        } catch (SecurityException e) {
            throw e;
        } catch (Throwable unavailable) {
            return null;
        }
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
        return new RewindExecutor(Integer.MAX_VALUE, null, true);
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
        return new RewindExecutor(Integer.MAX_VALUE, threadFactory, false);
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

    private static final ClassValue<Boolean> OVERRIDES_RQ_REMOVE = new ClassValue<Boolean>() {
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
        // Identifiable runner so a joiner can unfork and run the task itself (A2:CON-01).
        pool.execute(new RewindForkJoinPoolSupport.ForkJoinTaskRunner(pool, task));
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
        if (sched == null || (sched.liveThreadCount <= 1 && !sched.hasPendingAsyncWork()) || task.isDone()) {
            return task.join();
        }
        RewindForkJoinPoolSupport.awaitForkJoinTask(sched, task, fileLoc(sourceFile, line));
        return task.join();
    }

    public static Executor delayedExecutor(long delay, TimeUnit unit) {
        Objects.requireNonNull(unit);
        if (!RewindScheduler.isActive()) {
            return RewindJava9Support.delayedExecutor(delay, unit);
        }
        return createCooperativeDelayedExecutor(delay, unit, null);
    }

    public static Executor delayedExecutor(long delay, TimeUnit unit, Executor executor) {
        Objects.requireNonNull(unit);
        Objects.requireNonNull(executor);
        if (!RewindScheduler.isActive()) {
            return RewindJava9Support.delayedExecutor(delay, unit, executor);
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
                        ? RewindJava9Support.delayedExecutor(delay, unit, targetExecutor)
                        : RewindJava9Support.delayedExecutor(delay, unit);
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
        return cfRunAsync(runnable, "", 0);
    }

    public static CompletableFuture<Void> cfRunAsync(Runnable runnable, String sourceFile, int line) {
        RewindExecutor pool = commonPool();
        if (pool == null) {
            return CompletableFuture.runAsync(runnable);
        }
        return cfRunAsync(runnable, pool, sourceFile, line);
    }

    public static CompletableFuture<Void> cfRunAsync(Runnable runnable, Executor executor) {
        return cfRunAsync(runnable, executor, "", 0);
    }

    public static CompletableFuture<Void> cfRunAsync(
            Runnable runnable, Executor executor, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            return CompletableFuture.runAsync(runnable, executor);
        }
        if (runnable == null || executor == null) {
            throw new NullPointerException();
        }
        RewindCompletableFuture<Void> cf = new RewindCompletableFuture<>();
        String loc = resolveCallerLoc(sourceFile, line);
        Runnable rawTask = () -> {
            try {
                runnable.run();
                cf.complete(null);
            } catch (RewindAbortError err) {
                cf.completeExceptionally(err);
                throw err;
            } catch (Throwable t) {
                cf.completeExceptionally(t instanceof CompletionException ? t : new CompletionException(t));
            }
        };
        Runnable wrapped = RewindAsyncBoundary.wrapInternalAsyncTask(executor, rawTask, "cf.async", loc);
        try {
            executor.execute(wrapped);
        } catch (Throwable t) {
            throw t;
        }
        return cf;
    }

    public static <U> CompletableFuture<U> cfSupplyAsync(Supplier<U> supplier) {
        return cfSupplyAsync(supplier, "", 0);
    }

    public static <U> CompletableFuture<U> cfSupplyAsync(Supplier<U> supplier, String sourceFile, int line) {
        RewindExecutor pool = commonPool();
        if (pool == null) {
            return CompletableFuture.supplyAsync(supplier);
        }
        return cfSupplyAsync(supplier, pool, sourceFile, line);
    }

    public static <U> CompletableFuture<U> cfSupplyAsync(Supplier<U> supplier, Executor executor) {
        return cfSupplyAsync(supplier, executor, "", 0);
    }

    public static <U> CompletableFuture<U> cfSupplyAsync(
            Supplier<U> supplier, Executor executor, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            return CompletableFuture.supplyAsync(supplier, executor);
        }
        if (supplier == null || executor == null) {
            throw new NullPointerException();
        }
        RewindCompletableFuture<U> cf = new RewindCompletableFuture<>();
        String loc = resolveCallerLoc(sourceFile, line);
        Runnable rawTask = () -> {
            try {
                cf.complete(supplier.get());
            } catch (RewindAbortError err) {
                cf.completeExceptionally(err);
                throw err;
            } catch (Throwable t) {
                cf.completeExceptionally(t instanceof CompletionException ? t : new CompletionException(t));
            }
        };
        Runnable wrapped = RewindAsyncBoundary.wrapInternalAsyncTask(executor, rawTask, "cf.async", loc);
        try {
            executor.execute(wrapped);
        } catch (Throwable t) {
            throw t;
        }
        return cf;
    }

    public static <U> CompletableFuture<U> cfCompletedFuture(U value) {
        if (!RewindScheduler.isActive()) {
            return CompletableFuture.completedFuture(value);
        }
        RewindCompletableFuture<U> cf = new RewindCompletableFuture<>();
        cf.complete(value);
        return cf;
    }

    @SuppressWarnings("unchecked")
    public static <U> CompletableFuture<U> cfFailedFuture(Throwable ex) {
        Objects.requireNonNull(ex);
        if (!RewindScheduler.isActive()) {
            try {
                Method m = CompletableFuture.class.getMethod("failedFuture", Throwable.class);
                return (CompletableFuture<U>) m.invoke(null, ex);
            } catch (InvocationTargetException ite) {
                Throwable cause = ite.getCause();
                if (cause instanceof RuntimeException) {
                    throw (RuntimeException) cause;
                }
                if (cause instanceof Error) {
                    throw (Error) cause;
                }
                throw new RuntimeException(cause);
            } catch (Throwable ignored) {
                CompletableFuture<U> fallback = new CompletableFuture<>();
                fallback.completeExceptionally(ex);
                return fallback;
            }
        }
        RewindCompletableFuture<U> cf = new RewindCompletableFuture<>();
        cf.completeExceptionally(ex);
        return cf;
    }

    public static CompletableFuture<Object> cfAnyOf(CompletableFuture<?>[] cfs) {
        if (!RewindScheduler.isActive()) {
            return CompletableFuture.anyOf(cfs);
        }
        return RewindCompletableFuture.anyOfDeterministic(cfs);
    }

    public static CompletableFuture<Void> cfAllOf(CompletableFuture<?>[] cfs) {
        if (!RewindScheduler.isActive()) {
            return CompletableFuture.allOf(cfs);
        }
        return RewindCompletableFuture.allOfDeterministic(cfs);
    }

    private static final ReferenceQueue<Object> FUTURE_QUEUE = new ReferenceQueue<>();
    private static final Map<WeakIdentityKey, long[]> FUTURE_COMPLETION_HB = new HashMap<>();

    private static void drainFutureQueue() {
        WeakIdentityKey key;
        while ((key = (WeakIdentityKey) FUTURE_QUEUE.poll()) != null) {
            FUTURE_COMPLETION_HB.remove(key);
        }
    }

    static void recordFutureCompletionHb(Object future) {
        if (future instanceof RewindCompletableFuture<?>) return;
        long[] clock = RewindScheduler.snapshotAndBumpHbClock();
        if (clock == null) return;
        synchronized (FUTURE_COMPLETION_HB) {
            drainFutureQueue();
            FUTURE_COMPLETION_HB.putIfAbsent(new WeakIdentityKey(future, FUTURE_QUEUE), clock);
        }
    }

    static void mergeFutureCompletionHb(Object future) {
        if (!RewindScheduler.isActive()) return;
        long[] clock;
        if (future instanceof RewindCompletableFuture<?>) {
            clock = ((RewindCompletableFuture<?>) future).getCompletionHb();
        } else {
            synchronized (FUTURE_COMPLETION_HB) {
                drainFutureQueue();
                clock = FUTURE_COMPLETION_HB.get(new WeakIdentityKey(future, null));
            }
        }
        RewindScheduler.mergeHbClock(clock);
    }

    public static <T> boolean cfComplete(CompletableFuture<T> cf, T value) {
        boolean changed = cf.complete(value);
        if (changed) recordFutureCompletionHb(cf);
        return changed;
    }

    public static boolean cfCompleteExceptionally(CompletableFuture<?> cf, Throwable ex) {
        boolean changed = cf.completeExceptionally(ex);
        if (changed) recordFutureCompletionHb(cf);
        return changed;
    }

    public static <T> T cfGetNow(CompletableFuture<T> cf, T fallback) {
        try {
            return cf.getNow(fallback);
        } finally {
            if (cf.isDone()) mergeFutureCompletionHb(cf);
        }
    }

    private static <T> T completedGet(Future<T> future) throws InterruptedException, ExecutionException {
        T result;
        try {
            result = future.get();
        } catch (ExecutionException | java.util.concurrent.CancellationException ex) {
            mergeFutureCompletionHb(future);
            throw ex;
        }
        mergeFutureCompletionHb(future);
        return result;
    }

    private static <T> T completedGet(Future<T> future, long timeout, TimeUnit unit)
            throws InterruptedException, ExecutionException, TimeoutException {
        T result;
        try {
            result = future.get(timeout, unit);
        } catch (ExecutionException | java.util.concurrent.CancellationException ex) {
            mergeFutureCompletionHb(future);
            throw ex;
        }
        mergeFutureCompletionHb(future);
        return result;
    }

    private static <T> T completedJoin(CompletableFuture<T> cf) {
        try {
            return cf.join();
        } finally {
            mergeFutureCompletionHb(cf);
        }
    }

    public static <T> T cfGet(CompletableFuture<T> cf) throws InterruptedException, ExecutionException {
        return cfGet(cf, "", 0);
    }

    public static <T> T cfGet(CompletableFuture<T> cf, String sourceFile, int line)
            throws InterruptedException, ExecutionException {
        if (!RewindScheduler.isActive() || cf instanceof RewindCompletableFuture || isMockitoMock(cf)) {
            return completedGet(cf);
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || (sched.liveThreadCount <= 1 && !sched.hasPendingAsyncWork())) {
            return completedGet(cf);
        }
        if (Thread.interrupted()) {
            throw new InterruptedException();
        }
        if (cf.isDone()) {
            return completedGet(cf);
        }
        final Thread waiter = Thread.currentThread();
        cf.whenComplete((v, ex) -> {
            recordFutureCompletionHb(cf);
            sched.wakeCfWaiter(waiter);
        });
        sched.awaitCompletableFuture(cf, false, 0L, true, fileLoc(sourceFile, line));
        return completedGet(cf);
    }

    public static <T> T cfGet(CompletableFuture<T> cf, long timeout, TimeUnit unit)
            throws InterruptedException, ExecutionException, TimeoutException {
        return cfGet(cf, timeout, unit, "", 0);
    }

    public static <T> T cfGet(CompletableFuture<T> cf, long timeout, TimeUnit unit, String sourceFile, int line)
            throws InterruptedException, ExecutionException, TimeoutException {
        if (!RewindScheduler.isActive() || cf instanceof RewindCompletableFuture || isMockitoMock(cf)) {
            return completedGet(cf, timeout, unit);
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null
                || (sched.liveThreadCount <= 1 && !sched.hasPendingAsyncWork() && !sched.isTimeoutChaosEnabled())) {
            return completedGet(cf, timeout, unit);
        }
        if (Thread.interrupted()) {
            throw new InterruptedException();
        }
        if (cf.isDone()) {
            return completedGet(cf, timeout, unit);
        }
        long timeoutNs = unit.toNanos(timeout);
        if (timeoutNs <= 0L) {
            throw new TimeoutException();
        }
        final Thread waiter = Thread.currentThread();
        cf.whenComplete((v, ex) -> {
            recordFutureCompletionHb(cf);
            sched.wakeCfWaiter(waiter);
        });
        boolean done = sched.awaitCompletableFuture(cf, true, timeoutNs, true, fileLoc(sourceFile, line));
        if (!done && !cf.isDone()) {
            throw new TimeoutException();
        }
        return completedGet(cf);
    }

    public static <T> T cfJoin(CompletableFuture<T> cf) {
        return cfJoin(cf, "", 0);
    }

    public static <T> T cfJoin(CompletableFuture<T> cf, String sourceFile, int line) {
        if (!RewindScheduler.isActive() || cf instanceof RewindCompletableFuture || isMockitoMock(cf)) {
            return completedJoin(cf);
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || (sched.liveThreadCount <= 1 && !sched.hasPendingAsyncWork())) {
            return completedJoin(cf);
        }
        if (cf.isDone()) {
            return completedJoin(cf);
        }
        final Thread waiter = Thread.currentThread();
        cf.whenComplete((v, ex) -> {
            recordFutureCompletionHb(cf);
            sched.wakeCfWaiter(waiter);
        });
        try {
            sched.awaitCompletableFuture(cf, false, 0L, false, fileLoc(sourceFile, line));
        } catch (InterruptedException impossible) {
            // interruptible=false never throws InterruptedException
        }
        return completedJoin(cf);
    }

    private static final ClassValue<Boolean> CUSTOM_NON_JDK_FUTURE = new ClassValue<Boolean>() {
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
            return completedGet(future);
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || (sched.liveThreadCount <= 1 && !sched.hasPendingAsyncWork())) {
            return completedGet(future);
        }
        if (Thread.interrupted()) {
            throw new InterruptedException();
        }
        if (future.isDone()) {
            return completedGet(future);
        }
        if (future instanceof ForkJoinTask<?>) {
            // ForkJoinTask.get(): same helping/compensation as join (A2:CON-01).
            RewindForkJoinPoolSupport.awaitForkJoinTask(sched, (ForkJoinTask<?>) future, fileLoc(sourceFile, line));
            return completedGet(future);
        }
        sched.awaitFuture(future, false, 0L, true, fileLoc(sourceFile, line));
        return completedGet(future);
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
            return completedGet(future, timeout, unit);
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null
                || (sched.liveThreadCount <= 1 && !sched.hasPendingAsyncWork() && !sched.isTimeoutChaosEnabled())) {
            return completedGet(future, timeout, unit);
        }
        if (Thread.interrupted()) {
            throw new InterruptedException();
        }
        if (future.isDone()) {
            return completedGet(future, timeout, unit);
        }
        long timeoutNs = unit.toNanos(timeout);
        if (timeoutNs <= 0L) {
            throw new TimeoutException();
        }
        boolean done = sched.awaitFuture(future, true, timeoutNs, true, fileLoc(sourceFile, line));
        if (!done && !future.isDone()) {
            throw new TimeoutException();
        }
        return completedGet(future);
    }

    public static void onThreadBodyEnter() {
        if (RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onThreadBodyEnter();
            }
        }
        // Counted after a successful enter: the matching exit runs only once the body's try region is entered.
        Thread curr = Thread.currentThread();
        if (curr instanceof RewindThread) ((RewindThread) curr).enterBodyFrame();
    }

    public static void onThreadBodyExit() {
        Thread curr = Thread.currentThread();
        if (curr instanceof RewindThread) ((RewindThread) curr).exitBodyFrame();
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onThreadBodyExit();
        }
    }

    /**
     * Called by an instrumented Thread subclass run() with the throwable leaving it. When this is the managed
     * thread's outermost body frame under an active session, dispatches the uncaught-exception handler while the
     * thread still holds its turn (as RewindThread.run() does), performs the body exit and returns true: the
     * caller then returns normally, so the JVM does not dispatch a second time. Otherwise (inactive, nested
     * super.run(), a direct t.run() call from another thread, Rewind control throwables) returns false and the
     * caller runs onThreadBodyExit() and rethrows as before.
     */
    public static boolean onThreadBodyExitExceptionally(Throwable t) {
        if (t instanceof RewindAbortError || !RewindScheduler.isActive()) return false;
        Thread curr = Thread.currentThread();
        if (!(curr instanceof RewindThread)) return false;
        RewindThread rt = (RewindThread) curr;
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || rt.isInternalJvmBypass() || !rt.isOutermostBodyFrame()
                || !sched.isInOutermostManagedBody(curr)) {
            return false;
        }
        rt.dispatchUncaughtUnderTurn(t);
        onThreadBodyExit();
        return true;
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

    public static void onClinitDone(String internalClassName) {
        if (!RewindScheduler.isCheckStaticMutationActive()) {
            return;
        }
        RewindStaticMutationTracker.markClinitDone(internalClassName);
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            RewindStaticMutationTracker.ensurePostClinitBaseline(
                    sched.getSessionStaticSnapshot(), internalClassName);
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

    private static RewindNetworkBoundary currentNetBoundary() {
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.getNetworkBoundary() : RewindNetworkBoundary.current();
    }

    private static void auditSocketConnect(
            SocketAddress endpoint, String loc, RewindNetworkBoundary net) throws IOException {
        if (!RewindScheduler.isActive()) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return;
        }
        SocketAddress logicalEndpoint = net != null ? net.toLogicalEndpoint(endpoint) : endpoint;
        if (RewindScheduler.isExternalBoundaryActive()) {
            String detail = net != null
                    ? net.formatLogicalSocketAddress(logicalEndpoint)
                    : String.valueOf(logicalEndpoint);
            sched.onNetworkIo("socket.connect", loc, detail);
        }
        sched.onSocketConnectAudit(logicalEndpoint, loc);
    }

    private static SocketAddress prepareSocketConnect(
            Socket socket, SocketAddress endpoint, String sourceFile, int line) throws IOException {
        String loc = resolveCallerLoc(sourceFile, line);
        RewindNetworkBoundary net = currentNetBoundary();
        auditSocketConnect(endpoint, loc, net);
        if (net != null && endpoint instanceof InetSocketAddress) {
            InetSocketAddress isa = (InetSocketAddress) endpoint;
            int logicalPort = net.toLogicalPort(isa.getPort());
            String auth = net.authorityOf(isa.getHostString(), logicalPort, "socket");
            net.checkAndInjectFault("socket", auth, "", loc);
        }
        SocketAddress target = net != null ? net.translateConnectEndpoint(endpoint) : endpoint;
        if (socket instanceof RewindSocket
                && target instanceof InetSocketAddress
                && endpoint instanceof InetSocketAddress
                && ((InetSocketAddress) target).getPort() != ((InetSocketAddress) endpoint).getPort()) {
            ((RewindSocket) socket).setMappedLogicalRemotePort(((InetSocketAddress) endpoint).getPort());
        }
        return target;
    }

    public static void socketConnect(java.net.Socket socket, java.net.SocketAddress endpoint, String sourceFile, int line)
            throws java.io.IOException {
        SocketAddress target = prepareSocketConnect(socket, endpoint, sourceFile, line);
        socket.connect(target);
        RewindIoReactor.onConnected(socket);
    }

    public static void socketConnect(java.net.Socket socket, java.net.SocketAddress endpoint, int timeout, String sourceFile, int line)
            throws java.io.IOException {
        SocketAddress target = prepareSocketConnect(socket, endpoint, sourceFile, line);
        socket.connect(target, timeout);
        RewindIoReactor.onConnected(socket);
    }

    public static boolean socketChannelConnect(
            java.nio.channels.SocketChannel channel,
            java.net.SocketAddress endpoint,
            String sourceFile,
            int line) throws java.io.IOException {
        SocketAddress target = prepareSocketConnect(null, endpoint, sourceFile, line);
        boolean connected = channel.connect(target);
        if (connected) {
            RewindIoReactor.onChannelConnected(channel);
        }
        return connected;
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
        if (!RewindScheduler.isActive() || isMockitoMock(server)) {
            return server.accept();
        }
        // Cooperative accept (NET D-01): virtual wait until a hooked client connected (or the deadlock-time
        // probe found a queued connection); an application SO_TIMEOUT is a virtual deadline.
        if (server instanceof RewindServerSocket) {
            return ((RewindServerSocket) server).acceptAt(loc);
        }
        return RewindIoReactor.accept(server, server::accept, loc);
    }

    private static java.net.URLConnection urlOpenConnectionInternal(
            java.net.URL url, java.net.Proxy proxy, boolean hasProxy, String sourceFile, int line)
            throws java.io.IOException {
        RewindNetworkBoundary net = currentNetBoundary();
        String loc = fileLoc(sourceFile, line);
        if (RewindScheduler.isExternalBoundaryActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                String detail = net != null ? net.formatLogicalUrl(url) : String.valueOf(url);
                sched.onNetworkIo("url.open", loc, detail);
            }
        }
        if (net != null) {
            java.net.HttpURLConnection replayed = net.tryReplayUrlConnection(url, loc);
            if (replayed != null) {
                return replayed;
            }
        }
        java.net.URL targetUrl = net != null ? net.translateConnectUrl(url) : url;
        java.net.URLConnection conn = hasProxy ? targetUrl.openConnection(proxy) : targetUrl.openConnection();
        if (net != null) {
            net.registerUrlConnection(conn, url);
        }
        return conn;
    }

    public static java.net.URLConnection urlOpenConnection(java.net.URL url, String sourceFile, int line)
            throws java.io.IOException {
        return urlOpenConnectionInternal(url, null, false, sourceFile, line);
    }

    public static java.net.URLConnection urlOpenConnection(java.net.URL url, java.net.Proxy proxy, String sourceFile, int line)
            throws java.io.IOException {
        return urlOpenConnectionInternal(url, proxy, true, sourceFile, line);
    }

    public static void onHttpSend(Object request, String sourceFile, int line) throws java.io.IOException {
        if (!RewindScheduler.isExternalBoundaryActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            RewindNetworkBoundary net = currentNetBoundary();
            String detail = net != null ? net.formatLogicalHttpRequest(request) : String.valueOf(request);
            sched.onNetworkIo("http.send", fileLoc(sourceFile, line), detail);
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
                String loc = RewindLoc.peek();
                if (loc == null || loc.isEmpty()) {
                    loc = walkUserCallerLoc();
                }
                RewindNetworkBoundary net = currentNetBoundary();
                int logicalPort = net != null ? net.toLogicalPort(port) : port;
                sched.onHardcodedPortBind(loc, new InetSocketAddress(bindAddr, logicalPort), logicalPort);
            }
        }
        return port;
    }

    public static void serverSocketCtorBind(
            RewindServerSocket ss, InetAddress bindAddr, int port, int backlog) throws IOException {
        auditServerSocketCtorPort(port, bindAddr);
        RewindNetworkBoundary net = currentNetBoundary();
        if (net != null && net.isPortIsolationActive()) {
            List<Integer> candidates = net.candidateBindPorts(port);
            for (int i = 0; i < candidates.size(); i++) {
                int cand = candidates.get(i).intValue();
                try {
                    ss.bind(new InetSocketAddress(bindAddr, cand), backlog);
                    break;
                } catch (BindException be) {
                    if (i == candidates.size() - 1) {
                        throw be;
                    }
                }
            }
            int boundPhys = ss.getPhysicalLocalPort();
            net.recordBindSuccess(port, boundPhys);
            if (port > 0 && boundPhys != port) {
                ss.setMappedLogicalLocalPort(port);
            }
        } else {
            ss.bind(new InetSocketAddress(bindAddr, port), backlog);
            if (net != null) {
                net.recordBindSuccess(port, ss.getPhysicalLocalPort());
            }
        }
        onServerSocketCreated(ss, port);
        RewindIoReactor.onListening(ss);
    }

    public static void onServerSocketClosed(int physicalPort) {
        RewindNetworkBoundary net = currentNetBoundary();
        if (net != null && physicalPort > 0) {
            net.releaseBoundPort(physicalPort);
        }
    }

    private static void recordPortBind(Object sockOrChannel, SocketAddress addr, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return;
        }
        int port = (addr instanceof InetSocketAddress) ? ((InetSocketAddress) addr).getPort() : 0;
        String loc = resolveCallerLoc(sourceFile, line);
        sched.onPortBind(sockOrChannel, addr, port, loc);
    }

    public static ServerSocketChannel serverSocketChannelOpen() throws IOException {
        ServerSocketChannel ch = ServerSocketChannel.open();
        if (RewindScheduler.isCheckResourceLeaksActive() || RewindScheduler.isDetectPortLeaksActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.registerServerSocketChannelForLeakCheck(ch, captureUserCallerLoc());
            }
        } else {
            RewindLoc.clear();
        }
        return ch;
    }

    public static void serverSocketClose(ServerSocket sock) throws IOException {
        int phys = (sock instanceof RewindServerSocket)
                ? ((RewindServerSocket) sock).getPhysicalLocalPort()
                : sock.getLocalPort();
        try {
            sock.close();
        } finally {
            onServerSocketClosed(phys);
            RewindIoReactor.onListenerClosed(sock);
        }
    }

    public static void channelClose(Channel ch) throws IOException {
        int phys = -1;
        if (ch instanceof ServerSocketChannel) {
            try {
                SocketAddress local = ((ServerSocketChannel) ch).getLocalAddress();
                if (local instanceof InetSocketAddress) {
                    phys = ((InetSocketAddress) local).getPort();
                }
            } catch (IOException ignored) {
            }
        }
        try {
            ch.close();
        } finally {
            if (phys > 0) {
                onServerSocketClosed(phys);
            }
        }
    }

    public static void socketBind(Socket socket, SocketAddress bindpoint, String sourceFile, int line)
            throws IOException {
        auditHardcodedBind(bindpoint, sourceFile, line);
        socket.bind(bindpoint);
    }

    public static void socketBind(Socket socket, SocketAddress bindpoint) throws IOException {
        socketBind(socket, bindpoint, "", 0);
    }

    private static void bindServerSocketWithIsolation(
            ServerSocket server, SocketAddress endpoint, int backlog, boolean hasBacklog, String sourceFile, int line)
            throws IOException {
        auditHardcodedBind(endpoint, sourceFile, line);
        RewindNetworkBoundary net = currentNetBoundary();
        if (net != null && net.isPortIsolationActive() && endpoint instanceof InetSocketAddress) {
            int logicalPort = ((InetSocketAddress) endpoint).getPort();
            List<Integer> candidates = net.candidateBindPorts(logicalPort);
            for (int i = 0; i < candidates.size(); i++) {
                SocketAddress target = net.translateBindEndpoint(endpoint, candidates.get(i).intValue());
                try {
                    if (hasBacklog) {
                        server.bind(target, backlog);
                    } else {
                        server.bind(target);
                    }
                    break;
                } catch (BindException be) {
                    if (i == candidates.size() - 1) {
                        throw be;
                    }
                }
            }
            int physPort = (server instanceof RewindServerSocket)
                    ? ((RewindServerSocket) server).getPhysicalLocalPort()
                    : server.getLocalPort();
            net.recordBindSuccess(logicalPort, physPort);
            if (server instanceof RewindServerSocket && logicalPort > 0 && physPort != logicalPort) {
                ((RewindServerSocket) server).setMappedLogicalLocalPort(logicalPort);
            }
        } else {
            if (hasBacklog) {
                server.bind(endpoint, backlog);
            } else {
                server.bind(endpoint);
            }
            if (net != null) {
                int logicalPort = (endpoint instanceof InetSocketAddress)
                        ? ((InetSocketAddress) endpoint).getPort()
                        : 0;
                int physPort = (server instanceof RewindServerSocket)
                        ? ((RewindServerSocket) server).getPhysicalLocalPort()
                        : server.getLocalPort();
                net.recordBindSuccess(logicalPort, physPort);
            }
        }
        recordPortBind(server, endpoint, sourceFile, line);
        RewindIoReactor.onListening(server);
    }

    public static void serverSocketBind(ServerSocket server, SocketAddress endpoint, String sourceFile, int line)
            throws IOException {
        bindServerSocketWithIsolation(server, endpoint, 0, false, sourceFile, line);
    }

    public static void serverSocketBind(ServerSocket server, SocketAddress endpoint) throws IOException {
        serverSocketBind(server, endpoint, "", 0);
    }

    public static void serverSocketBind(
            ServerSocket server, SocketAddress endpoint, int backlog, String sourceFile, int line)
            throws IOException {
        bindServerSocketWithIsolation(server, endpoint, backlog, true, sourceFile, line);
    }

    public static void serverSocketBind(ServerSocket server, SocketAddress endpoint, int backlog) throws IOException {
        serverSocketBind(server, endpoint, backlog, "", 0);
    }

    private static ServerSocketChannel bindServerSocketChannelWithIsolation(
            ServerSocketChannel channel, SocketAddress local, int backlog, boolean hasBacklog, String sourceFile, int line)
            throws IOException {
        auditHardcodedBind(local, sourceFile, line);
        RewindNetworkBoundary net = currentNetBoundary();
        ServerSocketChannel bound = null;
        if (net != null && net.isPortIsolationActive() && local instanceof InetSocketAddress) {
            int logicalPort = ((InetSocketAddress) local).getPort();
            List<Integer> candidates = net.candidateBindPorts(logicalPort);
            for (int i = 0; i < candidates.size(); i++) {
                SocketAddress target = net.translateBindEndpoint(local, candidates.get(i).intValue());
                try {
                    bound = hasBacklog ? channel.bind(target, backlog) : channel.bind(target);
                    break;
                } catch (BindException be) {
                    if (i == candidates.size() - 1) {
                        throw be;
                    }
                }
            }
            SocketAddress boundAddr = (bound != null ? bound : channel).getLocalAddress();
            int physPort = (boundAddr instanceof InetSocketAddress)
                    ? ((InetSocketAddress) boundAddr).getPort()
                    : 0;
            net.recordBindSuccess(logicalPort, physPort);
        } else {
            bound = hasBacklog ? channel.bind(local, backlog) : channel.bind(local);
            if (net != null) {
                int logicalPort = (local instanceof InetSocketAddress)
                        ? ((InetSocketAddress) local).getPort()
                        : 0;
                SocketAddress boundAddr = (bound != null ? bound : channel).getLocalAddress();
                int physPort = (boundAddr instanceof InetSocketAddress)
                        ? ((InetSocketAddress) boundAddr).getPort()
                        : 0;
                net.recordBindSuccess(logicalPort, physPort);
            }
        }
        recordPortBind(channel, local, sourceFile, line);
        return bound;
    }

    public static ServerSocketChannel serverSocketChannelBind(
            ServerSocketChannel channel, SocketAddress local, String sourceFile, int line) throws IOException {
        return bindServerSocketChannelWithIsolation(channel, local, 0, false, sourceFile, line);
    }

    public static ServerSocketChannel serverSocketChannelBind(ServerSocketChannel channel, SocketAddress local)
            throws IOException {
        return serverSocketChannelBind(channel, local, "", 0);
    }

    public static ServerSocketChannel serverSocketChannelBind(
            ServerSocketChannel channel, SocketAddress local, int backlog, String sourceFile, int line)
            throws IOException {
        return bindServerSocketChannelWithIsolation(channel, local, backlog, true, sourceFile, line);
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

    /**
     * Socket streams cooperate with the scheduler (NET D-01, {@link RewindIoReactor}): blocking reads on a tracked
     * loopback connection wait virtually, writes are counted, and the TCP partial-read fault caps read sizes.
     */
    public static InputStream socketGetInputStream(Socket socket, String sourceFile, int line) throws IOException {
        if (!RewindScheduler.isActive()) {
            return socket.getInputStream();
        }
        InputStream raw = socket instanceof RewindSocket
                ? ((RewindSocket) socket).rawInputStream()
                : socket.getInputStream();
        return RewindIoReactor.wrapInput(socket, raw, fileLoc(sourceFile, line));
    }

    public static OutputStream socketGetOutputStream(Socket socket) throws IOException {
        return socketGetOutputStream(socket, "", 0);
    }

    public static OutputStream socketGetOutputStream(Socket socket, String sourceFile, int line) throws IOException {
        if (!RewindScheduler.isActive()) {
            return socket.getOutputStream();
        }
        OutputStream raw = socket instanceof RewindSocket
                ? ((RewindSocket) socket).rawOutputStream()
                : socket.getOutputStream();
        return RewindIoReactor.wrapOutput(socket, raw, fileLoc(sourceFile, line));
    }

    public static void socketClose(Socket socket) throws IOException {
        try {
            socket.close();
        } finally {
            if (!(socket instanceof RewindSocket)) {
                RewindIoReactor.onSocketClosed(socket);
            }
        }
    }

    public static void socketShutdownOutput(Socket socket) throws IOException {
        socket.shutdownOutput();
        if (!(socket instanceof RewindSocket)) {
            RewindIoReactor.onShutdownOutput(socket);
        }
    }

    public static void socketShutdownInput(Socket socket) throws IOException {
        socket.shutdownInput();
        if (!(socket instanceof RewindSocket)) {
            RewindIoReactor.onShutdownInput(socket);
        }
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
        return RewindCompat.selectorSelect(sel, action);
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
        return RewindCompat.selectorSelect(sel, action, timeout);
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
        return RewindCompat.selectorSelectNow(sel, action);
    }

    private static RewindScheduler beforeSubprocessStart(String cmd, String sourceFile, int line)
            throws IOException {
        if (!RewindScheduler.isSubprocessBoundaryActive() && !RewindScheduler.isManifestActive()) {
            return null;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isSubprocessBoundaryActive()) {
            sched.onSubprocessBefore("subprocess.spawn", fileLoc(sourceFile, line), cmd);
        }
        return sched;
    }

    private static void afterSubprocessStart(
            RewindScheduler sched, Process proc, List<String> argv, File dir, String cmd, String sourceFile, int line) {
        if (sched == null) {
            return;
        }
        if (RewindScheduler.isSubprocessBoundaryActive()) {
            sched.trackSubprocess(proc, fileLoc(sourceFile, line), cmd);
        }
        if (RewindScheduler.MANIFEST_ACTIVE) {
            sched.recordSubprocessForManifest(argv, dir != null ? dir.getPath() : null, proc);
        }
    }

    public static Process processBuilderStart(ProcessBuilder pb, String sourceFile, int line) throws java.io.IOException {
        List<String> argv = pb.command() != null ? pb.command() : Collections.emptyList();
        String cmd = pb.command() != null ? String.join(" ", pb.command()) : "";
        RewindScheduler sched = beforeSubprocessStart(cmd, sourceFile, line);
        Process proc = pb.start();
        afterSubprocessStart(sched, proc, argv, pb.directory(), cmd, sourceFile, line);
        return proc;
    }

    public static Process runtimeExec(Runtime runtime, String command, String sourceFile, int line)
            throws java.io.IOException {
        RewindScheduler sched = beforeSubprocessStart(command, sourceFile, line);
        Process proc = runtime.exec(command);
        afterSubprocessStart(sched, proc, command != null ? Collections.singletonList(command) : Collections.emptyList(),
                null, command, sourceFile, line);
        return proc;
    }

    public static Process runtimeExec(Runtime runtime, String command, String[] envp, String sourceFile, int line)
            throws java.io.IOException {
        RewindScheduler sched = beforeSubprocessStart(command, sourceFile, line);
        Process proc = runtime.exec(command, envp);
        afterSubprocessStart(sched, proc, command != null ? Collections.singletonList(command) : Collections.emptyList(),
                null, command, sourceFile, line);
        return proc;
    }

    public static Process runtimeExec(Runtime runtime, String command, String[] envp, java.io.File dir, String sourceFile, int line)
            throws java.io.IOException {
        RewindScheduler sched = beforeSubprocessStart(command, sourceFile, line);
        Process proc = runtime.exec(command, envp, dir);
        afterSubprocessStart(sched, proc, command != null ? Collections.singletonList(command) : Collections.emptyList(),
                dir, command, sourceFile, line);
        return proc;
    }

    public static Process runtimeExec(Runtime runtime, String[] cmdarray, String sourceFile, int line)
            throws java.io.IOException {
        String cmd = cmdarray != null ? String.join(" ", cmdarray) : "";
        RewindScheduler sched = beforeSubprocessStart(cmd, sourceFile, line);
        Process proc = runtime.exec(cmdarray);
        afterSubprocessStart(sched, proc, cmdarray != null ? Arrays.asList(cmdarray) : Collections.emptyList(),
                null, cmd, sourceFile, line);
        return proc;
    }

    public static Process runtimeExec(Runtime runtime, String[] cmdarray, String[] envp, String sourceFile, int line)
            throws java.io.IOException {
        String cmd = cmdarray != null ? String.join(" ", cmdarray) : "";
        RewindScheduler sched = beforeSubprocessStart(cmd, sourceFile, line);
        Process proc = runtime.exec(cmdarray, envp);
        afterSubprocessStart(sched, proc, cmdarray != null ? Arrays.asList(cmdarray) : Collections.emptyList(),
                null, cmd, sourceFile, line);
        return proc;
    }

    public static Process runtimeExec(Runtime runtime, String[] cmdarray, String[] envp, java.io.File dir, String sourceFile, int line)
            throws java.io.IOException {
        String cmd = cmdarray != null ? String.join(" ", cmdarray) : "";
        RewindScheduler sched = beforeSubprocessStart(cmd, sourceFile, line);
        Process proc = runtime.exec(cmdarray, envp, dir);
        afterSubprocessStart(sched, proc, cmdarray != null ? Arrays.asList(cmdarray) : Collections.emptyList(),
                dir, cmd, sourceFile, line);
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
        return new DirectoryStream<Path>() {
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

    private static String manifestWriteOp(String op) {
        if (op != null && op.startsWith("fs.")) {
            return op.substring(3);
        }
        return op != null ? op : "write";
    }

    private static void auditFs(String op, Path path, String sourceFile, int line) {
        if (path == null || !RewindScheduler.isActive()) {
            return;
        }
        boolean hermetic = RewindScheduler.isHermeticFsActive();
        boolean manifest = RewindScheduler.MANIFEST_ACTIVE;
        if (!hermetic && !manifest) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return;
        }
        String loc = resolveCallerLoc(sourceFile, line);
        if (hermetic) {
            sched.auditFsAccess(op, path, loc);
        }
        if (manifest) {
            if ("fs.read".equals(op)) {
                sched.recordFileReadForManifest(path, loc);
            } else {
                sched.recordFileWriteForManifest(path, manifestWriteOp(op), loc);
            }
        }
    }

    private static void auditFs(String op, File file, String sourceFile, int line) {
        if (file == null || !RewindScheduler.isActive()) {
            return;
        }
        if (!RewindScheduler.isHermeticFsActive() && !RewindScheduler.MANIFEST_ACTIVE) {
            return;
        }
        try {
            auditFs(op, file.toPath(), sourceFile, line);
        } catch (InvalidPathException ignored) {
        }
    }

    public static String auditFsReadPath(String name) {
        if (name != null && RewindScheduler.isActive()
                && (RewindScheduler.isHermeticFsActive() || RewindScheduler.MANIFEST_ACTIVE)) {
            try {
                auditFs("fs.read", Paths.get(name), "", 0);
            } catch (InvalidPathException ignored) {
            }
        } else {
            RewindLoc.clear();
        }
        return name;
    }

    public static File auditFsReadFile(File file) {
        if (file != null && RewindScheduler.isActive()
                && (RewindScheduler.isHermeticFsActive() || RewindScheduler.MANIFEST_ACTIVE)) {
            auditFs("fs.read", file, "", 0);
        } else {
            RewindLoc.clear();
        }
        return file;
    }

    public static String auditFsWritePath(String name) {
        if (name != null && RewindScheduler.isActive()
                && (RewindScheduler.isHermeticFsActive() || RewindScheduler.MANIFEST_ACTIVE)) {
            try {
                auditFs("fs.write", Paths.get(name), "", 0);
            } catch (InvalidPathException ignored) {
            }
        } else {
            RewindLoc.clear();
        }
        return name;
    }

    public static File auditFsWriteFile(File file) {
        if (file != null && RewindScheduler.isActive()
                && (RewindScheduler.isHermeticFsActive() || RewindScheduler.MANIFEST_ACTIVE)) {
            auditFs("fs.write", file, "", 0);
        } else {
            RewindLoc.clear();
        }
        return file;
    }

    public static String auditFsRandomAccess(String name, String mode) {
        if (name != null && RewindScheduler.isActive()
                && (RewindScheduler.isHermeticFsActive() || RewindScheduler.MANIFEST_ACTIVE)) {
            String op = (mode != null && mode.contains("w")) ? "fs.write" : "fs.read";
            try {
                auditFs(op, Paths.get(name), "", 0);
            } catch (InvalidPathException ignored) {
            }
        } else {
            RewindLoc.clear();
        }
        return name;
    }

    public static File auditFsRandomAccess(File file, String mode) {
        if (file != null && RewindScheduler.isActive()
                && (RewindScheduler.isHermeticFsActive() || RewindScheduler.MANIFEST_ACTIVE)) {
            String op = (mode != null && mode.contains("w")) ? "fs.write" : "fs.read";
            auditFs(op, file, "", 0);
        } else {
            RewindLoc.clear();
        }
        return file;
    }

    public static long fileLastModified(File file, String sourceFile, int line) {
        long ms = file.lastModified();
        if (RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.recordMtimeReadAfterJump(ms, fileLoc(sourceFile, line));
            }
        }
        return ms;
    }

    public static FileTime filesGetLastModifiedTime(
            Path path, LinkOption[] options, String sourceFile, int line) throws IOException {
        FileTime ft = Files.getLastModifiedTime(path, options);
        if (RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                String loc = fileLoc(sourceFile, line);
                sched.recordFileReadForManifest(path, loc);
                sched.recordMtimeReadAfterJump(ft.toMillis(), loc);
            }
        }
        return ft;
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
        return RewindCompat.readUtf8(path);
    }

    public static String filesReadString(Path path, Charset cs) throws IOException {
        return filesReadString(path, cs, "", 0);
    }

    public static String filesReadString(Path path, Charset cs, String sourceFile, int line) throws IOException {
        auditFs("fs.read", path, sourceFile, line);
        return RewindCompat.readString(path, cs);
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
        return RewindCompat.writeString(path, csq, StandardCharsets.UTF_8, options);
    }

    public static Path filesWriteString(Path path, CharSequence csq, Charset cs, OpenOption[] options)
            throws IOException {
        return filesWriteString(path, csq, cs, options, "", 0);
    }

    public static Path filesWriteString(
            Path path, CharSequence csq, Charset cs, OpenOption[] options, String sourceFile, int line)
            throws IOException {
        auditFs("fs.write", path, sourceFile, line);
        return RewindCompat.writeString(path, csq, cs, options);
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

    public static boolean shouldInterceptMethodInvoke(Method method) {
        return RewindScheduler.isActive()
                && method != null
                && method.getDeclaringClass() == Executors.class
                && isInterceptedExecutorsFactory(method.getName(), method.getParameterTypes());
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

    private static String walkUserCallerLoc() {
        return RewindStackWalker.findUserCallerLoc();
    }

    static String captureUserCallerLoc() {
        String loc = RewindLoc.consume();
        if (loc != null && !loc.isEmpty()) {
            return loc;
        }
        return walkUserCallerLoc();
    }

    public static void onServerSocketCreated(ServerSocket sock) {
        onServerSocketCreated(sock, -1);
    }

    public static void onServerSocketCreated(ServerSocket sock, int requestedPort) {
        if (sock == null) {
            return;
        }
        boolean trackLeak = RewindScheduler.isCheckResourceLeaksActive() || RewindScheduler.isDetectPortLeaksActive();
        boolean trackBind = requestedPort >= 0 && sock.isBound()
                && (RewindScheduler.isDetectPortLeaksActive() || RewindScheduler.isManifestActive());
        if (!trackLeak && !trackBind) {
            RewindLoc.clear();
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            RewindLoc.clear();
            return;
        }
        String loc = captureUserCallerLoc();
        if (trackLeak) {
            sched.registerServerSocketForLeakCheck(sock, loc);
        }
        if (trackBind) {
            sched.onPortBind(sock, sock.getLocalSocketAddress(), requestedPort, loc);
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

    // ---- Map check-then-act hooks ----

    static void recordMapCta(Map<?, ?> map, Object key, boolean isWrite, String sourceFile, int line) {
        if (map != null && RewindScheduler.isDetectCheckThenActEnabled()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onMapAccess(map, key, isWrite, false, fileLoc(sourceFile, line));
            }
        }
    }

    public static <V> V mapGet(Map<?, V> map, Object key, String sourceFile, int line) {
        return RewindCollectionHooks.mapGet(map, key, sourceFile, line);
    }

    public static boolean mapContainsKey(Map<?, ?> map, Object key, String sourceFile, int line) {
        return RewindCollectionHooks.mapContainsKey(map, key, sourceFile, line);
    }

    public static <K, V> V mapPut(Map<K, V> map, K key, V value, String sourceFile, int line) {
        return RewindCollectionHooks.mapPut(map, key, value, sourceFile, line);
    }

    public static Object mapRemove(Map<?, ?> map, Object key, String sourceFile, int line) {
        return RewindCollectionHooks.mapRemove(map, key, sourceFile, line);
    }

    public static boolean mapRemove(Map<?, ?> map, Object key, Object value, String sourceFile, int line) {
        return RewindCollectionHooks.mapRemove(map, key, value, sourceFile, line);
    }

    public static <K, V> V mapReplace(Map<K, V> map, K key, V value, String sourceFile, int line) {
        return RewindCollectionHooks.mapReplace(map, key, value, sourceFile, line);
    }

    public static <K, V> boolean mapReplace(
            Map<K, V> map, K key, V oldValue, V newValue, String sourceFile, int line) {
        return RewindCollectionHooks.mapReplace(map, key, oldValue, newValue, sourceFile, line);
    }

    // ---- Collection shuffle hooks ----

    static boolean isUnorderedMap(Map<?, ?> map) {
        if (map == null) {
            return false;
        }
        Class<?> cls = map.getClass();
        if (cls == HashMap.class || cls == ConcurrentHashMap.class
                || cls == IdentityHashMap.class || cls == java.util.WeakHashMap.class
                || cls == java.util.Hashtable.class) {
            return true;
        }
        return cls.getName().startsWith("java.util.ImmutableCollections$Map");
    }

    private static boolean isUnorderedCollection(Collection<?> col) {
        if (col == null) {
            return false;
        }
        Class<?> cls = col.getClass();
        if (cls == HashSet.class) {
            return true;
        }
        String name = cls.getName();
        return "java.util.HashMap$KeySet".equals(name)
                || "java.util.HashMap$EntrySet".equals(name)
                || "java.util.HashMap$Values".equals(name)
                || "java.util.IdentityHashMap$KeySet".equals(name)
                || "java.util.IdentityHashMap$EntrySet".equals(name)
                || "java.util.IdentityHashMap$Values".equals(name)
                || "java.util.WeakHashMap$KeySet".equals(name)
                || "java.util.WeakHashMap$EntrySet".equals(name)
                || "java.util.WeakHashMap$Values".equals(name)
                || "java.util.Hashtable$KeySet".equals(name)
                || "java.util.Hashtable$EntrySet".equals(name)
                || "java.util.Hashtable$ValueCollection".equals(name)
                || "java.util.concurrent.ConcurrentHashMap$KeySetView".equals(name)
                || "java.util.concurrent.ConcurrentHashMap$EntrySetView".equals(name)
                || "java.util.concurrent.ConcurrentHashMap$ValuesView".equals(name)
                || name.startsWith("java.util.ImmutableCollections$Set")
                || name.startsWith("java.util.ImmutableCollections$Map");
    }

    private static String canonicalSortKey(Object obj) {
        if (obj == null) {
            return "\u0000";
        }
        if (obj instanceof Map.Entry<?, ?>) {
            Map.Entry<?, ?> e = (Map.Entry<?, ?>) obj;
            return canonicalSortKey(e.getKey()) + "\u0001" + canonicalSortKey(e.getValue());
        }
        if (obj instanceof String || obj instanceof Number || obj instanceof Boolean
                || obj instanceof Character || obj instanceof Enum<?>) {
            return obj.getClass().getName() + ":" + obj;
        }
        if (obj instanceof Class<?>) {
            return "Class:" + ((Class<?>) obj).getName();
        }
        String str;
        try {
            str = String.valueOf(obj);
        } catch (Throwable t) {
            str = obj.getClass().getName();
        }
        int detHash = objectHashCode(obj);
        if (detHash != obj.hashCode() || str.startsWith(obj.getClass().getName() + "@")) {
            return obj.getClass().getName() + "@" + detHash;
        }
        return obj.getClass().getName() + ":" + str + "#" + detHash;
    }

    private static final Comparator<Object> CANONICAL_COMPARATOR =
            (a, b) -> canonicalSortKey(a).compareTo(canonicalSortKey(b));

    static <T> List<T> canonicalShuffledList(Collection<T> src, String typeName) {
        ArrayList<T> list = new ArrayList<>(src);
        if (list.size() > 1) {
            list.sort(CANONICAL_COMPARATOR);
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.shuffleCollection(list, typeName, RewindLoc.consume());
            } else {
                RewindLoc.clear();
            }
        } else {
            RewindLoc.clear();
        }
        return list;
    }

    private static final class ShuffledRemovingIterator<E> implements Iterator<E> {
        private final List<E> snapshot;
        private final Collection<?> backing;
        private int cursor = 0;
        private E lastReturned = null;
        private boolean canRemove = false;

        ShuffledRemovingIterator(List<E> snapshot, Collection<?> backing) {
            this.snapshot = snapshot;
            this.backing = backing;
        }

        @Override
        public boolean hasNext() {
            return cursor < snapshot.size();
        }

        @Override
        public E next() {
            if (cursor >= snapshot.size()) {
                throw new NoSuchElementException();
            }
            lastReturned = snapshot.get(cursor++);
            canRemove = true;
            return lastReturned;
        }

        @Override
        public void remove() {
            if (!canRemove) {
                throw new IllegalStateException();
            }
            canRemove = false;
            backing.remove(lastReturned);
        }
    }

    private static final class ShuffledSetView<E> extends AbstractSet<E> {
        private final Set<E> backing;
        private final String typeName;

        ShuffledSetView(Set<E> backing, String typeName) {
            this.backing = backing;
            this.typeName = typeName;
        }

        @Override
        public Iterator<E> iterator() {
            if (!RewindScheduler.isCollectionShuffleActive()) {
                return backing.iterator();
            }
            return new ShuffledRemovingIterator<>(canonicalShuffledList(backing, typeName), backing);
        }

        @Override
        public int size() {
            return backing.size();
        }

        @Override
        public boolean isEmpty() {
            return backing.isEmpty();
        }

        @Override
        public boolean contains(Object o) {
            return backing.contains(o);
        }

        @Override
        public boolean add(E e) {
            return backing.add(e);
        }

        @Override
        public boolean remove(Object o) {
            return backing.remove(o);
        }

        @Override
        public boolean containsAll(Collection<?> c) {
            return backing.containsAll(c);
        }

        @Override
        public boolean addAll(Collection<? extends E> c) {
            return backing.addAll(c);
        }

        @Override
        public boolean removeAll(Collection<?> c) {
            return backing.removeAll(c);
        }

        @Override
        public boolean retainAll(Collection<?> c) {
            return backing.retainAll(c);
        }

        @Override
        public void clear() {
            backing.clear();
        }

        @Override
        public Object[] toArray() {
            if (!RewindScheduler.isCollectionShuffleActive()) {
                return backing.toArray();
            }
            return canonicalShuffledList(backing, typeName).toArray();
        }

        @Override
        public <T> T[] toArray(T[] a) {
            if (!RewindScheduler.isCollectionShuffleActive()) {
                return backing.toArray(a);
            }
            return canonicalShuffledList(backing, typeName).toArray(a);
        }

        @Override
        public Stream<E> stream() {
            if (!RewindScheduler.isCollectionShuffleActive()) {
                return backing.stream();
            }
            return canonicalShuffledList(backing, typeName).stream();
        }

        @Override
        public boolean equals(Object o) {
            return o == this || backing.equals(o);
        }

        @Override
        public int hashCode() {
            return backing.hashCode();
        }
    }

    private static final class ShuffledCollectionView<E> extends AbstractCollection<E> {
        private final Collection<E> backing;
        private final String typeName;

        ShuffledCollectionView(Collection<E> backing, String typeName) {
            this.backing = backing;
            this.typeName = typeName;
        }

        @Override
        public Iterator<E> iterator() {
            if (!RewindScheduler.isCollectionShuffleActive()) {
                return backing.iterator();
            }
            return new ShuffledRemovingIterator<>(canonicalShuffledList(backing, typeName), backing);
        }

        @Override
        public int size() {
            return backing.size();
        }

        @Override
        public boolean isEmpty() {
            return backing.isEmpty();
        }

        @Override
        public boolean contains(Object o) {
            return backing.contains(o);
        }

        @Override
        public boolean add(E e) {
            return backing.add(e);
        }

        @Override
        public boolean remove(Object o) {
            return backing.remove(o);
        }

        @Override
        public boolean containsAll(Collection<?> c) {
            return backing.containsAll(c);
        }

        @Override
        public boolean addAll(Collection<? extends E> c) {
            return backing.addAll(c);
        }

        @Override
        public boolean removeAll(Collection<?> c) {
            return backing.removeAll(c);
        }

        @Override
        public boolean retainAll(Collection<?> c) {
            return backing.retainAll(c);
        }

        @Override
        public void clear() {
            backing.clear();
        }

        @Override
        public Object[] toArray() {
            if (!RewindScheduler.isCollectionShuffleActive()) {
                return backing.toArray();
            }
            return canonicalShuffledList(backing, typeName).toArray();
        }

        @Override
        public <T> T[] toArray(T[] a) {
            if (!RewindScheduler.isCollectionShuffleActive()) {
                return backing.toArray(a);
            }
            return canonicalShuffledList(backing, typeName).toArray(a);
        }

        @Override
        public Stream<E> stream() {
            if (!RewindScheduler.isCollectionShuffleActive()) {
                return backing.stream();
            }
            return canonicalShuffledList(backing, typeName).stream();
        }
    }

    static <K, V> Set<Map.Entry<K, V>> wrapMapEntrySetIfShuffle(
            Map<K, V> map, Set<Map.Entry<K, V>> set) {
        if (!RewindScheduler.isCollectionShuffleActive() || !isUnorderedMap(map)) {
            return set;
        }
        return new ShuffledSetView<>(set, map.getClass().getSimpleName() + ".entrySet");
    }

    static <K, V> Set<K> wrapMapKeySetIfShuffle(Map<K, V> map, Set<K> set) {
        if (!RewindScheduler.isCollectionShuffleActive() || !isUnorderedMap(map)) {
            return set;
        }
        return new ShuffledSetView<>(set, map.getClass().getSimpleName() + ".keySet");
    }

    static <K, V> Collection<V> wrapMapValuesIfShuffle(Map<K, V> map, Collection<V> values) {
        if (!RewindScheduler.isCollectionShuffleActive() || !isUnorderedMap(map)) {
            return values;
        }
        return new ShuffledCollectionView<>(values, map.getClass().getSimpleName() + ".values");
    }

    static <K, V> void runMapForEachBody(Map<K, V> map, BiConsumer<? super K, ? super V> action) {
        Objects.requireNonNull(action);
        if (!RewindScheduler.isCollectionShuffleActive() || !isUnorderedMap(map)) {
            map.forEach(action);
            return;
        }
        List<Map.Entry<K, V>> entries = canonicalShuffledList(
                map.entrySet(), map.getClass().getSimpleName() + ".forEach");
        for (int i = 0; i < entries.size(); i++) {
            Map.Entry<K, V> e = entries.get(i);
            action.accept(e.getKey(), e.getValue());
        }
    }

    public static <K, V> Set<Map.Entry<K, V>> mapEntrySet(Map<K, V> map) {
        return RewindCollectionHooks.mapEntrySet(map, "", 0);
    }

    public static <K, V> Set<K> mapKeySet(Map<K, V> map) {
        return RewindCollectionHooks.mapKeySet(map, "", 0);
    }

    public static <K, V> Collection<V> mapValues(Map<K, V> map) {
        return RewindCollectionHooks.mapValues(map, "", 0);
    }

    public static <K, V> void mapForEach(Map<K, V> map, BiConsumer<? super K, ? super V> action) {
        RewindCollectionHooks.mapForEach(map, action, "", 0);
    }

    public static <T> Iterator<T> iterableIterator(Iterable<T> iterable) {
        if (!RewindScheduler.isCollectionShuffleActive()
                || !(iterable instanceof Collection<?>)
                || !isUnorderedCollection((Collection<?>) iterable)) {
            return iterable.iterator();
        }
        Collection<T> col = (Collection<T>) iterable;
        return new ShuffledRemovingIterator<>(
                canonicalShuffledList(col, col.getClass().getSimpleName() + ".iterator"), col);
    }

    public static <T> Object[] collectionToArray(Collection<T> col) {
        if (!RewindScheduler.isCollectionShuffleActive() || !isUnorderedCollection(col)) {
            return col.toArray();
        }
        return canonicalShuffledList(col, col.getClass().getSimpleName() + ".toArray").toArray();
    }

    public static <T> T[] collectionToArray(Collection<?> col, T[] a) {
        if (!RewindScheduler.isCollectionShuffleActive() || !isUnorderedCollection(col)) {
            return col.toArray(a);
        }
        return canonicalShuffledList(col, col.getClass().getSimpleName() + ".toArray").toArray(a);
    }

    public static <T> Stream<T> collectionStream(Collection<T> col) {
        if (!RewindScheduler.isCollectionShuffleActive() || !isUnorderedCollection(col)) {
            return col.stream();
        }
        return canonicalShuffledList(col, col.getClass().getSimpleName() + ".stream").stream();
    }

    private static String methodSignatureKey(Method m) {
        StringBuilder sb = new StringBuilder();
        sb.append(m.getName()).append('(');
        Class<?>[] params = m.getParameterTypes();
        for (int i = 0; i < params.length; i++) {
            if (i > 0) sb.append(',');
            sb.append(params[i].getName());
        }
        sb.append(')').append(m.getReturnType().getName());
        sb.append('@').append(m.getDeclaringClass().getName());
        return sb.toString();
    }

    private static String fieldSignatureKey(Field f) {
        return f.getName() + ':' + f.getType().getName() + '@' + f.getDeclaringClass().getName();
    }

    private static Method[] maybeShuffleMethods(Method[] methods, String kind) {
        if (!RewindScheduler.isCollectionShuffleActive() || methods == null || methods.length <= 1) {
            return methods;
        }
        Arrays.sort(methods, Comparator.comparing(RewindHooks::methodSignatureKey));
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.shuffleCollection(Arrays.asList(methods), kind, RewindLoc.consume());
        }
        return methods;
    }

    private static Field[] maybeShuffleFields(Field[] fields, String kind) {
        if (!RewindScheduler.isCollectionShuffleActive() || fields == null || fields.length <= 1) {
            return fields;
        }
        Arrays.sort(fields, Comparator.comparing(RewindHooks::fieldSignatureKey));
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.shuffleCollection(Arrays.asList(fields), kind, RewindLoc.consume());
        }
        return fields;
    }

    public static Method[] afterClassGetDeclaredMethods(Method[] methods) {
        return maybeShuffleMethods(methods, "Class.getDeclaredMethods");
    }

    public static Field[] afterClassGetDeclaredFields(Field[] fields) {
        return maybeShuffleFields(fields, "Class.getDeclaredFields");
    }

    public static Method[] afterClassGetMethods(Method[] methods) {
        return maybeShuffleMethods(methods, "Class.getMethods");
    }

    public static Field[] afterClassGetFields(Field[] fields) {
        return maybeShuffleFields(fields, "Class.getFields");
    }

    private static String constructorSignatureKey(Constructor<?> c) {
        StringBuilder sb = new StringBuilder();
        sb.append(c.getDeclaringClass().getName()).append('(');
        Class<?>[] params = c.getParameterTypes();
        for (int i = 0; i < params.length; i++) {
            if (i > 0) sb.append(',');
            sb.append(params[i].getName());
        }
        sb.append(')');
        return sb.toString();
    }

    public static Constructor<?>[] afterClassGetDeclaredConstructors(Constructor<?>[] ctors) {
        if (ctors == null || ctors.length <= 1) {
            return ctors;
        }
        if (!RewindScheduler.isCollectionShuffleActive() && !RewindNonDexShims.isNonDexShuffleEnabled()) {
            return ctors;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (RewindScheduler.isCollectionShuffleActive() && sched != null) {
            Arrays.sort(ctors, Comparator.comparing(RewindHooks::constructorSignatureKey));
            sched.shuffleCollection(Arrays.asList(ctors), "Class.getDeclaredConstructors", RewindLoc.consume());
            return ctors;
        }
        long seed = sched != null
                ? sched.getConfig().seed
                : Long.getLong("rewind.seed", 0L).longValue();
        return RewindNonDexShims.shuffleClassMembers(ctors, seed);
    }

    public static long getTestEngineExecuteHookCount() {
        return TEST_ENGINE_EXECUTE_HOOK_COUNT.get();
    }

    public static long getParentRunnerRunLeafHookCount() {
        return PARENT_RUNNER_RUN_LEAF_HOOK_COUNT.get();
    }

    public static void onTestEngineExecuteEnter(Object engine, Object request) {
        TEST_ENGINE_EXECUTE_HOOK_COUNT.incrementAndGet();
    }

    public static void onTestEngineExecuteExit(Object engine, Object request, Throwable error) {
        if (error != null && RewindCapsuleV2Recorder.isEnabled()) {
            String descStr = safeDescribeTarget(engine, request, "junit-platform");
            RewindCapsuleV2Recorder.freezeOnFailure(descStr, error, true);
        }
    }

    public static void onParentRunnerRunLeafEnter(
            Object runner,
            Object statement,
            Object description,
            Object notifier
    ) {
        PARENT_RUNNER_RUN_LEAF_HOOK_COUNT.incrementAndGet();
        RewindAutoSession.enterManagedJUnit4Leaf();
    }

    public static Object wrapJUnit4StatementIfActive(Object statement, Object description) {
        if (statement == null || RewindScheduler.current() != null) {
            return statement;
        }
        if (!RewindAutoSession.isActivationRequested()) {
            return statement;
        }
        try {
            ClassLoader cl = statement.getClass().getClassLoader();
            if (cl == null) {
                cl = ClassLoader.getSystemClassLoader();
            }
            Class<?> ruleCls;
            try {
                ruleCls = Class.forName("dev.rewind.junit4.RewindJUnit4Rule", true, cl);
            } catch (ClassNotFoundException e) {
                ruleCls = Class.forName(
                        "dev.rewind.junit4.RewindJUnit4Rule",
                        true,
                        ClassLoader.getSystemClassLoader());
            }
            Method wrap = ruleCls.getMethod("wrapStatement", Object.class, Object.class);
            Object wrapped = wrap.invoke(null, statement, description);
            return wrapped != null ? wrapped : statement;
        } catch (Throwable t) {
            RewindAutoSession.onUnmanagedTestStart("junit4", String.valueOf(description),
                    "RewindJUnit4Rule unavailable: " + t);
            return statement;
        }
    }

    public static void onParentRunnerRunLeafExit(Object runner, Object description, Throwable error) {
        RewindAutoSession.exitManagedJUnit4Leaf();
        if (!RewindCapsuleV2Recorder.isEnabled()) {
            return;
        }
        String descStr = safeDescribeTarget(description, runner, "junit4");
        if (error != null) {
            RewindCapsuleV2Recorder.freezeOnFailure(descStr, error, true);
        } else {
            RewindCapsuleV2Recorder.recordWorkerPrefixTest(descStr);
            RewindCapsuleV2Recorder.resetOnPass();
        }
    }

    private static String safeDescribeTarget(Object primary, Object fallback, String defaultName) {
        if (primary != null) {
            try {
                if (primary instanceof Class<?>) {
                    return ((Class<?>) primary).getName();
                }
                String s = String.valueOf(primary);
                if (!s.trim().isEmpty()) {
                    return s;
                }
            } catch (Throwable ignored) {
            }
        }
        if (fallback != null) {
            try {
                return fallback.getClass().getName();
            } catch (Throwable ignored) {
            }
        }
        return defaultName;
    }

    public static Method[] classGetDeclaredMethods(Class<?> cls) {
        Method[] methods = cls.getDeclaredMethods();
        return maybeShuffleMethods(methods, "Class.getDeclaredMethods");
    }

    public static Field[] classGetDeclaredFields(Class<?> cls) {
        Field[] fields = cls.getDeclaredFields();
        return maybeShuffleFields(fields, "Class.getDeclaredFields");
    }

    public static Method[] classGetMethods(Class<?> cls) {
        Method[] methods = cls.getMethods();
        return maybeShuffleMethods(methods, "Class.getMethods");
    }

    public static Field[] classGetFields(Class<?> cls) {
        Field[] fields = cls.getFields();
        return maybeShuffleFields(fields, "Class.getFields");
    }

    public static <S> Iterator<S> serviceLoaderIterator(ServiceLoader<S> loader) {
        if (!RewindScheduler.isCollectionShuffleActive()) {
            return loader.iterator();
        }
        List<S> items = new ArrayList<>();
        Iterator<S> it = loader.iterator();
        while (it.hasNext()) {
            items.add(it.next());
        }
        if (items.size() > 1) {
            items.sort(Comparator.comparing(s -> s.getClass().getName()));
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.shuffleCollection(items, "ServiceLoader.iterator", RewindLoc.consume());
            }
        }
        return items.iterator();
    }

    // ---- Deterministic parallel streams ----

    public static <T> Stream<T> collectionParallelStream(Collection<T> col) {
        if (!RewindScheduler.isActive()) {
            return col.parallelStream();
        }
        return wrapParallelStream(Stream.class, collectionStream(col));
    }

    public static <T> Stream<T> streamParallel(Stream<T> stream) {
        if (!RewindScheduler.isActive()) {
            return stream.parallel();
        }
        if (Proxy.isProxyClass(stream.getClass())
                && Proxy.getInvocationHandler(stream) instanceof ParallelStreamHandler) {
            return stream;
        }
        return wrapParallelStream(Stream.class, stream.sequential());
    }

    public static IntStream intStreamParallel(IntStream s) {
        if (!RewindScheduler.isActive()) {
            return s.parallel();
        }
        if (Proxy.isProxyClass(s.getClass())
                && Proxy.getInvocationHandler(s) instanceof ParallelStreamHandler) {
            return s;
        }
        return wrapParallelStream(IntStream.class, s.sequential());
    }

    public static LongStream longStreamParallel(LongStream s) {
        if (!RewindScheduler.isActive()) {
            return s.parallel();
        }
        if (Proxy.isProxyClass(s.getClass())
                && Proxy.getInvocationHandler(s) instanceof ParallelStreamHandler) {
            return s;
        }
        return wrapParallelStream(LongStream.class, s.sequential());
    }

    public static DoubleStream doubleStreamParallel(DoubleStream s) {
        if (!RewindScheduler.isActive()) {
            return s.parallel();
        }
        if (Proxy.isProxyClass(s.getClass())
                && Proxy.getInvocationHandler(s) instanceof ParallelStreamHandler) {
            return s;
        }
        return wrapParallelStream(DoubleStream.class, s.sequential());
    }

    @SuppressWarnings("unchecked")
    private static <S> S wrapParallelStream(Class<S> iface, Object sequentialDelegate) {
        return (S) Proxy.newProxyInstance(
                iface.getClassLoader(),
                new Class<?>[] { iface },
                new ParallelStreamHandler(iface, sequentialDelegate));
    }

    private static void runChunkedParallel(int size, IntConsumer indexAction) {
        if (size <= 0) {
            return;
        }
        if (size == 1 || !RewindScheduler.isActive() || CURRENT_FJ_EXECUTOR.get() != null) {
            for (int i = 0; i < size; i++) {
                indexAction.accept(i);
            }
            return;
        }
        int chunks = Math.min(Math.max(2, availableProcessors()), size);
        List<Callable<Void>> tasks = new ArrayList<>(chunks);
        int base = size / chunks;
        int rem = size % chunks;
        int pos = 0;
        for (int c = 0; c < chunks; c++) {
            final int start = pos;
            final int end = start + base + (c < rem ? 1 : 0);
            pos = end;
            tasks.add(() -> {
                for (int i = start; i < end; i++) {
                    indexAction.accept(i);
                }
                return null;
            });
        }
        List<Future<Void>> futures = forkJoinCommonPool().invokeAll(tasks);
        for (int i = 0; i < futures.size(); i++) {
            try {
                futures.get(i).get();
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                throw new CompletionException(e);
            } catch (ExecutionException e) {
                Throwable cause = e.getCause();
                if (cause instanceof RuntimeException) {
                    throw (RuntimeException) cause;
                }
                if (cause instanceof Error) {
                    throw (Error) cause;
                }
                throw new CompletionException(cause);
            }
        }
    }

    private static final class ParallelStreamHandler implements InvocationHandler {
        private final Class<?> iface;
        private final Object delegate;

        ParallelStreamHandler(Class<?> iface, Object delegate) {
            this.iface = iface;
            this.delegate = delegate;
        }

        @Override
        @SuppressWarnings("unchecked")
        public Object invoke(Object proxy, Method method, Object[] args) throws Throwable {
            String name = method.getName();
            int paramCount = method.getParameterCount();
            if ("isParallel".equals(name) && paramCount == 0) {
                return Boolean.TRUE;
            }
            if ("parallel".equals(name) && paramCount == 0) {
                return proxy;
            }
            if ("sequential".equals(name) && paramCount == 0) {
                return delegate;
            }
            if ("forEach".equals(name) && paramCount == 1) {
                if (iface == Stream.class) {
                    Consumer<Object> action = Objects.requireNonNull((Consumer<Object>) args[0]);
                    List<Object> items = ((Stream<Object>) delegate).collect(Collectors.toList());
                    runChunkedParallel(items.size(), i -> action.accept(items.get(i)));
                    return null;
                }
                if (iface == IntStream.class) {
                    IntConsumer action = Objects.requireNonNull((IntConsumer) args[0]);
                    int[] arr = ((IntStream) delegate).toArray();
                    runChunkedParallel(arr.length, i -> action.accept(arr[i]));
                    return null;
                }
                if (iface == LongStream.class) {
                    LongConsumer action = Objects.requireNonNull((LongConsumer) args[0]);
                    long[] arr = ((LongStream) delegate).toArray();
                    runChunkedParallel(arr.length, i -> action.accept(arr[i]));
                    return null;
                }
                if (iface == DoubleStream.class) {
                    DoubleConsumer action = Objects.requireNonNull((DoubleConsumer) args[0]);
                    double[] arr = ((DoubleStream) delegate).toArray();
                    runChunkedParallel(arr.length, i -> action.accept(arr[i]));
                    return null;
                }
            }
            Object result;
            try {
                result = method.invoke(delegate, args);
            } catch (InvocationTargetException ite) {
                throw ite.getCause();
            }
            if (result == delegate) {
                return proxy;
            }
            if (result instanceof Stream) {
                return wrapParallelStream(Stream.class, result);
            }
            if (result instanceof IntStream) {
                return wrapParallelStream(IntStream.class, result);
            }
            if (result instanceof LongStream) {
                return wrapParallelStream(LongStream.class, result);
            }
            if (result instanceof DoubleStream) {
                return wrapParallelStream(DoubleStream.class, result);
            }
            return result;
        }
    }
}
