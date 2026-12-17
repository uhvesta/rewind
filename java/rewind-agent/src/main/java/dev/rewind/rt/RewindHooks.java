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
import java.lang.invoke.CallSite;
import java.lang.invoke.LambdaConversionException;
import java.lang.invoke.LambdaMetafactory;
import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandleInfo;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import java.lang.ref.Reference;
import java.lang.ref.ReferenceQueue;
import java.lang.ref.WeakReference;
import java.lang.reflect.AccessibleObject;
import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.lang.reflect.InvocationHandler;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.lang.reflect.Modifier;
import java.lang.reflect.Proxy;
import java.math.BigDecimal;
import java.math.BigInteger;
import java.net.Authenticator;
import java.net.BindException;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.ProtocolFamily;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.SocketAddress;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.channels.Channel;
import java.nio.channels.DatagramChannel;
import java.nio.channels.FileChannel;
import java.nio.channels.GatheringByteChannel;
import java.nio.channels.ReadableByteChannel;
import java.nio.channels.ScatteringByteChannel;
import java.nio.channels.SeekableByteChannel;
import java.nio.channels.SelectionKey;
import java.nio.channels.Selector;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.nio.channels.WritableByteChannel;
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
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Calendar;
import java.util.Collection;
import java.util.Collections;
import java.util.Comparator;
import java.util.ConcurrentModificationException;
import java.util.Date;
import java.util.DoubleSummaryStatistics;
import java.util.HashMap;
import java.util.HashSet;
import java.util.IdentityHashMap;
import java.util.IntSummaryStatistics;
import java.util.Iterator;
import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.LinkedList;
import java.util.List;
import java.util.Locale;
import java.util.LongSummaryStatistics;
import java.util.Map;
import java.util.NoSuchElementException;
import java.util.Objects;
import java.util.Optional;
import java.util.OptionalDouble;
import java.util.OptionalInt;
import java.util.OptionalLong;
import java.util.PriorityQueue;
import java.util.Properties;
import java.util.Random;
import java.util.ServiceLoader;
import java.util.Set;
import java.util.Spliterator;
import java.util.TimeZone;
import java.util.TreeMap;
import java.util.TreeSet;
import java.util.UUID;
import java.util.WeakHashMap;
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
import java.util.concurrent.atomic.AtomicIntegerFieldUpdater;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.atomic.AtomicLongFieldUpdater;
import java.util.concurrent.atomic.AtomicReferenceFieldUpdater;
import java.util.concurrent.locks.Condition;
import java.util.concurrent.locks.LockSupport;
import java.util.concurrent.locks.ReentrantLock;
import java.util.function.BiConsumer;
import java.util.function.BiFunction;
import java.util.function.BinaryOperator;
import java.util.function.Consumer;
import java.util.function.DoubleBinaryOperator;
import java.util.function.DoubleConsumer;
import java.util.function.IntBinaryOperator;
import java.util.function.IntConsumer;
import java.util.function.IntFunction;
import java.util.function.LongBinaryOperator;
import java.util.function.LongConsumer;
import java.util.function.ObjDoubleConsumer;
import java.util.function.ObjIntConsumer;
import java.util.function.ObjLongConsumer;
import java.util.function.Supplier;
import java.util.stream.BaseStream;
import java.util.stream.Collector;
import java.util.stream.Collectors;
import java.util.stream.DoubleStream;
import java.util.stream.IntStream;
import java.util.stream.LongStream;
import java.util.stream.Stream;
import java.util.stream.StreamSupport;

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

    public static final class AtomicFieldInfo {
        public final String fieldId;
        public final String descriptor;

        AtomicFieldInfo(String fieldId, String descriptor) {
            this.fieldId = fieldId;
            this.descriptor = descriptor;
        }
    }

    private static final Object ATOMIC_UPDATER_LOCK = new Object();
    private static final ReferenceQueue<Object> ATOMIC_UPDATER_QUEUE = new ReferenceQueue<>();
    private static final Map<WeakIdentityKey, AtomicFieldInfo> ATOMIC_UPDATERS = new HashMap<>();

    private static final Object WRAPPED_MH_LOCK = new Object();
    private static final ReferenceQueue<Object> WRAPPED_MH_QUEUE = new ReferenceQueue<>();
    private static final Map<WeakIdentityKey, MethodHandle> WRAPPED_METHOD_HANDLES = new HashMap<>();

    private static void expungeWrappedMethodHandlesLocked() {
        Reference<?> ref;
        while ((ref = WRAPPED_MH_QUEUE.poll()) != null) {
            WRAPPED_METHOD_HANDLES.remove(ref);
        }
    }

    private static MethodHandle unwrapMethodHandleLocked(MethodHandle mh) {
        MethodHandle curr = mh;
        for (int i = 0; i < 16 && curr != null; i++) {
            MethodHandle next = WRAPPED_METHOD_HANDLES.get(new WeakIdentityKey(curr, null));
            if (next == null || next == curr) {
                break;
            }
            curr = next;
        }
        return curr;
    }

    public static MethodHandle registerWrappedMethodHandle(MethodHandle wrapped, MethodHandle underlying) {
        if (wrapped == null || underlying == null || wrapped == underlying) {
            return wrapped;
        }
        synchronized (WRAPPED_MH_LOCK) {
            expungeWrappedMethodHandlesLocked();
            MethodHandle root = unwrapMethodHandleLocked(underlying);
            WRAPPED_METHOD_HANDLES.put(new WeakIdentityKey(wrapped, WRAPPED_MH_QUEUE), root);
        }
        return wrapped;
    }

    public static MethodHandle unwrapMethodHandle(MethodHandle mh) {
        if (mh == null) {
            return null;
        }
        synchronized (WRAPPED_MH_LOCK) {
            expungeWrappedMethodHandlesLocked();
            return unwrapMethodHandleLocked(mh);
        }
    }
    private static final AtomicLong NEXT_UNREGISTERED_UPDATER_ID = new AtomicLong();

    private static volatile boolean authenticatorSetDefaultCalled = false;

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

    static boolean hasSelectorWakeup(Selector sel) {
        if (sel == null) return false;
        synchronized (SELECTOR_LOCK) {
            expungeStaleSelectorsLocked();
            AtomicBoolean flag = SELECTOR_WAKEUPS.get(new WeakIdentityKey(sel, null));
            return flag != null && flag.get();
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
        boolean newlyRecordedPreCancel = false;
        synchronized (TIMER_TASK_LOCK) {
            expungeStaleTimerTasksLocked();
            WeakIdentityKey lookup = new WeakIdentityKey(task, null);
            entry = TIMER_TASKS.get(lookup);
            if (entry == null) {
                entry = RewindTimer.cancelledMarkerEntry();
                TIMER_TASKS.put(new WeakIdentityKey(task, TIMER_TASK_QUEUE), entry);
                newlyRecordedPreCancel = true;
            }
        }
        if (!newlyRecordedPreCancel) {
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
        synchronized (FUTURE_COMPLETION_HB) {
            drainFutureQueue();
            FUTURE_COMPLETION_HB.clear();
        }
        clearCfHubWaitersForSession();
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

    static String resolveLoc(String sourceFile, int line) {
        if (line < 0) {
            return sourceFile != null ? sourceFile : "";
        }
        return fileLoc(sourceFile, line);
    }

    static String resolveCallerLoc(String sourceFile, int line) {
        if (line < 0 && sourceFile != null && !sourceFile.isEmpty()) {
            return sourceFile;
        }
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
        onFieldAccess(owner, owner, name, "", false, isWrite, false, sourceFile, line);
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
        onFieldAccess(target, owner, name, "", false, isWrite, isVolatile, sourceFile, line);
    }

    public static void onFieldAccess(
            Object target,
            String owner,
            String name,
            String descriptor,
            boolean isWrite,
            boolean isVolatile,
            String sourceFile,
            int line
    ) {
        onFieldAccess(target, owner, name, descriptor, false, isWrite, isVolatile, sourceFile, line);
    }

    public static void onFieldAccess(
            Object target,
            String owner,
            String name,
            String descriptor,
            boolean ownerCanonical,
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
        sched.onFieldAccess(
                target,
                owner,
                name,
                descriptor,
                ownerCanonical,
                isWrite,
                isVolatile,
                normalizeLoc(owner, sourceFile, line));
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
        boolean deferredRetire = onReflectiveFieldWriteBefore(field, target, sourceFile, line);
        onReflectiveFieldWriteAfter(deferredRetire, field, target, sourceFile, line);
    }

    public static boolean onReflectiveFieldWriteBefore(Field field, Object target, String sourceFile, int line) {
        if (field == null) {
            return false;
        }
        boolean isStatic = Modifier.isStatic(field.getModifiers());
        boolean deferredRetire = isStatic && RewindStaticUndoLog.onBeforeReflectivePutStaticOrDefer(field);
        if (Thread.currentThread() == RewindScheduler.FAST_SINGLE_THREAD || !RewindScheduler.isActive()) {
            return deferredRetire;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && !sched.canFastSkipSingleThreadFieldAccess()) {
            String owner = field.getDeclaringClass().getName().replace('.', '/');
            String name = field.getName();
            String descriptor = RewindVarHandles.fieldDescriptor(field.getType());
            sched.onFieldAccessDeferred(
                    isStatic ? field.getDeclaringClass() : (target != null ? target : field.getDeclaringClass()),
                    owner,
                    name,
                    descriptor,
                    true,
                    true,
                    Modifier.isVolatile(field.getModifiers()),
                    normalizeLoc(owner, sourceFile, line));
        }
        return deferredRetire;
    }

    public static void onReflectiveFieldWriteAfter(boolean deferredRetire, Field field) {
        onReflectiveFieldWriteAfter(deferredRetire, field, null, "", 0);
    }

    public static void onReflectiveFieldWriteAfter(
            boolean deferredRetire, Field field, Object target, String sourceFile, int line) {
        if (deferredRetire) {
            RewindStaticUndoLog.requireRetireForReflectiveField(field);
        }
        if (field == null) {
            return;
        }
        String owner = field.getDeclaringClass().getName().replace('.', '/');
        String name = field.getName();
        invalidateField(owner, name);
        boolean isStatic = Modifier.isStatic(field.getModifiers());
        Object effectiveTarget = isStatic ? field.getDeclaringClass() : target;
        if (effectiveTarget == null
                || Thread.currentThread() == RewindScheduler.FAST_SINGLE_THREAD
                || !RewindScheduler.isActive()) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            String descriptor = RewindVarHandles.fieldDescriptor(field.getType());
            sched.commitDeferredFieldWrite(
                    effectiveTarget,
                    owner,
                    name,
                    descriptor,
                    true,
                    Modifier.isVolatile(field.getModifiers()),
                    normalizeLoc(owner, sourceFile, line));
        }
    }

    public static void onLookupFindSetter(Class<?> refc, String name) {
        if (refc != null && name != null) {
            invalidateField(refc.getName().replace('.', '/'), name);
        }
    }

    public static void onLookupFindStaticSetter(Class<?> refc, String name) {
        onLookupFindSetter(refc, name);
        RewindStaticUndoLog.onBeforeStaticSetterMethodHandle(refc, name);
    }

    public static MethodHandle onLookupFindStaticSetter(
            MethodHandle mh, Class<?> refc, String name, Class<?> type) {
        onLookupFindSetter(refc, name);
        return RewindStaticUndoLog.onLdcStaticSetterMethodHandle(
                mh, refc, name, RewindVarHandles.fieldDescriptor(type));
    }

    public static void onUnreflectSetter(Field field) {
        RewindStaticUndoLog.onBeforeStaticSetterMethodHandle(field);
    }

    public static MethodHandle onUnreflectSetter(MethodHandle mh, Field field) {
        return RewindStaticUndoLog.onUnreflectStaticSetterMethodHandle(mh, field);
    }

    public static MethodHandle lookupFindStaticSetter(
            MethodHandles.Lookup lookup, Class<?> refc, String name, Class<?> type)
            throws NoSuchFieldException, IllegalAccessException {
        onLookupFindSetter(refc, name);
        MethodHandle mh = lookup.findStaticSetter(refc, name, type);
        return onLookupFindStaticSetter(mh, refc, name, type);
    }

    public static MethodHandle lookupUnreflectSetter(MethodHandles.Lookup lookup, Field field)
            throws IllegalAccessException {
        onFieldSetAccessible(field, true);
        MethodHandle mh = lookup.unreflectSetter(field);
        return onUnreflectSetter(mh, field);
    }

    public static MethodHandle lookupFindVirtual(
            MethodHandles.Lookup lookup, Class<?> refc, String name, MethodType type)
            throws NoSuchMethodException, IllegalAccessException {
        MethodHandle mh = lookup.findVirtual(refc, name, type);
        return RewindVarHandleSupport.afterLookupFindVirtual(lookup, refc, name, type, mh);
    }

    public static MethodHandle lookupFindStatic(
            MethodHandles.Lookup lookup, Class<?> refc, String name, MethodType type)
            throws NoSuchMethodException, IllegalAccessException {
        MethodHandle mh = lookup.findStatic(refc, name, type);
        return RewindVarHandleSupport.afterLookupFindStatic(lookup, refc, name, type, mh);
    }

    public static MethodHandle lookupBind(
            MethodHandles.Lookup lookup, Object receiver, String name, MethodType type)
            throws NoSuchMethodException, IllegalAccessException {
        MethodHandle mh = lookup.bind(receiver, name, type);
        return RewindVarHandleSupport.afterLookupBind(lookup, receiver, name, type, mh);
    }

    public static MethodHandle lookupUnreflect(MethodHandles.Lookup lookup, Method method)
            throws IllegalAccessException {
        MethodHandle mh = lookup.unreflect(method);
        return RewindVarHandleSupport.afterLookupUnreflect(lookup, method, mh);
    }

    public static MethodHandleInfo lookupRevealDirect(MethodHandles.Lookup lookup, MethodHandle target) {
        return lookup.revealDirect(unwrapMethodHandle(target));
    }

    public static CallSite lambdaMetafactory(
            MethodHandles.Lookup caller,
            String interfaceMethodName,
            MethodType factoryType,
            MethodType samMethodType,
            MethodHandle implMethod,
            MethodType instantiatedMethodType) throws LambdaConversionException {
        return LambdaMetafactory.metafactory(
                caller,
                interfaceMethodName,
                factoryType,
                samMethodType,
                unwrapMethodHandle(implMethod),
                instantiatedMethodType);
    }

    public static CallSite lambdaAltMetafactory(
            MethodHandles.Lookup caller,
            String interfaceMethodName,
            MethodType factoryType,
            Object... args) throws LambdaConversionException {
        if (args != null && args.length >= 2 && args[1] instanceof MethodHandle) {
            MethodHandle impl = (MethodHandle) args[1];
            MethodHandle unwrapped = unwrapMethodHandle(impl);
            if (unwrapped != impl) {
                Object[] copy = args.clone();
                copy[1] = unwrapped;
                return LambdaMetafactory.altMetafactory(caller, interfaceMethodName, factoryType, copy);
            }
        }
        return LambdaMetafactory.altMetafactory(caller, interfaceMethodName, factoryType, args);
    }

    public static void authenticatorSetDefault(Authenticator a) {
        authenticatorSetDefaultCalled = true;
        Authenticator.setDefault(a);
    }

    public static void resetAuthenticatorSetDefaultCalled() {
        authenticatorSetDefaultCalled = false;
    }

    public static boolean consumeAuthenticatorSetDefaultCalled() {
        boolean called = authenticatorSetDefaultCalled;
        authenticatorSetDefaultCalled = false;
        return called;
    }

    @SuppressWarnings("unused")
    private static void noteAuthenticatorSetDefaultFilter() {
        authenticatorSetDefaultCalled = true;
    }

    @SuppressWarnings("unused")
    private static Object foldNewUpdater2(Object updater, Class<?> tclass, String fieldName) {
        registerAtomicFieldUpdater(updater, tclass, fieldName);
        return updater;
    }

    @SuppressWarnings("unused")
    private static Object foldNewUpdater3(
            Object updater, Class<?> tclass, Class<?> vclass, String fieldName) {
        registerAtomicFieldUpdater(updater, tclass, fieldName);
        return updater;
    }

    private static MethodHandle findHookStatic(String name, MethodType type) {
        try {
            return MethodHandles.lookup().findStatic(RewindHooks.class, name, type);
        } catch (Throwable t) {
            return null;
        }
    }

    private static final MethodHandle DISPATCH_REFLECTIVE_FIELD_SET = findHookStatic(
            "dispatchReflectiveFieldSet",
            MethodType.methodType(Object.class, Field.class, MethodHandle.class, Object[].class));
    private static final MethodHandle DISPATCH_FIELD_SET_ACCESSIBLE = findHookStatic(
            "dispatchFieldSetAccessible",
            MethodType.methodType(Object.class, Field.class, MethodHandle.class, Object[].class));
    private static final MethodHandle DISPATCH_METHOD_INVOKE = findHookStatic(
            "dispatchMethodInvoke",
            MethodType.methodType(Object.class, Method.class, MethodHandle.class, Object[].class));
    private static final MethodHandle DISPATCH_BYTE_BUFFER_ALIAS = findHookStatic(
            "dispatchByteBufferAlias",
            MethodType.methodType(Object.class, ByteBuffer.class, String.class, MethodHandle.class, Object[].class));

    @SuppressWarnings("unused")
    private static Object dispatchReflectiveFieldSet(
            Field boundField, MethodHandle mhBoxed, Object[] args) throws Throwable {
        Field field;
        Object target;
        if (boundField != null) {
            field = boundField;
            target = (args != null && args.length >= 1) ? args[0] : null;
        } else {
            field = (args != null && args.length >= 1 && args[0] instanceof Field) ? (Field) args[0] : null;
            target = (args != null && args.length >= 2) ? args[1] : null;
        }
        boolean deferredRetire = onReflectiveFieldWriteBefore(field, target, "", 0);
        Object res = mhBoxed.invokeExact(args);
        onReflectiveFieldWriteAfter(deferredRetire, field, target, "", 0);
        return res;
    }

    @SuppressWarnings("unused")
    private static Object dispatchFieldSetAccessible(
            Field boundField, MethodHandle mhBoxed, Object[] args) throws Throwable {
        Field field;
        Object flagArg;
        if (boundField != null) {
            field = boundField;
            flagArg = (args != null && args.length >= 1) ? args[0] : null;
        } else {
            field = (args != null && args.length >= 1 && args[0] instanceof Field) ? (Field) args[0] : null;
            flagArg = (args != null && args.length >= 2) ? args[1] : null;
        }
        Object res = mhBoxed.invokeExact(args);
        if (field != null && Boolean.TRUE.equals(flagArg)) {
            onFieldSetAccessible(field, true);
        }
        return res;
    }

    @SuppressWarnings("unused")
    private static Object dispatchMethodInvoke(
            Method boundMethod, MethodHandle mhBoxed, Object[] args) throws Throwable {
        Method m;
        Object target;
        Object[] invokeArgs;
        if (boundMethod != null) {
            m = boundMethod;
            target = (args != null && args.length >= 1) ? args[0] : null;
            invokeArgs = (args != null && args.length >= 2 && args[1] instanceof Object[])
                    ? (Object[]) args[1]
                    : null;
        } else {
            m = (args != null && args.length >= 1 && args[0] instanceof Method) ? (Method) args[0] : null;
            target = (args != null && args.length >= 2) ? args[1] : null;
            invokeArgs = (args != null && args.length >= 3 && args[2] instanceof Object[])
                    ? (Object[]) args[2]
                    : null;
        }
        if (shouldInterceptMethodInvoke(m)) {
            return methodInvoke(m, target, invokeArgs);
        }
        boolean defer = onMethodInvokeBefore(m, target, invokeArgs, "", 0);
        Object res = mhBoxed.invokeExact(args);
        return onMethodInvokeAfter(defer, res, m, target, invokeArgs, "", 0);
    }

    @SuppressWarnings("unused")
    private static Object dispatchByteBufferAlias(
            ByteBuffer boundBuf, String methodName, MethodHandle mhBoxed, Object[] args) throws Throwable {
        ByteBuffer source;
        int argOffset;
        if (boundBuf != null) {
            source = boundBuf;
            argOffset = 0;
        } else {
            source = (args != null && args.length >= 1 && args[0] instanceof ByteBuffer)
                    ? (ByteBuffer) args[0]
                    : null;
            argOffset = 1;
        }
        int argCount = args != null ? args.length - argOffset : 0;
        int pos = 0;
        if (source != null
                && (("slice".equals(methodName) && argCount == 0) || "alignedSlice".equals(methodName))) {
            pos = source.position();
        }
        Object res = mhBoxed.invokeExact(args);
        if (source != null && res instanceof ByteBuffer) {
            ByteBuffer derived = (ByteBuffer) res;
            if ("duplicate".equals(methodName) || "asReadOnlyBuffer".equals(methodName)) {
                RewindVarHandles.registerByteBufferDuplicateOrReadOnly(source, derived);
            } else if ("slice".equals(methodName)) {
                if (argCount == 2 && args[argOffset] instanceof Integer) {
                    RewindVarHandles.registerByteBufferSlice(
                            source, derived, ((Integer) args[argOffset]).intValue());
                } else if (argCount == 0) {
                    RewindVarHandles.registerByteBufferSlice(source, derived, pos);
                }
            } else if ("alignedSlice".equals(methodName)
                    && argCount == 1 && args[argOffset] instanceof Integer) {
                RewindVarHandles.registerByteBufferAlignedSlice(
                        source, derived, pos, ((Integer) args[argOffset]).intValue());
            }
        }
        return res;
    }

    private static MethodHandle wrapWithArrayDispatcher(MethodHandle mh, MethodHandle boundDispatcher) {
        if (mh == null || boundDispatcher == null) {
            return mh;
        }
        try {
            MethodType origType = mh.type();
            int n = origType.parameterCount();
            MethodHandle mhBoxed = mh.asFixedArity()
                    .asSpreader(Object[].class, n)
                    .asType(MethodType.methodType(Object.class, Object[].class));
            MethodHandle dispatcher = boundDispatcher.bindTo(mhBoxed);
            MethodHandle wrapped = dispatcher.asCollector(Object[].class, n).asType(origType);
            if (mh.isVarargsCollector() && n > 0 && origType.parameterType(n - 1).isArray()) {
                wrapped = wrapped.asVarargsCollector(origType.parameterType(n - 1));
            }
            return registerWrappedMethodHandle(wrapped, mh);
        } catch (Throwable t) {
            return mh;
        }
    }

    private static MethodHandle wrapReflectiveFieldSet(MethodHandle mh, Field boundField) {
        if (DISPATCH_REFLECTIVE_FIELD_SET == null) {
            return mh;
        }
        return wrapWithArrayDispatcher(mh, DISPATCH_REFLECTIVE_FIELD_SET.bindTo(boundField));
    }

    private static MethodHandle wrapFieldSetAccessible(MethodHandle mh, Field boundField) {
        if (DISPATCH_FIELD_SET_ACCESSIBLE == null) {
            return mh;
        }
        return wrapWithArrayDispatcher(mh, DISPATCH_FIELD_SET_ACCESSIBLE.bindTo(boundField));
    }

    private static MethodHandle wrapMethodInvoke(MethodHandle mh, Method boundMethod) {
        if (DISPATCH_METHOD_INVOKE == null) {
            return mh;
        }
        return wrapWithArrayDispatcher(mh, DISPATCH_METHOD_INVOKE.bindTo(boundMethod));
    }

    private static MethodHandle wrapByteBufferAlias(
            MethodHandle mh, ByteBuffer boundBuf, String methodName) {
        if (DISPATCH_BYTE_BUFFER_ALIAS == null) {
            return mh;
        }
        MethodHandle bound = MethodHandles.insertArguments(
                DISPATCH_BYTE_BUFFER_ALIAS, 0, boundBuf, methodName);
        return wrapWithArrayDispatcher(mh, bound);
    }

    private static boolean isFieldReflectiveSetMethod(Method method) {
        if (method == null || method.getDeclaringClass() != Field.class
                || method.getReturnType() != void.class
                || method.getParameterCount() != 2) {
            return false;
        }
        Class<?>[] params = method.getParameterTypes();
        return isFieldReflectiveSetSignature(method.getName(), params[0], params[1]);
    }

    private static boolean isFieldReflectiveSetMethod(String name, MethodType type) {
        if (name == null || type == null || type.returnType() != void.class || type.parameterCount() != 2) {
            return false;
        }
        return isFieldReflectiveSetSignature(name, type.parameterType(0), type.parameterType(1));
    }

    private static boolean isFieldReflectiveSetSignature(String name, Class<?> p0, Class<?> p1) {
        if (p0 != Object.class || p1 == null || name == null) {
            return false;
        }
        switch (name) {
            case "set":
                return p1 == Object.class;
            case "setBoolean":
                return p1 == boolean.class;
            case "setByte":
                return p1 == byte.class;
            case "setChar":
                return p1 == char.class;
            case "setShort":
                return p1 == short.class;
            case "setInt":
                return p1 == int.class;
            case "setLong":
                return p1 == long.class;
            case "setFloat":
                return p1 == float.class;
            case "setDouble":
                return p1 == double.class;
            default:
                return false;
        }
    }

    private static boolean isSetAccessibleSingleType(MethodType type) {
        return type != null
                && type.returnType() == void.class
                && type.parameterCount() == 1
                && type.parameterType(0) == boolean.class;
    }

    private static boolean isMethodInvokeType(MethodType type) {
        return type != null
                && type.returnType() == Object.class
                && type.parameterCount() == 2
                && type.parameterType(0) == Object.class
                && type.parameterType(1) == Object[].class;
    }

    private static boolean isByteBufferAliasMethod(String name, MethodType type) {
        if (name == null || type == null || !ByteBuffer.class.isAssignableFrom(type.returnType())) {
            return false;
        }
        int n = type.parameterCount();
        if ("duplicate".equals(name) || "asReadOnlyBuffer".equals(name)) {
            return n == 0;
        }
        if ("slice".equals(name)) {
            return n == 0 || (n == 2 && type.parameterType(0) == int.class && type.parameterType(1) == int.class);
        }
        if ("alignedSlice".equals(name)) {
            return n == 1 && type.parameterType(0) == int.class;
        }
        return false;
    }

    static MethodHandle wrapCommonLookupFindVirtual(
            MethodHandles.Lookup lookup, Class<?> refc, String name, MethodType type, MethodHandle mh) {
        if (mh == null || refc == null || name == null) {
            return mh;
        }
        if (refc == MethodHandles.Lookup.class) {
            return redirectLookupMethod(lookup, name, type, null, mh);
        }
        if (refc == Field.class && isFieldReflectiveSetMethod(name, type)) {
            return wrapReflectiveFieldSet(mh, null);
        }
        if ((refc == Field.class || refc == AccessibleObject.class)
                && "setAccessible".equals(name) && isSetAccessibleSingleType(type)) {
            return wrapFieldSetAccessible(mh, null);
        }
        if (refc == Method.class && "invoke".equals(name) && isMethodInvokeType(type)) {
            return wrapMethodInvoke(mh, null);
        }
        if (ByteBuffer.class.isAssignableFrom(refc) && isByteBufferAliasMethod(name, type)) {
            return wrapByteBufferAlias(mh, null, name);
        }
        return mh;
    }

    static MethodHandle wrapCommonLookupFindStatic(
            MethodHandles.Lookup lookup, Class<?> refc, String name, MethodType type, MethodHandle mh) {
        if (mh == null || refc == null || name == null) {
            return mh;
        }
        if ((refc == AtomicIntegerFieldUpdater.class || refc == AtomicLongFieldUpdater.class)
                && "newUpdater".equals(name)
                && mh.type().parameterCount() == 2) {
            MethodHandle post = findHookStatic("foldNewUpdater2",
                    MethodType.methodType(Object.class, Object.class, Class.class, String.class));
            if (post != null) {
                MethodHandle adapted = post.asType(MethodType.methodType(
                        mh.type().returnType(), mh.type().returnType(), Class.class, String.class));
                return registerWrappedMethodHandle(MethodHandles.foldArguments(adapted, mh), mh);
            }
        }
        if (refc == AtomicReferenceFieldUpdater.class
                && "newUpdater".equals(name)
                && mh.type().parameterCount() == 3) {
            MethodHandle post = findHookStatic("foldNewUpdater3",
                    MethodType.methodType(Object.class, Object.class, Class.class, Class.class, String.class));
            if (post != null) {
                MethodHandle adapted = post.asType(MethodType.methodType(
                        mh.type().returnType(), mh.type().returnType(), Class.class, Class.class, String.class));
                return registerWrappedMethodHandle(MethodHandles.foldArguments(adapted, mh), mh);
            }
        }
        if (refc == Authenticator.class && "setDefault".equals(name)) {
            MethodHandle note = findHookStatic("noteAuthenticatorSetDefaultFilter", MethodType.methodType(void.class));
            if (note != null) {
                return registerWrappedMethodHandle(MethodHandles.foldArguments(mh, note), mh);
            }
        }
        if (refc == LambdaMetafactory.class) {
            if ("metafactory".equals(name)
                    && type != null
                    && type.parameterCount() == 6
                    && type.returnType() == CallSite.class) {
                MethodHandle target = findHookStatic("lambdaMetafactory", type);
                if (target != null) {
                    if (!target.type().equals(mh.type())) {
                        target = target.asType(mh.type());
                    }
                    return registerWrappedMethodHandle(target, mh);
                }
            }
            if ("altMetafactory".equals(name)
                    && type != null
                    && type.parameterCount() == 4
                    && type.returnType() == CallSite.class) {
                MethodHandle target = findHookStatic("lambdaAltMetafactory", type);
                if (target != null) {
                    if (!target.type().equals(mh.type())) {
                        target = target.asType(mh.type());
                    }
                    if (mh.isVarargsCollector() && type.parameterType(3).isArray() && !target.isVarargsCollector()) {
                        target = target.asVarargsCollector(type.parameterType(3));
                    }
                    return registerWrappedMethodHandle(target, mh);
                }
            }
        }
        return mh;
    }

    static MethodHandle wrapCommonLookupBind(
            MethodHandles.Lookup lookup, Object receiver, String name, MethodType type, MethodHandle mh) {
        if (receiver == null || mh == null || name == null) {
            return mh;
        }
        if (receiver instanceof MethodHandles.Lookup) {
            return redirectLookupMethod(lookup, name, type, (MethodHandles.Lookup) receiver, mh);
        }
        if (receiver instanceof Field) {
            Field boundField = (Field) receiver;
            if (isFieldReflectiveSetMethod(name, type)) {
                return wrapReflectiveFieldSet(mh, boundField);
            }
            if ("setAccessible".equals(name) && isSetAccessibleSingleType(type)) {
                return wrapFieldSetAccessible(mh, boundField);
            }
        }
        if (receiver instanceof Method && "invoke".equals(name) && isMethodInvokeType(type)) {
            return wrapMethodInvoke(mh, (Method) receiver);
        }
        if (receiver instanceof ByteBuffer && isByteBufferAliasMethod(name, type)) {
            return wrapByteBufferAlias(mh, (ByteBuffer) receiver, name);
        }
        return mh;
    }

    static MethodHandle wrapCommonLookupUnreflect(
            MethodHandles.Lookup lookup, Method method, MethodHandle mh) {
        if (method == null || mh == null) {
            return mh;
        }
        Class<?> decl = method.getDeclaringClass();
        String name = method.getName();
        MethodType type = MethodType.methodType(method.getReturnType(), method.getParameterTypes());
        if (decl == MethodHandles.Lookup.class) {
            return redirectLookupMethod(lookup, name, type, null, mh);
        }
        if (!Modifier.isStatic(method.getModifiers())) {
            if (decl == Field.class && isFieldReflectiveSetMethod(method)) {
                return wrapReflectiveFieldSet(mh, null);
            }
            if ((decl == Field.class || decl == AccessibleObject.class)
                    && "setAccessible".equals(name) && isSetAccessibleSingleType(type)) {
                return wrapFieldSetAccessible(mh, null);
            }
            if (decl == Method.class && "invoke".equals(name) && isMethodInvokeType(type)) {
                return wrapMethodInvoke(mh, null);
            }
            if (ByteBuffer.class.isAssignableFrom(decl) && isByteBufferAliasMethod(name, type)) {
                return wrapByteBufferAlias(mh, null, name);
            }
        }
        return wrapCommonLookupFindStatic(lookup, decl, name, type, mh);
    }

    private static MethodHandle redirectLookupMethod(
            MethodHandles.Lookup callerLookup,
            String name,
            MethodType type,
            MethodHandles.Lookup boundLookup,
            MethodHandle fallback) {
        String hookName;
        if ("findStaticSetter".equals(name)) {
            hookName = "lookupFindStaticSetter";
        } else if ("unreflectSetter".equals(name)) {
            hookName = "lookupUnreflectSetter";
        } else if ("findVirtual".equals(name)) {
            hookName = "lookupFindVirtual";
        } else if ("findStatic".equals(name)) {
            hookName = "lookupFindStatic";
        } else if ("bind".equals(name)) {
            hookName = "lookupBind";
        } else if ("unreflect".equals(name)) {
            hookName = "lookupUnreflect";
        } else if ("revealDirect".equals(name)) {
            hookName = "lookupRevealDirect";
        } else {
            return fallback;
        }
        MethodType hookType = MethodType.methodType(
                type.returnType(),
                concatenateLookupParam(type.parameterArray()));
        try {
            MethodHandle target = (callerLookup != null ? callerLookup : MethodHandles.lookup())
                    .findStatic(RewindHooks.class, hookName, hookType);
            if (boundLookup != null) {
                target = target.bindTo(boundLookup);
            }
            return registerWrappedMethodHandle(target.asType(fallback.type()), fallback);
        } catch (Throwable t) {
            return fallback;
        }
    }

    private static Class<?>[] concatenateLookupParam(Class<?>[] params) {
        Class<?>[] out = new Class<?>[params.length + 1];
        out[0] = MethodHandles.Lookup.class;
        System.arraycopy(params, 0, out, 1, params.length);
        return out;
    }

    public static void registerAtomicFieldUpdater(Object updater, Class<?> tclass, String fieldName) {
        if (updater == null || tclass == null || fieldName == null || fieldName.isEmpty()) {
            return;
        }
        Field declared = RewindScheduler.findDeclaringField(tclass, fieldName, null);
        Class<?> declaringClass = declared != null ? declared.getDeclaringClass() : tclass;
        String owner = declaringClass.getName().replace('.', '/');
        String desc = declared != null ? RewindVarHandles.fieldDescriptor(declared.getType()) : "";
        AtomicFieldInfo info = new AtomicFieldInfo(owner + "#" + fieldName, desc);
        synchronized (ATOMIC_UPDATER_LOCK) {
            expungeUpdatersLocked();
            ATOMIC_UPDATERS.put(new WeakIdentityKey(updater, ATOMIC_UPDATER_QUEUE), info);
        }
    }

    public static AtomicFieldInfo resolveAtomicFieldUpdater(Object updater) {
        if (updater == null) {
            return null;
        }
        synchronized (ATOMIC_UPDATER_LOCK) {
            expungeUpdatersLocked();
            WeakIdentityKey probe = new WeakIdentityKey(updater, null);
            AtomicFieldInfo info = ATOMIC_UPDATERS.get(probe);
            if (info == null) {
                info = new AtomicFieldInfo(
                        "updater#" + NEXT_UNREGISTERED_UPDATER_ID.incrementAndGet(), "");
                ATOMIC_UPDATERS.put(new WeakIdentityKey(updater, ATOMIC_UPDATER_QUEUE), info);
            }
            return info;
        }
    }

    private static void expungeUpdatersLocked() {
        Reference<?> ref;
        while ((ref = ATOMIC_UPDATER_QUEUE.poll()) != null) {
            ATOMIC_UPDATERS.remove(ref);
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

    public static void onUnsafeAccessBefore(Object target, long offset, String opName, String sourceFile, int line) {
        if (Thread.currentThread() == RewindScheduler.FAST_SINGLE_THREAD || !RewindScheduler.isActive()) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return;
        }
        sched.onUnsafeAccessBefore(target, offset, opName, fileLoc(sourceFile, line));
    }

    public static void onUnsafeAccessAfter(Object target, long offset, String opName, boolean succeeded) {
        if (Thread.currentThread() == RewindScheduler.FAST_SINGLE_THREAD || !RewindScheduler.isActive()) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return;
        }
        sched.onUnsafeAccessAfter(target, offset, opName, succeeded);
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
        recordNonVolatileWrite(target, owner, name, "", false, oldVal, newVal, sourceFile, line);
    }

    public static void recordNonVolatileWrite(
            Object target,
            String owner,
            String name,
            String descriptor,
            Object oldVal,
            Object newVal,
            String sourceFile,
            int line
    ) {
        recordNonVolatileWrite(target, owner, name, descriptor, false, oldVal, newVal, sourceFile, line);
    }

    public static void recordNonVolatileWrite(
            Object target,
            String owner,
            String name,
            String descriptor,
            boolean ownerCanonical,
            Object oldVal,
            Object newVal,
            String sourceFile,
            int line
    ) {
        if (!STALE_READS_ACTIVE || !RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.recordNonVolatileWrite(
                    target,
                    owner,
                    name,
                    descriptor,
                    ownerCanonical,
                    oldVal,
                    newVal,
                    normalizeLoc(owner, sourceFile, line));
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
        return maybeStaleReadObject(target, owner, name, "", false, actualVal, sourceFile, line);
    }

    public static Object maybeStaleReadObject(
            Object target,
            String owner,
            String name,
            String descriptor,
            Object actualVal,
            String sourceFile,
            int line
    ) {
        return maybeStaleReadObject(target, owner, name, descriptor, false, actualVal, sourceFile, line);
    }

    public static Object maybeStaleReadObject(
            Object target,
            String owner,
            String name,
            String descriptor,
            boolean ownerCanonical,
            Object actualVal,
            String sourceFile,
            int line
    ) {
        return maybeStaleReadObjectWithReaderType(
                target, owner, name, descriptor, ownerCanonical, actualVal, sourceFile, line, null);
    }

    private static Object maybeStaleReadObjectWithReaderType(
            Object target,
            String owner,
            String name,
            String descriptor,
            boolean ownerCanonical,
            Object actualVal,
            String sourceFile,
            int line,
            Class<?> readerType
    ) {
        if (!STALE_READS_ACTIVE || !RewindScheduler.isActive()) return actualVal;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            return sched.maybeStaleRead(
                    target,
                    owner,
                    name,
                    descriptor,
                    ownerCanonical,
                    actualVal,
                    normalizeLoc(owner, sourceFile, line),
                    readerType);
        }
        return actualVal;
    }

    public static boolean maybeStaleReadBoolean(
            Object target, String owner, String name, boolean actualVal, String sourceFile, int line) {
        return maybeStaleReadBoolean(target, owner, name, "", false, actualVal, sourceFile, line);
    }

    public static boolean maybeStaleReadBoolean(
            Object target, String owner, String name, String descriptor,
            boolean actualVal, String sourceFile, int line) {
        return maybeStaleReadBoolean(target, owner, name, descriptor, false, actualVal, sourceFile, line);
    }

    public static boolean maybeStaleReadBoolean(
            Object target, String owner, String name, String descriptor, boolean ownerCanonical,
            boolean actualVal, String sourceFile, int line) {
        return (Boolean) maybeStaleReadObjectWithReaderType(
                target, owner, name, descriptor, ownerCanonical, actualVal, sourceFile, line, boolean.class);
    }

    public static byte maybeStaleReadByte(
            Object target, String owner, String name, byte actualVal, String sourceFile, int line) {
        return maybeStaleReadByte(target, owner, name, "", false, actualVal, sourceFile, line);
    }

    public static byte maybeStaleReadByte(
            Object target, String owner, String name, String descriptor,
            byte actualVal, String sourceFile, int line) {
        return maybeStaleReadByte(target, owner, name, descriptor, false, actualVal, sourceFile, line);
    }

    public static byte maybeStaleReadByte(
            Object target, String owner, String name, String descriptor, boolean ownerCanonical,
            byte actualVal, String sourceFile, int line) {
        return (Byte) maybeStaleReadObjectWithReaderType(
                target, owner, name, descriptor, ownerCanonical, actualVal, sourceFile, line, byte.class);
    }

    public static char maybeStaleReadChar(
            Object target, String owner, String name, char actualVal, String sourceFile, int line) {
        return maybeStaleReadChar(target, owner, name, "", false, actualVal, sourceFile, line);
    }

    public static char maybeStaleReadChar(
            Object target, String owner, String name, String descriptor,
            char actualVal, String sourceFile, int line) {
        return maybeStaleReadChar(target, owner, name, descriptor, false, actualVal, sourceFile, line);
    }

    public static char maybeStaleReadChar(
            Object target, String owner, String name, String descriptor, boolean ownerCanonical,
            char actualVal, String sourceFile, int line) {
        return (Character) maybeStaleReadObjectWithReaderType(
                target, owner, name, descriptor, ownerCanonical, actualVal, sourceFile, line, char.class);
    }

    public static short maybeStaleReadShort(
            Object target, String owner, String name, short actualVal, String sourceFile, int line) {
        return maybeStaleReadShort(target, owner, name, "", false, actualVal, sourceFile, line);
    }

    public static short maybeStaleReadShort(
            Object target, String owner, String name, String descriptor,
            short actualVal, String sourceFile, int line) {
        return maybeStaleReadShort(target, owner, name, descriptor, false, actualVal, sourceFile, line);
    }

    public static short maybeStaleReadShort(
            Object target, String owner, String name, String descriptor, boolean ownerCanonical,
            short actualVal, String sourceFile, int line) {
        return (Short) maybeStaleReadObjectWithReaderType(
                target, owner, name, descriptor, ownerCanonical, actualVal, sourceFile, line, short.class);
    }

    public static int maybeStaleReadInt(
            Object target, String owner, String name, int actualVal, String sourceFile, int line) {
        return maybeStaleReadInt(target, owner, name, "", false, actualVal, sourceFile, line);
    }

    public static int maybeStaleReadInt(
            Object target, String owner, String name, String descriptor,
            int actualVal, String sourceFile, int line) {
        return maybeStaleReadInt(target, owner, name, descriptor, false, actualVal, sourceFile, line);
    }

    public static int maybeStaleReadInt(
            Object target, String owner, String name, String descriptor, boolean ownerCanonical,
            int actualVal, String sourceFile, int line) {
        return (Integer) maybeStaleReadObjectWithReaderType(
                target, owner, name, descriptor, ownerCanonical, actualVal, sourceFile, line, int.class);
    }

    public static long maybeStaleReadLong(
            Object target, String owner, String name, long actualVal, String sourceFile, int line) {
        return maybeStaleReadLong(target, owner, name, "", false, actualVal, sourceFile, line);
    }

    public static long maybeStaleReadLong(
            Object target, String owner, String name, String descriptor,
            long actualVal, String sourceFile, int line) {
        return maybeStaleReadLong(target, owner, name, descriptor, false, actualVal, sourceFile, line);
    }

    public static long maybeStaleReadLong(
            Object target, String owner, String name, String descriptor, boolean ownerCanonical,
            long actualVal, String sourceFile, int line) {
        return (Long) maybeStaleReadObjectWithReaderType(
                target, owner, name, descriptor, ownerCanonical, actualVal, sourceFile, line, long.class);
    }

    public static float maybeStaleReadFloat(
            Object target, String owner, String name, float actualVal, String sourceFile, int line) {
        return maybeStaleReadFloat(target, owner, name, "", false, actualVal, sourceFile, line);
    }

    public static float maybeStaleReadFloat(
            Object target, String owner, String name, String descriptor,
            float actualVal, String sourceFile, int line) {
        return maybeStaleReadFloat(target, owner, name, descriptor, false, actualVal, sourceFile, line);
    }

    public static float maybeStaleReadFloat(
            Object target, String owner, String name, String descriptor, boolean ownerCanonical,
            float actualVal, String sourceFile, int line) {
        return (Float) maybeStaleReadObjectWithReaderType(
                target, owner, name, descriptor, ownerCanonical, actualVal, sourceFile, line, float.class);
    }

    public static double maybeStaleReadDouble(
            Object target, String owner, String name, double actualVal, String sourceFile, int line) {
        return maybeStaleReadDouble(target, owner, name, "", false, actualVal, sourceFile, line);
    }

    public static double maybeStaleReadDouble(
            Object target, String owner, String name, String descriptor,
            double actualVal, String sourceFile, int line) {
        return maybeStaleReadDouble(target, owner, name, descriptor, false, actualVal, sourceFile, line);
    }

    public static double maybeStaleReadDouble(
            Object target, String owner, String name, String descriptor, boolean ownerCanonical,
            double actualVal, String sourceFile, int line) {
        return (Double) maybeStaleReadObjectWithReaderType(
                target, owner, name, descriptor, ownerCanonical, actualVal, sourceFile, line, double.class);
    }

    public static void onAtomicAccess(String owner, String methodName, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onAtomicAccess(owner, methodName, fileLoc(sourceFile, line));
        }
    }

    public static void onAtomicAfter(Object target, String methodName, boolean succeeded) {
        onAtomicAfter(target, null, methodName, succeeded);
    }

    public static void onAtomicAfter(Object target, Object locationArg, String methodName, boolean succeeded) {
        if ((!STALE_READS_ACTIVE
                && !RewindScheduler.isDetectRacesActive()
                && !RewindScheduler.isDetectCheckThenActActive())
                || !RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onAtomicAfter(target, locationArg, methodName, succeeded);
        }
    }

    public static void onVarHandleAccess(String owner, String methodName, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) return;
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onWeakMemOpAccess("varhandle.", owner, methodName, resolveLoc(sourceFile, line));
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
        String loc = resolveLoc(sourceFile, line);
        sched.onWeakMemOpAccess(prefix, owner, methodName, loc);
        Object targetSentinel = owner != null ? owner : RewindHooks.class;
        return sched.shouldInjectWeakCasFailure(targetSentinel, prefix, methodName, loc);
    }

    public static void onAtomicTarget(Object target, String owner, String methodName, String sourceFile, int line) {
        onAtomicTarget(target, null, owner, methodName, sourceFile, line);
    }

    public static void onAtomicTarget(
            Object target, Object locationArg, String owner, String methodName, String sourceFile, int line) {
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
                || "getVolatile".equals(methodName)
                || "getReference".equals(methodName) || "getStamp".equals(methodName) || "isMarked".equals(methodName)
                || "byteValue".equals(methodName) || "shortValue".equals(methodName)
                || "intValue".equals(methodName) || "longValue".equals(methodName)
                || "floatValue".equals(methodName) || "doubleValue".equals(methodName)) {
            isWrite = false;
            isAtomicRmw = false;
        } else if ("set".equals(methodName) || "lazySet".equals(methodName)
                || "setPlain".equals(methodName) || "setOpaque".equals(methodName)
                || "setRelease".equals(methodName) || "setVolatile".equals(methodName)) {
            isWrite = true;
            isAtomicRmw = false;
        } else if ("compareAndSet".equals(methodName)
                || "attemptStamp".equals(methodName) || "attemptMark".equals(methodName)
                || methodName.startsWith("weakCompareAndSet")
                || methodName.startsWith("compareAndExchange")
                || methodName.startsWith("getAnd")
                || methodName.endsWith("AndGet")) {
            isWrite = true;
            isAtomicRmw = true;
        } else {
            return;
        }
        sched.onAtomicCheckThenAct(target, locationArg, methodName, isWrite, isAtomicRmw, resolveLoc(sourceFile, line));
    }

    public static void varHandleRecordWrite(
            Object vh, Object target, Object oldVal, Object boxedVal, String methodName,
            boolean establishHb, String sourceFile, int line) {
        String opName = (methodName != null && !methodName.isEmpty()) ? methodName : "set";
        Object keyTarget = target != null ? target : vh;
        boolean isPlain = !establishHb && !opName.endsWith("Opaque") && !opName.startsWith("weakCompareAndSet");
        if ((STALE_READS_ACTIVE
                || RewindScheduler.isDetectRacesActive()
                || RewindScheduler.isDetectCheckThenActActive())
                && RewindScheduler.isActive() && keyTarget != null) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                String fieldId = "vh#" + identityHashCode(vh);
                sched.recordWeakWrite(
                        keyTarget, fieldId, "", oldVal, boxedVal, opName,
                        establishHb, resolveLoc(sourceFile, line), true, isPlain);
            }
        }
        onAtomicTarget(keyTarget, "java/lang/invoke/VarHandle", opName, sourceFile, line);
        onVarHandleAccess("java/lang/invoke/VarHandle", opName, sourceFile, line);
    }

    public static Object varHandleMaybeStaleObject(
            Object vh, Object target, Object actualVal, boolean establishHb, String sourceFile, int line) {
        return varHandleMaybeStaleObjectWithReaderType(
                vh, target, actualVal, establishHb, sourceFile, line, null);
    }

    private static Object varHandleMaybeStaleObjectWithReaderType(
            Object vh, Object target, Object actualVal, boolean establishHb, String sourceFile, int line,
            Class<?> readerType) {
        String opName = establishHb ? "getVolatile" : "get";
        Object keyTarget = target != null ? target : vh;
        Object res = actualVal;
        if ((STALE_READS_ACTIVE || RewindScheduler.isDetectRacesActive())
                && RewindScheduler.isActive() && keyTarget != null) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                String fieldId = "vh#" + identityHashCode(vh);
                res = sched.maybeStaleWeakRead(
                        keyTarget, fieldId, "", actualVal, opName,
                        establishHb, resolveLoc(sourceFile, line), true, !establishHb, null, readerType);
            }
        }
        onAtomicTarget(keyTarget, "java/lang/invoke/VarHandle", opName, sourceFile, line);
        onVarHandleAccess("java/lang/invoke/VarHandle", opName, sourceFile, line);
        return res;
    }

    public static int varHandleMaybeStaleInt(
            Object vh, Object target, int actualVal, boolean establishHb, String sourceFile, int line) {
        Object res = varHandleMaybeStaleObjectWithReaderType(
                vh, target, Integer.valueOf(actualVal), establishHb, sourceFile, line, int.class);
        return res instanceof Integer ? (Integer) res : actualVal;
    }

    public static long varHandleMaybeStaleLong(
            Object vh, Object target, long actualVal, boolean establishHb, String sourceFile, int line) {
        Object res = varHandleMaybeStaleObjectWithReaderType(
                vh, target, Long.valueOf(actualVal), establishHb, sourceFile, line, long.class);
        return res instanceof Long ? (Long) res : actualVal;
    }

    public static boolean varHandleMaybeStaleBoolean(
            Object vh, Object target, boolean actualVal, boolean establishHb, String sourceFile, int line) {
        Object res = varHandleMaybeStaleObjectWithReaderType(
                vh, target, Boolean.valueOf(actualVal), establishHb, sourceFile, line, boolean.class);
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
        } else {
            target.join();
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
        } else {
            target.join(millis);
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
        } else {
            target.join(millis, nanos);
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
        if (unit == null) {
            throw new NullPointerException();
        }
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
        if (unit == null) {
            throw new NullPointerException();
        }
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
        } else {
            unit.timedJoin(target, timeout);
        }
    }

    public static void timeUnitTimedWait(java.util.concurrent.TimeUnit unit, Object obj, long timeout, String sourceFile, int line)
            throws InterruptedException {
        if (unit == null) {
            throw new NullPointerException();
        }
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
        if (target == null) {
            throw new NullPointerException();
        }
        if (target instanceof RewindThread) {
            // RewindThread.interrupt() notifies the scheduler itself when super.interrupt() is reached;
            // a no-op subclass override that omits super.interrupt() must not trigger scheduler interrupt state.
            target.interrupt();
            return;
        }
        RewindScheduler sched = RewindScheduler.isActive() ? RewindScheduler.current() : null;
        if (sched == null) {
            target.interrupt();
            return;
        }
        if (!OVERRIDES_THREAD_INTERRUPT.get(target.getClass())) {
            target.interrupt();
            sched.onThreadInterrupted(target);
            return;
        }
        boolean wasInterrupted = sched.isAdoptedOrExternalThreadInterruptedWithoutHb(target);
        target.interrupt();
        if (wasInterrupted || sched.isAdoptedOrExternalThreadInterruptedWithoutHb(target)) {
            sched.onThreadInterrupted(target);
        }
    }

    public static void afterSuperThreadInterrupt(Thread target) {
        if (target == null || target instanceof RewindThread || !RewindScheduler.isActive()) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.onThreadInterrupted(target);
        }
    }

    private static final ClassValue<Boolean> OVERRIDES_THREAD_INTERRUPT = new ClassValue<Boolean>() {
        @Override
        protected Boolean computeValue(Class<?> cls) {
            try {
                Class<?> decl = cls.getMethod("interrupt").getDeclaringClass();
                return decl != Thread.class && decl != RewindThread.class;
            } catch (NoSuchMethodException | SecurityException ignored) {
                return false;
            }
        }
    };

    public static boolean threadInterrupted() {
        if (!RewindScheduler.isActive()) {
            return Thread.interrupted();
        }
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.isThreadInterrupted(Thread.currentThread(), true) : Thread.interrupted();
    }

    public static boolean threadIsInterrupted(Thread target) {
        if (target == null) {
            throw new NullPointerException();
        }
        if (!RewindScheduler.isActive() || OVERRIDES_THREAD_IS_INTERRUPTED.get(target.getClass())) {
            return target.isInterrupted();
        }
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.isThreadInterrupted(target, false) : target.isInterrupted();
    }

    public static boolean threadIsInterruptedSuper(Thread target) {
        if (target == null) {
            throw new NullPointerException();
        }
        if (!RewindScheduler.isActive()) {
            return rawThreadIsInterrupted(target);
        }
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.isThreadInterruptedSuper(target) : rawThreadIsInterrupted(target);
    }

    static boolean rawThreadIsInterrupted(Thread target) {
        if (target instanceof RewindThread) {
            return ((RewindThread) target).rewindRawIsInterrupted();
        }
        return target.isInterrupted();
    }

    private static final ClassValue<Boolean> OVERRIDES_THREAD_IS_INTERRUPTED = new ClassValue<Boolean>() {
        @Override
        protected Boolean computeValue(Class<?> cls) {
            try {
                Class<?> decl = cls.getMethod("isInterrupted").getDeclaringClass();
                return decl != Thread.class && decl != RewindThread.class;
            } catch (NoSuchMethodException | SecurityException ignored) {
                return false;
            }
        }
    };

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

    public static boolean hasThreadThreadId() {
        return ThreadIdHandle.MH != null;
    }

    public static boolean hasThreadIsVirtual() {
        return THREAD_IS_VIRTUAL_METHOD != null;
    }

    public static Thread.State threadGetState(Thread target) {
        if (target == null) {
            throw new NullPointerException();
        }
        // getState() is overridable: an override is what the program asked for, active or not.
        if (!RewindScheduler.isActive() || OVERRIDES_THREAD_GET_STATE.get(target.getClass())) {
            return target.getState();
        }
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.getThreadState(target) : target.getState();
    }

    public static Thread.State threadGetStateSuper(Thread target) {
        if (target == null) {
            throw new NullPointerException();
        }
        if (!RewindScheduler.isActive()) {
            return rawThreadState(target);
        }
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.getThreadStateSuper(target) : rawThreadState(target);
    }

    static Thread.State rawThreadState(Thread target) {
        if (target instanceof RewindThread) {
            return ((RewindThread) target).rewindRawThreadState();
        }
        if (!OVERRIDES_THREAD_GET_STATE.get(target.getClass())) {
            return target.getState();
        }
        return target.isAlive() ? Thread.State.RUNNABLE : Thread.State.NEW;
    }

    static boolean overridesThreadGetState(Class<?> cls) {
        return cls != null && OVERRIDES_THREAD_GET_STATE.get(cls);
    }

    private static final ClassValue<Boolean> OVERRIDES_THREAD_GET_STATE = new ClassValue<Boolean>() {
        @Override
        protected Boolean computeValue(Class<?> cls) {
            try {
                Class<?> decl = cls.getMethod("getState").getDeclaringClass();
                return decl != Thread.class && decl != RewindThread.class;
            } catch (NoSuchMethodException | SecurityException ignored) {
                return false;
            }
        }
    };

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

    public static long threadGetIdSuper(Thread target) {
        if (target == null) {
            throw new NullPointerException();
        }
        if (!RewindScheduler.isActive()) {
            return realThreadId(target);
        }
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.getThreadId(target) : realThreadId(target);
    }

    public static boolean hasRawOrManagedThreadSuper(Thread target) {
        if (target instanceof RewindThread) {
            return true;
        }
        if (!RewindScheduler.isActive()) {
            return false;
        }
        RewindScheduler sched = RewindScheduler.current();
        return sched != null && sched.isManagedThreadActive(target);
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
                Class<?> decl = cls.getMethod("getId").getDeclaringClass();
                return decl != Thread.class && decl != RewindThread.class;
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
        if (target instanceof RewindThread) {
            return ((RewindThread) target).rewindRawThreadId();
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
            if (!RewindScheduler.isActive()) {
                return realFactory.newThread(r);
            }
            if (r == null) {
                throw new NullPointerException();
            }
            Thread template = realFactory.newThread(NOOP_RUNNABLE);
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

    private static final Object UNMANAGED_BLOCKER_SENTINEL = new Object();

    public static Object lockSupportGetBlocker(Thread t) {
        if (t == null) {
            return LockSupport.getBlocker(null);
        }
        if (!RewindScheduler.isActive()) {
            return LockSupport.getBlocker(t);
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return LockSupport.getBlocker(t);
        }
        Object blocker = sched.getManagedParkBlockerOrSentinel(t, UNMANAGED_BLOCKER_SENTINEL);
        if (blocker != UNMANAGED_BLOCKER_SENTINEL) {
            return blocker;
        }
        return LockSupport.getBlocker(t);
    }

    public static void park(String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            LockSupport.park();
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.park(null, -1L, false, fileLoc(sourceFile, line));
        } else {
            LockSupport.park();
        }
    }

    public static void park(Object blocker, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            LockSupport.park(blocker);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.park(blocker, -1L, false, fileLoc(sourceFile, line));
        } else {
            LockSupport.park(blocker);
        }
    }

    public static void parkNanos(long nanos, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            LockSupport.parkNanos(nanos);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.park(null, Math.max(0L, nanos), false, fileLoc(sourceFile, line));
        } else {
            LockSupport.parkNanos(nanos);
        }
    }

    public static void parkNanos(Object blocker, long nanos, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            LockSupport.parkNanos(blocker, nanos);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.park(blocker, Math.max(0L, nanos), false, fileLoc(sourceFile, line));
        } else {
            LockSupport.parkNanos(blocker, nanos);
        }
    }

    public static void parkUntil(long deadline, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            LockSupport.parkUntil(deadline);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.park(null, deadline, true, fileLoc(sourceFile, line));
        } else {
            LockSupport.parkUntil(deadline);
        }
    }

    public static void parkUntil(Object blocker, long deadline, String sourceFile, int line) {
        if (!RewindScheduler.isActive()) {
            LockSupport.parkUntil(blocker, deadline);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.park(blocker, deadline, true, fileLoc(sourceFile, line));
        } else {
            LockSupport.parkUntil(blocker, deadline);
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

    static void noteClinitEnvDependency(String source) {
        if (RewindStaticUndoLog.isClinitActive()) {
            RewindStaticUndoLog.requireRetire("clinit_env:" + source);
        }
    }

    public static long nanoTime() {
        noteClinitEnvDependency("System.nanoTime");
        if (!RewindScheduler.isActive()) return System.nanoTime();
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return System.nanoTime();
        long val = sched.nanoTime(true);
        sched.recordClockReadForFragileAndManifest("System.nanoTime", val, true, false);
        return val;
    }

    public static long currentTimeMillis() {
        noteClinitEnvDependency("System.currentTimeMillis");
        if (!RewindScheduler.isActive()) return System.currentTimeMillis();
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return System.currentTimeMillis();
        long val = sched.currentTimeMillis();
        sched.recordClockReadForFragileAndManifest("System.currentTimeMillis", val, false, true);
        return val;
    }

    public static Instant instantNow() {
        noteClinitEnvDependency("Instant.now");
        if (!RewindScheduler.isActive()) return Instant.now();
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return Instant.now();
        Instant inst = sched.currentInstant();
        sched.recordClockReadForFragileAndManifest("Instant.now", inst.toEpochMilli(), false, true);
        return inst;
    }

    private static boolean isJdkSystemClock(Clock clock) {
        return clock != null && "java.time.Clock$SystemClock".equals(clock.getClass().getName());
    }

    public static Instant instantNow(Clock clock) {
        if (clock == null) {
            throw new NullPointerException("clock");
        }
        if (RewindScheduler.isActive() && isJdkSystemClock(clock)) {
            return instantNow();
        }
        return Instant.now(clock);
    }

    public static Instant clockInstant(Clock clock) {
        if (clock == null) {
            throw new NullPointerException();
        }
        if (RewindScheduler.isActive() && isJdkSystemClock(clock)) {
            return instantNow();
        }
        return clock.instant();
    }

    public static long clockMillis(Clock clock) {
        if (clock == null) {
            throw new NullPointerException();
        }
        if (RewindScheduler.isActive() && isJdkSystemClock(clock)) {
            return currentTimeMillis();
        }
        return clock.millis();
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
        noteClinitEnvDependency("System.getenv");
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
        noteClinitEnvDependency("System.getenv");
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
        noteClinitEnvDependency("System.getProperty");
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
        noteClinitEnvDependency("System.getProperty");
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
        noteClinitEnvDependency("System.getProperties");
        Properties props = System.getProperties();
        if (RewindScheduler.isManifestActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.recordSysPropReadForManifest("*", "size=" + props.size());
            }
        }
        return props;
    }

    public static boolean booleanGetBoolean(String name) {
        return ((Boolean) readSystemPropertyValue(
                "Boolean.getBoolean", name, Boolean.valueOf(Boolean.getBoolean(name)))).booleanValue();
    }

    public static Integer integerGetInteger(String nm) {
        return readSystemPropertyValue("Integer.getInteger", nm, Integer.getInteger(nm));
    }

    public static Integer integerGetInteger(String nm, int def) {
        return readSystemPropertyValue("Integer.getInteger", nm, Integer.getInteger(nm, def));
    }

    public static Integer integerGetInteger(String nm, Integer def) {
        return readSystemPropertyValue("Integer.getInteger", nm, Integer.getInteger(nm, def));
    }

    public static Long longGetLong(String nm) {
        return readSystemPropertyValue("Long.getLong", nm, Long.getLong(nm));
    }

    public static Long longGetLong(String nm, long def) {
        return readSystemPropertyValue("Long.getLong", nm, Long.getLong(nm, def));
    }

    public static Long longGetLong(String nm, Long def) {
        return readSystemPropertyValue("Long.getLong", nm, Long.getLong(nm, def));
    }

    private static <T> T readSystemPropertyValue(String source, String key, T value) {
        noteClinitEnvDependency(source);
        if (RewindScheduler.isManifestActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.recordSysPropReadForManifest(key, key != null ? System.getProperty(key) : null);
            }
        }
        return value;
    }

    public static Charset charsetDefaultCharset() {
        noteClinitEnvDependency("Charset.defaultCharset");
        return Charset.defaultCharset();
    }

    public static Clock clockSystemUTC() {
        return RewindClock.UTC;
    }

    public static Clock clockSystemDefaultZone() {
        noteClinitEnvDependency("Clock.systemDefaultZone");
        if (RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            return new RewindClock(sched != null ? sched.getVirtualZoneId() : ZoneId.of("UTC"));
        }
        return Clock.systemDefaultZone();
    }

    public static int availableProcessors() {
        noteClinitEnvDependency("Runtime.availableProcessors");
        if (RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            return sched != null ? sched.getVirtualCpus() : 4;
        }
        return Runtime.getRuntime().availableProcessors();
    }

    public static int availableProcessors(Runtime r) {
        noteClinitEnvDependency("Runtime.availableProcessors");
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
        noteClinitEnvDependency("ZoneId.systemDefault");
        if (RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            return sched != null ? sched.getVirtualZoneId() : ZoneId.of("UTC");
        }
        return ZoneId.systemDefault();
    }

    public static TimeZone timeZoneGetDefault() {
        noteClinitEnvDependency("TimeZone.getDefault");
        if (RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            ZoneId zone = sched != null ? sched.getVirtualZoneId() : ZoneId.of("UTC");
            return TimeZone.getTimeZone(zone);
        }
        return TimeZone.getDefault();
    }

    public static Locale localeGetDefault() {
        noteClinitEnvDependency("Locale.getDefault");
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
        noteClinitEnvDependency("Calendar.getInstance");
        if (RewindScheduler.isActive()) {
            Calendar cal = Calendar.getInstance(timeZoneGetDefault(), localeGetDefault());
            cal.setTimeInMillis(currentTimeMillis());
            return cal;
        }
        return Calendar.getInstance();
    }

    public static Calendar calendarGetInstance(TimeZone zone) {
        noteClinitEnvDependency("Calendar.getInstance");
        if (RewindScheduler.isActive()) {
            Calendar cal = Calendar.getInstance(zone, localeGetDefault());
            cal.setTimeInMillis(currentTimeMillis());
            return cal;
        }
        return Calendar.getInstance(zone);
    }

    public static Calendar calendarGetInstance(Locale aLocale) {
        noteClinitEnvDependency("Calendar.getInstance");
        if (RewindScheduler.isActive()) {
            Calendar cal = Calendar.getInstance(timeZoneGetDefault(), aLocale);
            cal.setTimeInMillis(currentTimeMillis());
            return cal;
        }
        return Calendar.getInstance(aLocale);
    }

    public static Calendar calendarGetInstance(TimeZone zone, Locale aLocale) {
        noteClinitEnvDependency("Calendar.getInstance");
        Calendar cal = Calendar.getInstance(zone, aLocale);
        if (RewindScheduler.isActive()) {
            cal.setTimeInMillis(currentTimeMillis());
        }
        return cal;
    }

    public static Clock clockSystem(ZoneId zone) {
        noteClinitEnvDependency("Clock.system");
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
            noteClinitEnvDependency("Clock.millis");
            if (!RewindScheduler.isActive()) {
                return Clock.system(zone).millis();
            }
            return RewindHooks.currentTimeMillis();
        }

        @Override
        public Instant instant() {
            noteClinitEnvDependency("Clock.instant");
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
        noteClinitEnvDependency("Random");
        if (!RewindScheduler.isActive()) return System.nanoTime();
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return System.nanoTime();
        recordEntropyManifest(1L);
        return sched.nextUserSeed();
    }

    public static Random newRandom() {
        noteClinitEnvDependency("Random");
        return new RewindRandom();
    }

    public static ThreadLocalRandom threadLocalRandom() {
        noteClinitEnvDependency("ThreadLocalRandom");
        return ThreadLocalRandom.current();
    }

    public static int tlrNextInt(ThreadLocalRandom tlr) {
        if (tlr == null) throw new NullPointerException();
        if (!RewindScheduler.isActive()) return tlr.nextInt();
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return tlr.nextInt();
        recordEntropyManifest(1L);
        return (int) sched.nextUserLong();
    }

    public static int tlrNextInt(ThreadLocalRandom tlr, int bound) {
        if (tlr == null) throw new NullPointerException();
        if (bound <= 0) {
            throw new IllegalArgumentException("bound must be positive");
        }
        if (!RewindScheduler.isActive()) return tlr.nextInt(bound);
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return tlr.nextInt(bound);
        recordEntropyManifest(1L);
        return sched.nextUserInt(bound);
    }

    public static int tlrNextInt(ThreadLocalRandom tlr, int origin, int bound) {
        if (tlr == null) throw new NullPointerException();
        if (origin >= bound) {
            throw new IllegalArgumentException("bound must be greater than origin");
        }
        if (!RewindScheduler.isActive()) return tlr.nextInt(origin, bound);
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return tlr.nextInt(origin, bound);
        recordEntropyManifest(1L);
        return sched.nextUserIntRange(origin, bound);
    }

    public static long tlrNextLong(ThreadLocalRandom tlr) {
        if (tlr == null) throw new NullPointerException();
        if (!RewindScheduler.isActive()) return tlr.nextLong();
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return tlr.nextLong();
        recordEntropyManifest(1L);
        return sched.nextUserLong();
    }

    public static long tlrNextLong(ThreadLocalRandom tlr, long bound) {
        if (tlr == null) throw new NullPointerException();
        if (bound <= 0L) {
            throw new IllegalArgumentException("bound must be positive");
        }
        if (!RewindScheduler.isActive()) return tlr.nextLong(bound);
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return tlr.nextLong(bound);
        recordEntropyManifest(1L);
        return sched.nextUserLongBound(bound);
    }

    public static long tlrNextLong(ThreadLocalRandom tlr, long origin, long bound) {
        if (tlr == null) throw new NullPointerException();
        if (origin >= bound) {
            throw new IllegalArgumentException("bound must be greater than origin");
        }
        if (!RewindScheduler.isActive()) return tlr.nextLong(origin, bound);
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return tlr.nextLong(origin, bound);
        recordEntropyManifest(1L);
        return sched.nextUserLongRange(origin, bound);
    }

    public static double tlrNextDouble(ThreadLocalRandom tlr) {
        if (tlr == null) throw new NullPointerException();
        if (!RewindScheduler.isActive()) return tlr.nextDouble();
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return tlr.nextDouble();
        recordEntropyManifest(1L);
        return sched.nextUserDouble();
    }

    public static double tlrNextDouble(ThreadLocalRandom tlr, double bound) {
        if (tlr == null) throw new NullPointerException();
        if (!Double.isFinite(bound) || !(bound > 0.0)) {
            throw new IllegalArgumentException("bound must be positive");
        }
        if (!RewindScheduler.isActive()) return tlr.nextDouble(bound);
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return tlr.nextDouble(bound);
        recordEntropyManifest(1L);
        double r = sched.nextUserDouble() * bound;
        if (r >= bound) {
            r = Math.nextDown(bound);
        }
        return r;
    }

    public static double tlrNextDouble(ThreadLocalRandom tlr, double origin, double bound) {
        if (tlr == null) throw new NullPointerException();
        if (!Double.isFinite(origin) || !Double.isFinite(bound) || !(origin < bound)) {
            throw new IllegalArgumentException("bound must be greater than origin");
        }
        if (!RewindScheduler.isActive()) return tlr.nextDouble(origin, bound);
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return tlr.nextDouble(origin, bound);
        recordEntropyManifest(1L);
        double r = sched.nextUserDouble();
        double diff = bound - origin;
        if (Double.isInfinite(diff)) {
            r = 2.0 * (0.5 * origin + r * (0.5 * bound - 0.5 * origin));
        } else {
            r = origin + r * diff;
        }
        if (r >= bound) {
            r = Math.nextDown(bound);
        }
        return r;
    }

    public static float tlrNextFloat(ThreadLocalRandom tlr) {
        if (tlr == null) throw new NullPointerException();
        if (!RewindScheduler.isActive()) return tlr.nextFloat();
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return tlr.nextFloat();
        recordEntropyManifest(1L);
        return sched.nextUserFloat();
    }

    public static double tlrNextGaussian(ThreadLocalRandom tlr) {
        if (tlr == null) throw new NullPointerException();
        if (!RewindScheduler.isActive()) return tlr.nextGaussian();
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return tlr.nextGaussian();
        recordEntropyManifest(1L);
        return sched.nextUserGaussian();
    }

    public static boolean tlrNextBoolean(ThreadLocalRandom tlr) {
        if (tlr == null) throw new NullPointerException();
        if (!RewindScheduler.isActive()) return tlr.nextBoolean();
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) return tlr.nextBoolean();
        recordEntropyManifest(1L);
        return (sched.nextUserLong() & 1L) != 0L;
    }

    public static void tlrNextBytes(ThreadLocalRandom tlr, byte[] bytes) {
        if (tlr == null || bytes == null) {
            throw new NullPointerException();
        }
        if (!RewindScheduler.isActive()) {
            tlr.nextBytes(bytes);
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            tlr.nextBytes(bytes);
            return;
        }
        recordEntropyManifest(bytes.length > 0 ? bytes.length : 1L);
        sched.nextUserBytes(bytes);
    }

    public static IntStream tlrInts(ThreadLocalRandom tlr) {
        if (tlr == null) throw new NullPointerException();
        if (!RewindScheduler.isActive() || RewindScheduler.current() == null) {
            return tlr.ints();
        }
        return StreamSupport.intStream(
                new RandomIntSpliterator(tlr, 0L, Long.MAX_VALUE, false, false, 0, 0), false);
    }

    public static IntStream tlrInts(ThreadLocalRandom tlr, long streamSize) {
        if (tlr == null) throw new NullPointerException();
        if (streamSize < 0L) {
            throw new IllegalArgumentException("size must be non-negative");
        }
        if (!RewindScheduler.isActive() || RewindScheduler.current() == null) {
            return tlr.ints(streamSize);
        }
        return StreamSupport.intStream(
                new RandomIntSpliterator(tlr, 0L, streamSize, true, false, 0, 0), false);
    }

    public static IntStream tlrInts(ThreadLocalRandom tlr, int randomNumberOrigin, int randomNumberBound) {
        if (tlr == null) throw new NullPointerException();
        if (randomNumberOrigin >= randomNumberBound) {
            throw new IllegalArgumentException("bound must be greater than origin");
        }
        if (!RewindScheduler.isActive() || RewindScheduler.current() == null) {
            return tlr.ints(randomNumberOrigin, randomNumberBound);
        }
        return StreamSupport.intStream(
                new RandomIntSpliterator(tlr, 0L, Long.MAX_VALUE, false, true,
                        randomNumberOrigin, randomNumberBound),
                false);
    }

    public static IntStream tlrInts(
            ThreadLocalRandom tlr, long streamSize, int randomNumberOrigin, int randomNumberBound) {
        if (tlr == null) throw new NullPointerException();
        if (streamSize < 0L) {
            throw new IllegalArgumentException("size must be non-negative");
        }
        if (randomNumberOrigin >= randomNumberBound) {
            throw new IllegalArgumentException("bound must be greater than origin");
        }
        if (!RewindScheduler.isActive() || RewindScheduler.current() == null) {
            return tlr.ints(streamSize, randomNumberOrigin, randomNumberBound);
        }
        return StreamSupport.intStream(
                new RandomIntSpliterator(tlr, 0L, streamSize, true, true,
                        randomNumberOrigin, randomNumberBound),
                false);
    }

    public static LongStream tlrLongs(ThreadLocalRandom tlr) {
        if (tlr == null) throw new NullPointerException();
        if (!RewindScheduler.isActive() || RewindScheduler.current() == null) {
            return tlr.longs();
        }
        return StreamSupport.longStream(
                new RandomLongSpliterator(tlr, 0L, Long.MAX_VALUE, false, false, 0L, 0L), false);
    }

    public static LongStream tlrLongs(ThreadLocalRandom tlr, long streamSize) {
        if (tlr == null) throw new NullPointerException();
        if (streamSize < 0L) {
            throw new IllegalArgumentException("size must be non-negative");
        }
        if (!RewindScheduler.isActive() || RewindScheduler.current() == null) {
            return tlr.longs(streamSize);
        }
        return StreamSupport.longStream(
                new RandomLongSpliterator(tlr, 0L, streamSize, true, false, 0L, 0L), false);
    }

    public static LongStream tlrLongs(ThreadLocalRandom tlr, long randomNumberOrigin, long randomNumberBound) {
        if (tlr == null) throw new NullPointerException();
        if (randomNumberOrigin >= randomNumberBound) {
            throw new IllegalArgumentException("bound must be greater than origin");
        }
        if (!RewindScheduler.isActive() || RewindScheduler.current() == null) {
            return tlr.longs(randomNumberOrigin, randomNumberBound);
        }
        return StreamSupport.longStream(
                new RandomLongSpliterator(tlr, 0L, Long.MAX_VALUE, false, true,
                        randomNumberOrigin, randomNumberBound),
                false);
    }

    public static LongStream tlrLongs(
            ThreadLocalRandom tlr, long streamSize, long randomNumberOrigin, long randomNumberBound) {
        if (tlr == null) throw new NullPointerException();
        if (streamSize < 0L) {
            throw new IllegalArgumentException("size must be non-negative");
        }
        if (randomNumberOrigin >= randomNumberBound) {
            throw new IllegalArgumentException("bound must be greater than origin");
        }
        if (!RewindScheduler.isActive() || RewindScheduler.current() == null) {
            return tlr.longs(streamSize, randomNumberOrigin, randomNumberBound);
        }
        return StreamSupport.longStream(
                new RandomLongSpliterator(tlr, 0L, streamSize, true, true,
                        randomNumberOrigin, randomNumberBound),
                false);
    }

    public static DoubleStream tlrDoubles(ThreadLocalRandom tlr) {
        if (tlr == null) throw new NullPointerException();
        if (!RewindScheduler.isActive() || RewindScheduler.current() == null) {
            return tlr.doubles();
        }
        return StreamSupport.doubleStream(
                new RandomDoubleSpliterator(tlr, 0L, Long.MAX_VALUE, false, false, 0.0, 0.0), false);
    }

    public static DoubleStream tlrDoubles(ThreadLocalRandom tlr, long streamSize) {
        if (tlr == null) throw new NullPointerException();
        if (streamSize < 0L) {
            throw new IllegalArgumentException("size must be non-negative");
        }
        if (!RewindScheduler.isActive() || RewindScheduler.current() == null) {
            return tlr.doubles(streamSize);
        }
        return StreamSupport.doubleStream(
                new RandomDoubleSpliterator(tlr, 0L, streamSize, true, false, 0.0, 0.0), false);
    }

    public static DoubleStream tlrDoubles(
            ThreadLocalRandom tlr, double randomNumberOrigin, double randomNumberBound) {
        if (tlr == null) throw new NullPointerException();
        if (!Double.isFinite(randomNumberOrigin) || !Double.isFinite(randomNumberBound)
                || !(randomNumberOrigin < randomNumberBound)) {
            throw new IllegalArgumentException("bound must be greater than origin");
        }
        if (!RewindScheduler.isActive() || RewindScheduler.current() == null) {
            return tlr.doubles(randomNumberOrigin, randomNumberBound);
        }
        return StreamSupport.doubleStream(
                new RandomDoubleSpliterator(tlr, 0L, Long.MAX_VALUE, false, true,
                        randomNumberOrigin, randomNumberBound),
                false);
    }

    public static DoubleStream tlrDoubles(
            ThreadLocalRandom tlr, long streamSize, double randomNumberOrigin, double randomNumberBound) {
        if (tlr == null) throw new NullPointerException();
        if (streamSize < 0L) {
            throw new IllegalArgumentException("size must be non-negative");
        }
        if (!Double.isFinite(randomNumberOrigin) || !Double.isFinite(randomNumberBound)
                || !(randomNumberOrigin < randomNumberBound)) {
            throw new IllegalArgumentException("bound must be greater than origin");
        }
        if (!RewindScheduler.isActive() || RewindScheduler.current() == null) {
            return tlr.doubles(streamSize, randomNumberOrigin, randomNumberBound);
        }
        return StreamSupport.doubleStream(
                new RandomDoubleSpliterator(tlr, 0L, streamSize, true, true,
                        randomNumberOrigin, randomNumberBound),
                false);
    }

    private static final class RandomIntSpliterator implements Spliterator.OfInt {
        private final ThreadLocalRandom tlr;
        private long index;
        private final long fence;
        private final boolean sized;
        private final boolean bounded;
        private final int origin;
        private final int bound;

        RandomIntSpliterator(
                ThreadLocalRandom tlr, long index, long fence,
                boolean sized, boolean bounded, int origin, int bound) {
            this.tlr = tlr;
            this.index = index;
            this.fence = fence;
            this.sized = sized;
            this.bounded = bounded;
            this.origin = origin;
            this.bound = bound;
        }

        @Override
        public Spliterator.OfInt trySplit() {
            long i = index;
            long s = (i + fence) >>> 1;
            return (s <= i) ? null : new RandomIntSpliterator(tlr, i, index = s, sized, bounded, origin, bound);
        }

        @Override
        public long estimateSize() {
            return fence - index;
        }

        @Override
        public int characteristics() {
            int c = Spliterator.NONNULL | Spliterator.IMMUTABLE;
            return sized ? (c | Spliterator.SIZED | Spliterator.SUBSIZED) : c;
        }

        @Override
        public boolean tryAdvance(IntConsumer action) {
            if (action == null) throw new NullPointerException();
            long i = index;
            if (i < fence) {
                index = i + 1;
                action.accept(bounded ? tlrNextInt(tlr, origin, bound) : tlrNextInt(tlr));
                return true;
            }
            return false;
        }

        @Override
        public void forEachRemaining(IntConsumer action) {
            if (action == null) throw new NullPointerException();
            while (index < fence) {
                index++;
                action.accept(bounded ? tlrNextInt(tlr, origin, bound) : tlrNextInt(tlr));
            }
        }
    }

    private static final class RandomLongSpliterator implements Spliterator.OfLong {
        private final ThreadLocalRandom tlr;
        private long index;
        private final long fence;
        private final boolean sized;
        private final boolean bounded;
        private final long origin;
        private final long bound;

        RandomLongSpliterator(
                ThreadLocalRandom tlr, long index, long fence,
                boolean sized, boolean bounded, long origin, long bound) {
            this.tlr = tlr;
            this.index = index;
            this.fence = fence;
            this.sized = sized;
            this.bounded = bounded;
            this.origin = origin;
            this.bound = bound;
        }

        @Override
        public Spliterator.OfLong trySplit() {
            long i = index;
            long s = (i + fence) >>> 1;
            return (s <= i) ? null : new RandomLongSpliterator(tlr, i, index = s, sized, bounded, origin, bound);
        }

        @Override
        public long estimateSize() {
            return fence - index;
        }

        @Override
        public int characteristics() {
            int c = Spliterator.NONNULL | Spliterator.IMMUTABLE;
            return sized ? (c | Spliterator.SIZED | Spliterator.SUBSIZED) : c;
        }

        @Override
        public boolean tryAdvance(LongConsumer action) {
            if (action == null) throw new NullPointerException();
            long i = index;
            if (i < fence) {
                index = i + 1;
                action.accept(bounded ? tlrNextLong(tlr, origin, bound) : tlrNextLong(tlr));
                return true;
            }
            return false;
        }

        @Override
        public void forEachRemaining(LongConsumer action) {
            if (action == null) throw new NullPointerException();
            while (index < fence) {
                index++;
                action.accept(bounded ? tlrNextLong(tlr, origin, bound) : tlrNextLong(tlr));
            }
        }
    }

    private static final class RandomDoubleSpliterator implements Spliterator.OfDouble {
        private final ThreadLocalRandom tlr;
        private long index;
        private final long fence;
        private final boolean sized;
        private final boolean bounded;
        private final double origin;
        private final double bound;

        RandomDoubleSpliterator(
                ThreadLocalRandom tlr, long index, long fence,
                boolean sized, boolean bounded, double origin, double bound) {
            this.tlr = tlr;
            this.index = index;
            this.fence = fence;
            this.sized = sized;
            this.bounded = bounded;
            this.origin = origin;
            this.bound = bound;
        }

        @Override
        public Spliterator.OfDouble trySplit() {
            long i = index;
            long s = (i + fence) >>> 1;
            return (s <= i) ? null : new RandomDoubleSpliterator(tlr, i, index = s, sized, bounded, origin, bound);
        }

        @Override
        public long estimateSize() {
            return fence - index;
        }

        @Override
        public int characteristics() {
            int c = Spliterator.NONNULL | Spliterator.IMMUTABLE;
            return sized ? (c | Spliterator.SIZED | Spliterator.SUBSIZED) : c;
        }

        @Override
        public boolean tryAdvance(DoubleConsumer action) {
            if (action == null) throw new NullPointerException();
            long i = index;
            if (i < fence) {
                index = i + 1;
                action.accept(bounded ? tlrNextDouble(tlr, origin, bound) : tlrNextDouble(tlr));
                return true;
            }
            return false;
        }

        @Override
        public void forEachRemaining(DoubleConsumer action) {
            if (action == null) throw new NullPointerException();
            while (index < fence) {
                index++;
                action.accept(bounded ? tlrNextDouble(tlr, origin, bound) : tlrNextDouble(tlr));
            }
        }
    }

    private static final Method RANDOM_NEXT_INT_RANGE_METHOD =
            resolveMethod(Random.class, "nextInt", int.class, int.class);
    private static final Method RANDOM_NEXT_LONG_BOUND_METHOD =
            resolveMethod(Random.class, "nextLong", long.class);
    private static final Method RANDOM_NEXT_LONG_RANGE_METHOD =
            resolveMethod(Random.class, "nextLong", long.class, long.class);
    private static final Method RANDOM_NEXT_DOUBLE_BOUND_METHOD =
            resolveMethod(Random.class, "nextDouble", double.class);
    private static final Method RANDOM_NEXT_DOUBLE_RANGE_METHOD =
            resolveMethod(Random.class, "nextDouble", double.class, double.class);

    @SuppressWarnings("unchecked")
    private static <T> T invokeRandomRangeFallback(Method m, Random r, Object... args) {
        if (r == null) {
            throw new NullPointerException();
        }
        if (m == null) {
            throw new NoSuchMethodError("Random method not available on this JDK");
        }
        try {
            return (T) m.invoke(r, args);
        } catch (InvocationTargetException e) {
            Throwable cause = e.getCause();
            if (cause instanceof RuntimeException) throw (RuntimeException) cause;
            if (cause instanceof Error) throw (Error) cause;
            throw new RuntimeException(cause);
        } catch (IllegalAccessException e) {
            throw new IllegalAccessError(e.getMessage());
        }
    }

    public static int randomNextInt(Random r) {
        if (r instanceof ThreadLocalRandom) {
            return tlrNextInt((ThreadLocalRandom) r);
        }
        return r.nextInt();
    }

    public static int randomNextInt(Random r, int bound) {
        if (r instanceof ThreadLocalRandom) {
            return tlrNextInt((ThreadLocalRandom) r, bound);
        }
        return r.nextInt(bound);
    }

    public static int randomNextInt(Random r, int origin, int bound) {
        if (r instanceof ThreadLocalRandom) {
            return tlrNextInt((ThreadLocalRandom) r, origin, bound);
        }
        return invokeRandomRangeFallback(RANDOM_NEXT_INT_RANGE_METHOD, r, origin, bound);
    }

    public static long randomNextLong(Random r) {
        if (r instanceof ThreadLocalRandom) {
            return tlrNextLong((ThreadLocalRandom) r);
        }
        return r.nextLong();
    }

    public static long randomNextLong(Random r, long bound) {
        if (r instanceof ThreadLocalRandom) {
            return tlrNextLong((ThreadLocalRandom) r, bound);
        }
        return invokeRandomRangeFallback(RANDOM_NEXT_LONG_BOUND_METHOD, r, bound);
    }

    public static long randomNextLong(Random r, long origin, long bound) {
        if (r instanceof ThreadLocalRandom) {
            return tlrNextLong((ThreadLocalRandom) r, origin, bound);
        }
        return invokeRandomRangeFallback(RANDOM_NEXT_LONG_RANGE_METHOD, r, origin, bound);
    }

    public static double randomNextDouble(Random r) {
        if (r instanceof ThreadLocalRandom) {
            return tlrNextDouble((ThreadLocalRandom) r);
        }
        return r.nextDouble();
    }

    public static double randomNextDouble(Random r, double bound) {
        if (r instanceof ThreadLocalRandom) {
            return tlrNextDouble((ThreadLocalRandom) r, bound);
        }
        return invokeRandomRangeFallback(RANDOM_NEXT_DOUBLE_BOUND_METHOD, r, bound);
    }

    public static double randomNextDouble(Random r, double origin, double bound) {
        if (r instanceof ThreadLocalRandom) {
            return tlrNextDouble((ThreadLocalRandom) r, origin, bound);
        }
        return invokeRandomRangeFallback(RANDOM_NEXT_DOUBLE_RANGE_METHOD, r, origin, bound);
    }

    public static float randomNextFloat(Random r) {
        if (r instanceof ThreadLocalRandom) {
            return tlrNextFloat((ThreadLocalRandom) r);
        }
        return r.nextFloat();
    }

    public static double randomNextGaussian(Random r) {
        if (r instanceof ThreadLocalRandom) {
            return tlrNextGaussian((ThreadLocalRandom) r);
        }
        return r.nextGaussian();
    }

    public static boolean randomNextBoolean(Random r) {
        if (r instanceof ThreadLocalRandom) {
            return tlrNextBoolean((ThreadLocalRandom) r);
        }
        return r.nextBoolean();
    }

    public static void randomNextBytes(Random r, byte[] bytes) {
        if (r instanceof ThreadLocalRandom) {
            tlrNextBytes((ThreadLocalRandom) r, bytes);
            return;
        }
        r.nextBytes(bytes);
    }

    public static IntStream randomInts(Random r) {
        if (r instanceof ThreadLocalRandom) {
            return tlrInts((ThreadLocalRandom) r);
        }
        return r.ints();
    }

    public static IntStream randomInts(Random r, long streamSize) {
        if (r instanceof ThreadLocalRandom) {
            return tlrInts((ThreadLocalRandom) r, streamSize);
        }
        return r.ints(streamSize);
    }

    public static IntStream randomInts(Random r, int randomNumberOrigin, int randomNumberBound) {
        if (r instanceof ThreadLocalRandom) {
            return tlrInts((ThreadLocalRandom) r, randomNumberOrigin, randomNumberBound);
        }
        return r.ints(randomNumberOrigin, randomNumberBound);
    }

    public static IntStream randomInts(
            Random r, long streamSize, int randomNumberOrigin, int randomNumberBound) {
        if (r instanceof ThreadLocalRandom) {
            return tlrInts((ThreadLocalRandom) r, streamSize, randomNumberOrigin, randomNumberBound);
        }
        return r.ints(streamSize, randomNumberOrigin, randomNumberBound);
    }

    public static LongStream randomLongs(Random r) {
        if (r instanceof ThreadLocalRandom) {
            return tlrLongs((ThreadLocalRandom) r);
        }
        return r.longs();
    }

    public static LongStream randomLongs(Random r, long streamSize) {
        if (r instanceof ThreadLocalRandom) {
            return tlrLongs((ThreadLocalRandom) r, streamSize);
        }
        return r.longs(streamSize);
    }

    public static LongStream randomLongs(Random r, long randomNumberOrigin, long randomNumberBound) {
        if (r instanceof ThreadLocalRandom) {
            return tlrLongs((ThreadLocalRandom) r, randomNumberOrigin, randomNumberBound);
        }
        return r.longs(randomNumberOrigin, randomNumberBound);
    }

    public static LongStream randomLongs(
            Random r, long streamSize, long randomNumberOrigin, long randomNumberBound) {
        if (r instanceof ThreadLocalRandom) {
            return tlrLongs((ThreadLocalRandom) r, streamSize, randomNumberOrigin, randomNumberBound);
        }
        return r.longs(streamSize, randomNumberOrigin, randomNumberBound);
    }

    public static DoubleStream randomDoubles(Random r) {
        if (r instanceof ThreadLocalRandom) {
            return tlrDoubles((ThreadLocalRandom) r);
        }
        return r.doubles();
    }

    public static DoubleStream randomDoubles(Random r, long streamSize) {
        if (r instanceof ThreadLocalRandom) {
            return tlrDoubles((ThreadLocalRandom) r, streamSize);
        }
        return r.doubles(streamSize);
    }

    public static DoubleStream randomDoubles(
            Random r, double randomNumberOrigin, double randomNumberBound) {
        if (r instanceof ThreadLocalRandom) {
            return tlrDoubles((ThreadLocalRandom) r, randomNumberOrigin, randomNumberBound);
        }
        return r.doubles(randomNumberOrigin, randomNumberBound);
    }

    public static DoubleStream randomDoubles(
            Random r, long streamSize, double randomNumberOrigin, double randomNumberBound) {
        if (r instanceof ThreadLocalRandom) {
            return tlrDoubles((ThreadLocalRandom) r, streamSize, randomNumberOrigin, randomNumberBound);
        }
        return r.doubles(streamSize, randomNumberOrigin, randomNumberBound);
    }

    public static double mathRandom() {
        noteClinitEnvDependency("Math.random");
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

    private static final ThreadLocal<IdentityHashMap<Object, Boolean>> HASH_IN_PROGRESS =
            new ThreadLocal<>();

    private static boolean isJdkContainerClass(Class<?> cls) {
        return cls.getName().startsWith("java.util.");
    }

    private static int containerHashCode(Object obj) {
        IdentityHashMap<Object, Boolean> inProgress = HASH_IN_PROGRESS.get();
        boolean created = false;
        if (inProgress == null) {
            inProgress = new IdentityHashMap<>();
            HASH_IN_PROGRESS.set(inProgress);
            created = true;
        }
        if (inProgress.containsKey(obj)) {
            return 0;
        }
        inProgress.put(obj, Boolean.TRUE);
        try {
            if (obj instanceof Map.Entry) {
                Map.Entry<?, ?> e = (Map.Entry<?, ?>) obj;
                return objectHashCode(e.getKey()) ^ objectHashCode(e.getValue());
            }
            if (obj instanceof List) {
                int h = 1;
                for (Object e : (List<?>) obj) {
                    h = 31 * h + objectHashCode(e);
                }
                return h;
            }
            if (obj instanceof Set) {
                int h = 0;
                for (Object e : (Set<?>) obj) {
                    h += objectHashCode(e);
                }
                return h;
            }
            if (obj instanceof IdentityHashMap) {
                int h = 0;
                for (Map.Entry<?, ?> e : ((Map<?, ?>) obj).entrySet()) {
                    h += identityHashCode(e.getKey()) ^ identityHashCode(e.getValue());
                }
                return h;
            }
            if (obj instanceof Map) {
                int h = 0;
                for (Map.Entry<?, ?> e : ((Map<?, ?>) obj).entrySet()) {
                    h += objectHashCode(e.getKey()) ^ objectHashCode(e.getValue());
                }
                return h;
            }
            return obj.hashCode();
        } catch (ConcurrentModificationException | UnsupportedOperationException e) {
            return obj.hashCode();
        } finally {
            inProgress.remove(obj);
            if (created || inProgress.isEmpty()) {
                HASH_IN_PROGRESS.remove();
            }
        }
    }

    public static int objectHashCode(Object obj) {
        if (obj == null) return 0;
        if (obj instanceof String) {
            return obj.hashCode();
        }
        Class<?> cls = obj.getClass();
        if (FAST_PURE_HASH_CLASS.get(cls)) {
            return obj.hashCode();
        }
        if (RewindScheduler.isActive()) {
            if (USES_OBJECT_HASH_CODE.get(cls)) {
                return identityHashCode(obj);
            }
            if (isJdkContainerClass(cls)) {
                if (obj instanceof Optional) {
                    Optional<?> opt = (Optional<?>) obj;
                    return opt.isPresent() ? objectHashCode(opt.get()) : 0;
                }
                if (obj instanceof Map.Entry
                        || obj instanceof List
                        || obj instanceof Set
                        || obj instanceof Map) {
                    return containerHashCode(obj);
                }
            }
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
            if (RewindHooks.threadInterrupted()) {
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
            if (cf.isDone()) {
                return;
            }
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
            if (cf.isDone()) {
                return;
            }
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
    private static final Map<WeakIdentityKey, RewindScheduler.ScopedHb> FUTURE_COMPLETION_HB = new HashMap<>();

    private static void drainFutureQueue() {
        WeakIdentityKey key;
        while ((key = (WeakIdentityKey) FUTURE_QUEUE.poll()) != null) {
            FUTURE_COMPLETION_HB.remove(key);
        }
    }

    static void recordFutureCompletionHb(Object future) {
        if (future instanceof RewindCompletableFuture<?> || future instanceof RewindCooperativeFuture) return;
        RewindScheduler.ScopedHb clock = RewindScheduler.snapshotScopedHb();
        if (clock == null) return;
        synchronized (FUTURE_COMPLETION_HB) {
            drainFutureQueue();
            WeakIdentityKey key = new WeakIdentityKey(future, FUTURE_QUEUE);
            RewindScheduler.ScopedHb prev = FUTURE_COMPLETION_HB.get(key);
            if (prev == null || prev.sessionEpoch != clock.sessionEpoch) {
                FUTURE_COMPLETION_HB.put(key, clock);
            }
        }
    }

    static void mergeFutureCompletionHb(Object future) {
        if (!RewindScheduler.isActive() || future instanceof RewindCooperativeFuture) return;
        long[] clock;
        if (future instanceof RewindCompletableFuture<?>) {
            clock = ((RewindCompletableFuture<?>) future).getCompletionHb();
        } else {
            RewindScheduler.ScopedHb scoped;
            synchronized (FUTURE_COMPLETION_HB) {
                drainFutureQueue();
                scoped = FUTURE_COMPLETION_HB.get(new WeakIdentityKey(future, null));
            }
            clock = RewindScheduler.unwrapScopedHbForCurrentSession(scoped);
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

    private static final int CF_OVERRIDE_GET = 1;
    private static final int CF_OVERRIDE_GET_TIMED = 2;
    private static final int CF_OVERRIDE_JOIN = 4;

    private static final ClassValue<Integer> CF_OVERRIDES = new ClassValue<Integer>() {
        @Override
        protected Integer computeValue(Class<?> cls) {
            if (cls == CompletableFuture.class || RewindCompletableFuture.class.isAssignableFrom(cls)) {
                return Integer.valueOf(0);
            }
            int mask = 0;
            try {
                if (cls.getMethod("get").getDeclaringClass() != CompletableFuture.class) {
                    mask |= CF_OVERRIDE_GET;
                }
            } catch (Throwable t) {
                mask |= CF_OVERRIDE_GET;
            }
            try {
                if (cls.getMethod("get", long.class, TimeUnit.class).getDeclaringClass() != CompletableFuture.class) {
                    mask |= CF_OVERRIDE_GET_TIMED;
                }
            } catch (Throwable t) {
                mask |= CF_OVERRIDE_GET_TIMED;
            }
            try {
                if (cls.getMethod("join").getDeclaringClass() != CompletableFuture.class) {
                    mask |= CF_OVERRIDE_JOIN;
                }
            } catch (Throwable t) {
                mask |= CF_OVERRIDE_JOIN;
            }
            return Integer.valueOf(mask);
        }
    };

    private static boolean overridesCompletableFutureWait(CompletableFuture<?> cf, int flag) {
        if (cf == null) {
            return false;
        }
        Class<?> cls = cf.getClass();
        if (cls == CompletableFuture.class) {
            return false;
        }
        return (CF_OVERRIDES.get(cls).intValue() & flag) != 0;
    }

    private static final class CfWaiterRegistration {
        volatile RewindScheduler sched;
        volatile Thread waiter;
        volatile CompletableFuture<?> cf;
        volatile boolean active = true;

        CfWaiterRegistration(RewindScheduler sched, Thread waiter, CompletableFuture<?> cf) {
            this.sched = sched;
            this.waiter = waiter;
            this.cf = cf;
        }

        void wake() {
            if (!active) {
                return;
            }
            RewindScheduler s = this.sched;
            Thread w = this.waiter;
            CompletableFuture<?> targetCf = this.cf;
            if (!active || s == null || w == null || targetCf == null) {
                return;
            }
            s.wakeCfWaiter(w, targetCf);
        }

        void cancelAndClear() {
            active = false;
            sched = null;
            waiter = null;
            cf = null;
        }
    }

    private static final class CfWaitHub {
        final WeakReference<CompletableFuture<?>> cfRef;
        final Object lock = new Object();
        final Set<CfWaiterRegistration> waiters = new LinkedHashSet<>();
        boolean completed = false;
        boolean listenerAttached = false;

        CfWaitHub(CompletableFuture<?> cf) {
            this.cfRef = new WeakReference<CompletableFuture<?>>(cf);
        }

        void unregister(CfWaiterRegistration reg) {
            synchronized (lock) {
                waiters.remove(reg);
            }
        }

        void clearWaiters() {
            CfWaiterRegistration[] snapshot;
            synchronized (lock) {
                if (waiters.isEmpty()) {
                    return;
                }
                snapshot = waiters.toArray(new CfWaiterRegistration[0]);
                waiters.clear();
            }
            for (int i = 0; i < snapshot.length; i++) {
                snapshot[i].cancelAndClear();
            }
        }

        void onComplete() {
            CompletableFuture<?> targetCf = cfRef.get();
            if (targetCf != null) {
                recordFutureCompletionHb(targetCf);
            }
            CfWaiterRegistration[] snapshot;
            synchronized (lock) {
                completed = true;
                if (waiters.isEmpty()) {
                    snapshot = null;
                } else {
                    snapshot = waiters.toArray(new CfWaiterRegistration[0]);
                    waiters.clear();
                }
            }
            removeCfWaitHub(targetCf, this);
            if (snapshot != null) {
                if (snapshot.length == 1) {
                    snapshot[0].wake();
                    return;
                }
                RewindScheduler firstSched = null;
                List<Thread> firstThreads = null;
                List<RewindScheduler> extraScheds = null;
                List<List<Thread>> extraThreads = null;
                for (int i = 0; i < snapshot.length; i++) {
                    CfWaiterRegistration reg = snapshot[i];
                    if (!reg.active) {
                        continue;
                    }
                    RewindScheduler s = reg.sched;
                    Thread w = reg.waiter;
                    CompletableFuture<?> regCf = reg.cf;
                    if (!reg.active || s == null || w == null || regCf == null) {
                        continue;
                    }
                    if (firstSched == null) {
                        firstSched = s;
                        firstThreads = new ArrayList<>(snapshot.length);
                        firstThreads.add(w);
                    } else if (firstSched == s) {
                        firstThreads.add(w);
                    } else {
                        if (extraScheds == null) {
                            extraScheds = new ArrayList<>(2);
                            extraThreads = new ArrayList<>(2);
                        }
                        int idx = -1;
                        for (int k = 0; k < extraScheds.size(); k++) {
                            if (extraScheds.get(k) == s) {
                                idx = k;
                                break;
                            }
                        }
                        if (idx < 0) {
                            extraScheds.add(s);
                            List<Thread> list = new ArrayList<>(2);
                            list.add(w);
                            extraThreads.add(list);
                        } else {
                            extraThreads.get(idx).add(w);
                        }
                    }
                }
                if (firstSched != null && firstThreads != null) {
                    firstSched.wakeCfWaiters(firstThreads, targetCf);
                }
                if (extraScheds != null) {
                    for (int k = 0; k < extraScheds.size(); k++) {
                        extraScheds.get(k).wakeCfWaiters(extraThreads.get(k), targetCf);
                    }
                }
            }
        }
    }

    private static final ReferenceQueue<Object> CF_HUB_QUEUE = new ReferenceQueue<>();
    private static final Map<WeakIdentityKey, CfWaitHub> CF_HUBS = new HashMap<>();

    private static void drainCfHubQueueLocked() {
        WeakIdentityKey key;
        while ((key = (WeakIdentityKey) CF_HUB_QUEUE.poll()) != null) {
            CF_HUBS.remove(key);
        }
    }

    private static CfWaitHub getOrCreateCfWaitHub(CompletableFuture<?> cf) {
        synchronized (CF_HUBS) {
            drainCfHubQueueLocked();
            WeakIdentityKey lookup = new WeakIdentityKey(cf, null);
            CfWaitHub hub = CF_HUBS.get(lookup);
            if (hub == null) {
                hub = new CfWaitHub(cf);
                CF_HUBS.put(new WeakIdentityKey(cf, CF_HUB_QUEUE), hub);
            }
            return hub;
        }
    }

    private static void removeCfWaitHub(CompletableFuture<?> cf, CfWaitHub hub) {
        synchronized (CF_HUBS) {
            drainCfHubQueueLocked();
            if (cf != null) {
                CF_HUBS.remove(new WeakIdentityKey(cf, null), hub);
            }
        }
    }

    private static void clearCfHubWaitersForSession() {
        CfWaitHub[] hubs;
        synchronized (CF_HUBS) {
            drainCfHubQueueLocked();
            if (CF_HUBS.isEmpty()) {
                return;
            }
            hubs = CF_HUBS.values().toArray(new CfWaitHub[0]);
        }
        for (int i = 0; i < hubs.length; i++) {
            hubs[i].clearWaiters();
        }
    }

    private static boolean awaitPlainCompletableFuture(
            RewindScheduler sched,
            CompletableFuture<?> cf,
            boolean timed,
            long timeoutNs,
            boolean interruptible,
            String sourceFile,
            int line
    ) throws InterruptedException {
        CfWaitHub hub = getOrCreateCfWaitHub(cf);
        CfWaiterRegistration reg = new CfWaiterRegistration(sched, Thread.currentThread(), cf);
        boolean attachListener = false;
        boolean alreadyCompleted = false;
        synchronized (hub.lock) {
            if (hub.completed || cf.isDone()) {
                hub.completed = true;
                alreadyCompleted = true;
            } else {
                hub.waiters.add(reg);
                if (!hub.listenerAttached) {
                    hub.listenerAttached = true;
                    attachListener = true;
                }
            }
        }
        if (alreadyCompleted) {
            reg.cancelAndClear();
            return true;
        }
        if (attachListener) {
            boolean attached = false;
            try {
                final CfWaitHub hubRef = hub;
                cf.whenComplete((v, ex) -> hubRef.onComplete());
                attached = true;
            } finally {
                if (!attached) {
                    synchronized (hub.lock) {
                        hub.listenerAttached = false;
                        hub.waiters.remove(reg);
                    }
                    reg.cancelAndClear();
                }
            }
        }
        try {
            return sched.awaitCompletableFuture(cf, timed, timeoutNs, interruptible, fileLoc(sourceFile, line));
        } finally {
            hub.unregister(reg);
            reg.cancelAndClear();
        }
    }

    public static <T> T cfGet(CompletableFuture<T> cf) throws InterruptedException, ExecutionException {
        return cfGet(cf, "", 0);
    }

    public static <T> T cfGet(CompletableFuture<T> cf, String sourceFile, int line)
            throws InterruptedException, ExecutionException {
        if (!RewindScheduler.isActive()
                || cf instanceof RewindCompletableFuture
                || isMockitoMock(cf)
                || overridesCompletableFutureWait(cf, CF_OVERRIDE_GET)) {
            return completedGet(cf);
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return completedGet(cf);
        }
        if (cf.isDone()) {
            return completedGet(cf);
        }
        if (RewindHooks.threadInterrupted()) {
            throw new InterruptedException();
        }
        awaitPlainCompletableFuture(sched, cf, false, 0L, true, sourceFile, line);
        return completedGet(cf);
    }

    public static <T> T cfGet(CompletableFuture<T> cf, long timeout, TimeUnit unit)
            throws InterruptedException, ExecutionException, TimeoutException {
        return cfGet(cf, timeout, unit, "", 0);
    }

    public static <T> T cfGet(CompletableFuture<T> cf, long timeout, TimeUnit unit, String sourceFile, int line)
            throws InterruptedException, ExecutionException, TimeoutException {
        if (!RewindScheduler.isActive()
                || cf instanceof RewindCompletableFuture
                || isMockitoMock(cf)
                || overridesCompletableFutureWait(cf, CF_OVERRIDE_GET_TIMED)) {
            return completedGet(cf, timeout, unit);
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return completedGet(cf, timeout, unit);
        }
        long timeoutNs = unit.toNanos(timeout);
        if (cf.isDone()) {
            return completedGet(cf, timeout, unit);
        }
        if (RewindHooks.threadInterrupted()) {
            throw new InterruptedException();
        }
        if (timeoutNs <= 0L) {
            throw new TimeoutException();
        }
        boolean done = awaitPlainCompletableFuture(sched, cf, true, timeoutNs, true, sourceFile, line);
        if (!done && !cf.isDone()) {
            throw new TimeoutException();
        }
        return completedGet(cf, timeout, unit);
    }

    public static <T> T cfJoin(CompletableFuture<T> cf) {
        return cfJoin(cf, "", 0);
    }

    public static <T> T cfJoin(CompletableFuture<T> cf, String sourceFile, int line) {
        if (!RewindScheduler.isActive()
                || cf instanceof RewindCompletableFuture
                || isMockitoMock(cf)
                || overridesCompletableFutureWait(cf, CF_OVERRIDE_JOIN)) {
            return completedJoin(cf);
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return completedJoin(cf);
        }
        if (cf.isDone()) {
            return completedJoin(cf);
        }
        try {
            awaitPlainCompletableFuture(sched, cf, false, 0L, false, sourceFile, line);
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
        if (RewindHooks.threadInterrupted()) {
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
        if (RewindHooks.threadInterrupted()) {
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
        return completedGet(future, timeout, unit);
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
        return RewindIoReactor.connectChannel(channel, target, fileLoc(sourceFile, line));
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
        return RewindIoReactor.acceptChannel(channel, fileLoc(sourceFile, line));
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
            RewindIoReactor.onChannelClosed(ch);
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
        RewindIoReactor.onChannelListening(bound);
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
        if (socket == null) {
            throw new NullPointerException();
        }
        if (!RewindScheduler.isActive()) {
            return socket.getInputStream();
        }
        Class<?> cls = socket.getClass();
        if (cls == RewindSocket.class) {
            return RewindIoReactor.wrapInput(socket, ((RewindSocket) socket).rawInputStream(), fileLoc(sourceFile, line));
        }
        if (cls != Socket.class) {
            InputStream raw = socket.getInputStream();
            if (!socket.isConnected() || raw instanceof RewindIoReactor.CoopInputStream) {
                return raw;
            }
            return RewindIoReactor.wrapInput(socket, raw, fileLoc(sourceFile, line));
        }
        return RewindIoReactor.wrapInput(socket, socket.getInputStream(), fileLoc(sourceFile, line));
    }

    public static OutputStream socketGetOutputStream(Socket socket) throws IOException {
        return socketGetOutputStream(socket, "", 0);
    }

    public static OutputStream socketGetOutputStream(Socket socket, String sourceFile, int line) throws IOException {
        if (socket == null) {
            throw new NullPointerException();
        }
        if (!RewindScheduler.isActive()) {
            return socket.getOutputStream();
        }
        Class<?> cls = socket.getClass();
        if (cls == RewindSocket.class) {
            return RewindIoReactor.wrapOutput(socket, ((RewindSocket) socket).rawOutputStream(), fileLoc(sourceFile, line));
        }
        if (cls != Socket.class) {
            OutputStream raw = socket.getOutputStream();
            if (!socket.isConnected() || raw instanceof RewindIoReactor.CoopOutputStream) {
                return raw;
            }
            return RewindIoReactor.wrapOutput(socket, raw, fileLoc(sourceFile, line));
        }
        return RewindIoReactor.wrapOutput(socket, socket.getOutputStream(), fileLoc(sourceFile, line));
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
        if (!RewindScheduler.isActive()) {
            return channel.read(dst);
        }
        return RewindIoReactor.readChannel(channel, dst, fileLoc(sourceFile, line));
    }

    public static long socketChannelRead(SocketChannel channel, ByteBuffer[] dsts, String sourceFile, int line)
            throws IOException {
        if (dsts == null) {
            return channel.read(dsts);
        }
        return socketChannelRead(channel, dsts, 0, dsts.length, sourceFile, line);
    }

    public static long socketChannelRead(
            SocketChannel channel, ByteBuffer[] dsts, int offset, int length, String sourceFile, int line)
            throws IOException {
        if (!RewindScheduler.isActive()) {
            return channel.read(dsts, offset, length);
        }
        return RewindIoReactor.readChannel(channel, dsts, offset, length, fileLoc(sourceFile, line));
    }

    public static int socketChannelWrite(SocketChannel channel, ByteBuffer src) throws IOException {
        return socketChannelWrite(channel, src, "", 0);
    }

    public static int socketChannelWrite(SocketChannel channel, ByteBuffer src, String sourceFile, int line)
            throws IOException {
        if (!RewindScheduler.isActive()) {
            return channel.write(src);
        }
        return RewindIoReactor.writeChannel(channel, src, fileLoc(sourceFile, line));
    }

    public static long socketChannelWrite(SocketChannel channel, ByteBuffer[] srcs, String sourceFile, int line)
            throws IOException {
        if (srcs == null) {
            return channel.write(srcs);
        }
        return socketChannelWrite(channel, srcs, 0, srcs.length, sourceFile, line);
    }

    public static long socketChannelWrite(
            SocketChannel channel, ByteBuffer[] srcs, int offset, int length, String sourceFile, int line)
            throws IOException {
        if (!RewindScheduler.isActive()) {
            return channel.write(srcs, offset, length);
        }
        return RewindIoReactor.writeChannel(channel, srcs, offset, length, fileLoc(sourceFile, line));
    }

    public static boolean socketChannelFinishConnect(SocketChannel channel) throws IOException {
        return socketChannelFinishConnect(channel, "", 0);
    }

    public static boolean socketChannelFinishConnect(SocketChannel channel, String sourceFile, int line)
            throws IOException {
        if (!RewindScheduler.isActive()) {
            return channel.finishConnect();
        }
        return RewindIoReactor.finishConnectChannel(channel, fileLoc(sourceFile, line));
    }

    public static int byteChannelRead(ReadableByteChannel ch, ByteBuffer dst, String sourceFile, int line)
            throws IOException {
        if (ch instanceof SocketChannel) {
            return socketChannelRead((SocketChannel) ch, dst, sourceFile, line);
        }
        return ch.read(dst);
    }

    public static int byteChannelWrite(WritableByteChannel ch, ByteBuffer src, String sourceFile, int line)
            throws IOException {
        if (ch instanceof SocketChannel) {
            return socketChannelWrite((SocketChannel) ch, src, sourceFile, line);
        }
        return ch.write(src);
    }

    public static long scatteringChannelRead(ScatteringByteChannel ch, ByteBuffer[] dsts, String sourceFile, int line)
            throws IOException {
        if (ch instanceof SocketChannel) {
            return socketChannelRead((SocketChannel) ch, dsts, sourceFile, line);
        }
        return ch.read(dsts);
    }

    public static long scatteringChannelRead(
            ScatteringByteChannel ch, ByteBuffer[] dsts, int offset, int length, String sourceFile, int line)
            throws IOException {
        if (ch instanceof SocketChannel) {
            return socketChannelRead((SocketChannel) ch, dsts, offset, length, sourceFile, line);
        }
        return ch.read(dsts, offset, length);
    }

    public static long gatheringChannelWrite(GatheringByteChannel ch, ByteBuffer[] srcs, String sourceFile, int line)
            throws IOException {
        if (ch instanceof SocketChannel) {
            return socketChannelWrite((SocketChannel) ch, srcs, sourceFile, line);
        }
        return ch.write(srcs);
    }

    public static long gatheringChannelWrite(
            GatheringByteChannel ch, ByteBuffer[] srcs, int offset, int length, String sourceFile, int line)
            throws IOException {
        if (ch instanceof SocketChannel) {
            return socketChannelWrite((SocketChannel) ch, srcs, offset, length, sourceFile, line);
        }
        return ch.write(srcs, offset, length);
    }

    public static SocketChannel socketChannelOpen(SocketAddress remote, String sourceFile, int line)
            throws IOException {
        SocketChannel ch = SocketChannel.open();
        try {
            socketChannelConnect(ch, remote, sourceFile, line);
            return ch;
        } catch (IOException | RuntimeException | Error t) {
            try {
                ch.close();
            } catch (Throwable suppressed) {
                t.addSuppressed(suppressed);
            }
            throw t;
        }
    }

    public static SocketChannel socketChannelShutdownOutput(SocketChannel channel) throws IOException {
        SocketChannel res = channel.shutdownOutput();
        RewindIoReactor.onChannelShutdownOutput(channel);
        return res;
    }

    public static SocketChannel socketChannelShutdownInput(SocketChannel channel) throws IOException {
        SocketChannel res = channel.shutdownInput();
        RewindIoReactor.onChannelShutdownInput(channel);
        return res;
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
        Selector res = sel.wakeup();
        if (sel != null && RewindScheduler.isActive()) {
            RewindIoReactor.onSelectorWakeup(RewindScheduler.current(), sel);
        }
        return res;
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
            if (sched != null) {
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
            if (sched != null) {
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
            if (sched != null) {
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
            if (sched != null) {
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
        consumeSelectorWakeup(sel);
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
        consumeSelectorWakeup(sel);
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
        if (path != null) {
            noteClinitEnvDependency(op != null ? op : "fs");
        }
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
        if (file != null) {
            noteClinitEnvDependency(op != null ? op : "fs");
        }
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

    private static final int MAX_METHOD_INVOKE_UNWRAP = 8;

    private static boolean isMetaMethodInvoke(Method m) {
        return m != null
                && m.getDeclaringClass() == Method.class
                && "invoke".equals(m.getName())
                && m.getParameterCount() == 2;
    }

    private static boolean canUnwrapMetaInvoke(Object target, Object[] args) {
        return target instanceof Method
                && args != null
                && args.length == 2
                && (args[1] == null || args[1] instanceof Object[]);
    }

    private static void retireOnMetaInvokeDepthLimit() {
        if (RewindStaticUndoLog.ACTIVE) {
            RewindStaticUndoLog.requireRetire("reflective_method_invoke_depth_limit");
        }
    }

    public static boolean onMethodInvokeBefore(
            Method method, Object target, Object[] args, String sourceFile, int line) {
        if (method == null) {
            return false;
        }
        Class<?> decl = method.getDeclaringClass();
        if (decl != Field.class && decl != Method.class) {
            return false;
        }
        int depth = 0;
        while (isMetaMethodInvoke(method) && depth < MAX_METHOD_INVOKE_UNWRAP) {
            if (!canUnwrapMetaInvoke(target, args)) {
                return false;
            }
            method = (Method) target;
            target = args[0];
            args = (Object[]) args[1];
            depth++;
        }
        if (isMetaMethodInvoke(method)) {
            if (canUnwrapMetaInvoke(target, args)) {
                retireOnMetaInvokeDepthLimit();
            }
            return false;
        }
        if (method.getDeclaringClass() == Field.class
                && isFieldReflectiveSetMethod(method)
                && target instanceof Field
                && args != null
                && args.length == 2) {
            return onReflectiveFieldWriteBefore((Field) target, args[0], sourceFile, line);
        }
        return false;
    }

    public static Object onMethodInvokeAfter(
            boolean deferredRetire, Object result, Method method, Object target, Object[] args) {
        return onMethodInvokeAfter(deferredRetire, result, method, target, args, "", 0);
    }

    public static Object onMethodInvokeAfter(
            boolean deferredRetire, Object result, Method method, Object target, Object[] args,
            String sourceFile, int line) {
        if (method == null) {
            return result;
        }
        Class<?> decl = method.getDeclaringClass();
        if (!deferredRetire
                && decl != Field.class
                && decl != AccessibleObject.class
                && decl != Method.class
                && decl != MethodHandles.Lookup.class
                && decl != MethodHandles.class
                && !ByteBuffer.class.isAssignableFrom(decl)
                && !RewindVarHandleSupport.isVarHandleClass(decl)) {
            return result;
        }
        int depth = 0;
        while (isMetaMethodInvoke(method) && depth < MAX_METHOD_INVOKE_UNWRAP) {
            if (!canUnwrapMetaInvoke(target, args)) {
                return result;
            }
            method = (Method) target;
            target = args[0];
            args = (Object[]) args[1];
            depth++;
        }
        if (isMetaMethodInvoke(method)) {
            retireOnMetaInvokeDepthLimit();
            return result;
        }
        decl = method.getDeclaringClass();
        String name = method.getName();
        if (decl == Field.class && isFieldReflectiveSetMethod(method) && target instanceof Field) {
            Object fieldTarget = (args != null && args.length >= 1) ? args[0] : null;
            onReflectiveFieldWriteAfter(deferredRetire, (Field) target, fieldTarget, sourceFile, line);
            return result;
        }
        if (deferredRetire && target instanceof Field) {
            Object fieldTarget = (args != null && args.length >= 1) ? args[0] : null;
            onReflectiveFieldWriteAfter(true, (Field) target, fieldTarget, sourceFile, line);
        }
        if ((decl == Field.class || decl == AccessibleObject.class) && "setAccessible".equals(name)) {
            if (method.getParameterCount() == 1 && target instanceof Field
                    && args != null && args.length == 1 && Boolean.TRUE.equals(args[0])) {
                onFieldSetAccessible((Field) target, true);
            } else if (decl == AccessibleObject.class && method.getParameterCount() == 2
                    && args != null && args.length == 2
                    && args[0] instanceof AccessibleObject[] && Boolean.TRUE.equals(args[1])) {
                for (AccessibleObject ao : (AccessibleObject[]) args[0]) {
                    if (ao instanceof Field) {
                        onFieldSetAccessible((Field) ao, true);
                    }
                }
            }
            return result;
        }
        if (decl == MethodHandles.Lookup.class && target instanceof MethodHandles.Lookup && args != null) {
            MethodHandles.Lookup lookup = (MethodHandles.Lookup) target;
            if ("findStaticSetter".equals(name) && args.length == 3
                    && args[0] instanceof Class<?> && args[1] instanceof String && args[2] instanceof Class<?>
                    && result instanceof MethodHandle) {
                return onLookupFindStaticSetter(
                        (MethodHandle) result, (Class<?>) args[0], (String) args[1], (Class<?>) args[2]);
            }
            if ("unreflectSetter".equals(name) && args.length == 1 && args[0] instanceof Field
                    && result instanceof MethodHandle) {
                Field f = (Field) args[0];
                onFieldSetAccessible(f, true);
                return onUnreflectSetter((MethodHandle) result, f);
            }
            if ("findSetter".equals(name) && args.length >= 2
                    && args[0] instanceof Class<?> && args[1] instanceof String) {
                onLookupFindSetter((Class<?>) args[0], (String) args[1]);
                return result;
            }
            if ("findVirtual".equals(name) && args.length == 3
                    && args[0] instanceof Class<?> && args[1] instanceof String && args[2] instanceof MethodType
                    && result instanceof MethodHandle) {
                return RewindVarHandleSupport.afterLookupFindVirtual(
                        lookup, (Class<?>) args[0], (String) args[1], (MethodType) args[2], (MethodHandle) result);
            }
            if ("findStatic".equals(name) && args.length == 3
                    && args[0] instanceof Class<?> && args[1] instanceof String && args[2] instanceof MethodType
                    && result instanceof MethodHandle) {
                return RewindVarHandleSupport.afterLookupFindStatic(
                        lookup, (Class<?>) args[0], (String) args[1], (MethodType) args[2], (MethodHandle) result);
            }
            if ("bind".equals(name) && args.length == 3
                    && args[1] instanceof String && args[2] instanceof MethodType
                    && result instanceof MethodHandle) {
                return RewindVarHandleSupport.afterLookupBind(
                        lookup, args[0], (String) args[1], (MethodType) args[2], (MethodHandle) result);
            }
            if ("unreflect".equals(name) && args.length == 1 && args[0] instanceof Method
                    && result instanceof MethodHandle) {
                return RewindVarHandleSupport.afterLookupUnreflect(
                        lookup, (Method) args[0], (MethodHandle) result);
            }
            if ("findVarHandle".equals(name) && args.length == 3
                    && args[0] instanceof Class<?> && args[1] instanceof String && args[2] instanceof Class<?>) {
                return RewindVarHandleSupport.afterLookupFindVarHandle(
                        lookup, (Class<?>) args[0], (String) args[1], (Class<?>) args[2], result);
            }
            if ("findStaticVarHandle".equals(name) && args.length == 3
                    && args[0] instanceof Class<?> && args[1] instanceof String && args[2] instanceof Class<?>) {
                return RewindVarHandleSupport.afterLookupFindStaticVarHandle(
                        lookup, (Class<?>) args[0], (String) args[1], (Class<?>) args[2], result);
            }
            if ("unreflectVarHandle".equals(name) && args.length == 1 && args[0] instanceof Field) {
                return RewindVarHandleSupport.afterLookupUnreflectVarHandle(lookup, (Field) args[0], result);
            }
            return result;
        }
        if (decl == MethodHandles.class && args != null) {
            if ("arrayElementVarHandle".equals(name) && args.length == 1) {
                return RewindVarHandleSupport.afterArrayElementVarHandle(result);
            }
            if ("byteArrayViewVarHandle".equals(name) && args.length == 2
                    && args[0] instanceof Class<?> && args[1] instanceof ByteOrder) {
                return RewindVarHandleSupport.afterByteArrayViewVarHandle(
                        (Class<?>) args[0], (ByteOrder) args[1], result);
            }
            if ("byteBufferViewVarHandle".equals(name) && args.length == 2
                    && args[0] instanceof Class<?> && args[1] instanceof ByteOrder) {
                return RewindVarHandleSupport.afterByteBufferViewVarHandle(
                        (Class<?>) args[0], (ByteOrder) args[1], result);
            }
            if (("varHandleInvoker".equals(name) || "varHandleExactInvoker".equals(name))
                    && args.length == 2
                    && args[1] instanceof MethodType
                    && result instanceof MethodHandle) {
                return RewindVarHandleSupport.afterVarHandleInvoker(
                        args[0], (MethodType) args[1], "varHandleExactInvoker".equals(name), (MethodHandle) result);
            }
        }
        if (RewindVarHandleSupport.isVarHandleClass(decl) && target != null) {
            if ("toMethodHandle".equals(name)
                    && args != null && args.length == 1
                    && result instanceof MethodHandle) {
                return RewindVarHandleSupport.afterVarHandleToMethodHandle(
                        target, args[0], (MethodHandle) result);
            }
            if (("withInvokeExactBehavior".equals(name) || "withInvokeBehavior".equals(name))
                    && method.getParameterCount() == 0
                    && (args == null || args.length == 0)) {
                return RewindVarHandleSupport.afterVarHandleBehavior(target, result);
            }
        }
        if (ByteBuffer.class.isAssignableFrom(decl)
                && target instanceof ByteBuffer
                && result instanceof ByteBuffer) {
            ByteBuffer source = (ByteBuffer) target;
            ByteBuffer derived = (ByteBuffer) result;
            if ("duplicate".equals(name) || "asReadOnlyBuffer".equals(name)) {
                RewindVarHandles.registerByteBufferDuplicateOrReadOnly(source, derived);
            } else if ("slice".equals(name)) {
                if (method.getParameterCount() == 2 && args != null && args.length == 2
                        && args[0] instanceof Integer) {
                    RewindVarHandles.registerByteBufferSlice(source, derived, ((Integer) args[0]).intValue());
                } else if (method.getParameterCount() == 0) {
                    RewindVarHandles.registerByteBufferSlice(source, derived, source.position());
                }
            } else if ("alignedSlice".equals(name) && method.getParameterCount() == 1
                    && args != null && args.length == 1 && args[0] instanceof Integer) {
                RewindVarHandles.registerByteBufferAlignedSlice(
                        source, derived, source.position(), ((Integer) args[0]).intValue());
            }
        }
        return result;
    }

    public static boolean shouldInterceptMethodInvoke(Method method) {
        if (method == null) {
            return false;
        }
        Class<?> decl = method.getDeclaringClass();
        String name = method.getName();
        if (decl == Authenticator.class && "setDefault".equals(name) && method.getParameterCount() == 1) {
            return true;
        }
        if (decl == MethodHandles.Lookup.class && "revealDirect".equals(name) && method.getParameterCount() == 1) {
            return true;
        }
        if (decl == LambdaMetafactory.class
                && (("metafactory".equals(name) && method.getParameterCount() == 6)
                        || ("altMetafactory".equals(name) && method.getParameterCount() == 4))) {
            return true;
        }
        return RewindScheduler.isActive()
                && decl == Executors.class
                && isInterceptedExecutorsFactory(name, method.getParameterTypes());
    }

    public static Object methodInvoke(Method method, Object target, Object[] args)
            throws IllegalAccessException, IllegalArgumentException, InvocationTargetException {
        if (method != null) {
            Class<?> decl = method.getDeclaringClass();
            String name = method.getName();
            if (decl == Authenticator.class && "setDefault".equals(name) && method.getParameterCount() == 1) {
                Object res = method.invoke(target, args);
                authenticatorSetDefaultCalled = true;
                return res;
            }
            if (decl == MethodHandles.Lookup.class
                    && "revealDirect".equals(name)
                    && method.getParameterCount() == 1
                    && target instanceof MethodHandles.Lookup
                    && args != null && args.length == 1
                    && args[0] instanceof MethodHandle) {
                MethodHandle orig = unwrapMethodHandle((MethodHandle) args[0]);
                if (orig != args[0]) {
                    return method.invoke(target, new Object[]{orig});
                }
            }
            if (decl == LambdaMetafactory.class) {
                if ("metafactory".equals(name)
                        && method.getParameterCount() == 6
                        && args != null && args.length == 6
                        && args[4] instanceof MethodHandle) {
                    MethodHandle orig = unwrapMethodHandle((MethodHandle) args[4]);
                    if (orig != args[4]) {
                        Object[] copy = args.clone();
                        copy[4] = orig;
                        return method.invoke(target, copy);
                    }
                }
                if ("altMetafactory".equals(name)
                        && method.getParameterCount() == 4
                        && args != null && args.length == 4
                        && args[3] instanceof Object[]) {
                    Object[] varargs = (Object[]) args[3];
                    if (varargs.length >= 2 && varargs[1] instanceof MethodHandle) {
                        MethodHandle orig = unwrapMethodHandle((MethodHandle) varargs[1]);
                        if (orig != varargs[1]) {
                            Object[] varargsCopy = varargs.clone();
                            varargsCopy[1] = orig;
                            Object[] copy = args.clone();
                            copy[3] = varargsCopy;
                            return method.invoke(target, copy);
                        }
                    }
                }
            }
        }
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

    // ---- Map check-then-act & non-thread-safe container hooks ----

    private static final ClassValue<Boolean> USES_DEFAULT_OBJECT_HASHCODE = new ClassValue<Boolean>() {
        @Override
        protected Boolean computeValue(Class<?> type) {
            if (type.isPrimitive() || type.isArray()) {
                return Boolean.TRUE;
            }
            try {
                return type.getMethod("hashCode").getDeclaringClass() == Object.class;
            } catch (NoSuchMethodException e) {
                return Boolean.TRUE;
            }
        }
    };

    private static boolean usesDefaultObjectHashCode(Class<?> cls) {
        return cls != null && USES_DEFAULT_OBJECT_HASHCODE.get(cls).booleanValue();
    }

    private static int peekIdentityHashCode(Object obj) {
        if (obj == null || !RewindScheduler.isActive()) {
            return 0;
        }
        RewindScheduler sched = RewindScheduler.current();
        return sched != null ? sched.peekIdentityHashCode(obj) : 0;
    }

    private static String padUnsignedHex(int v) {
        char[] chars = new char[8];
        for (int i = 7; i >= 0; i--) {
            int nibble = v & 0xF;
            chars[i] = (char) (nibble < 10 ? ('0' + nibble) : ('a' + nibble - 10));
            v >>>= 4;
        }
        return new String(chars);
    }

    private static boolean isNonThreadSafeMap(Object obj) {
        if (obj == null) {
            return false;
        }
        Class<?> cls = obj.getClass();
        return cls == HashMap.class
                || cls == LinkedHashMap.class
                || cls == TreeMap.class
                || cls == IdentityHashMap.class
                || cls == WeakHashMap.class;
    }

    private static boolean isNonThreadSafeContainer(Object obj) {
        if (isNonThreadSafeMap(obj)) {
            return true;
        }
        if (obj == null) {
            return false;
        }
        Class<?> cls = obj.getClass();
        return cls == ArrayList.class
                || cls == LinkedList.class
                || cls == HashSet.class
                || cls == LinkedHashSet.class
                || cls == TreeSet.class
                || cls == ArrayDeque.class
                || cls == PriorityQueue.class
                || cls == StringBuilder.class;
    }

    static void recordMapCta(Map<?, ?> map, Object key, boolean isWrite, String sourceFile, int line) {
        if (map != null && isWrite && key != null && RewindScheduler.isActive()
                && (map instanceof IdentityHashMap || usesDefaultObjectHashCode(key.getClass()))) {
            identityHashCode(key);
        }
        if (map != null && RewindScheduler.isActive() && isNonThreadSafeMap(map)) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.onNonThreadSafeCollectionAccess(map, isWrite, fileLoc(sourceFile, line));
            }
        }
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
        if (isNonThreadSafeMap(map) && RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                boolean entered = sched.beginUnsafeCollectionMutation(map, "put", fileLoc(sourceFile, line));
                try {
                    return RewindCollectionHooks.mapPut(map, key, value, sourceFile, line);
                } finally {
                    if (entered) {
                        sched.endUnsafeCollectionMutation(map);
                    }
                }
            }
        }
        return RewindCollectionHooks.mapPut(map, key, value, sourceFile, line);
    }

    public static Object mapRemove(Map<?, ?> map, Object key, String sourceFile, int line) {
        if (isNonThreadSafeMap(map) && RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                boolean entered = sched.beginUnsafeCollectionMutation(map, "remove", fileLoc(sourceFile, line));
                try {
                    return RewindCollectionHooks.mapRemove(map, key, sourceFile, line);
                } finally {
                    if (entered) {
                        sched.endUnsafeCollectionMutation(map);
                    }
                }
            }
        }
        return RewindCollectionHooks.mapRemove(map, key, sourceFile, line);
    }

    public static boolean mapRemove(Map<?, ?> map, Object key, Object value, String sourceFile, int line) {
        if (isNonThreadSafeMap(map) && RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                boolean entered = sched.beginUnsafeCollectionMutation(map, "remove", fileLoc(sourceFile, line));
                try {
                    return RewindCollectionHooks.mapRemove(map, key, value, sourceFile, line);
                } finally {
                    if (entered) {
                        sched.endUnsafeCollectionMutation(map);
                    }
                }
            }
        }
        return RewindCollectionHooks.mapRemove(map, key, value, sourceFile, line);
    }

    public static <K, V> V mapReplace(Map<K, V> map, K key, V value, String sourceFile, int line) {
        if (isNonThreadSafeMap(map) && RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                boolean entered = sched.beginUnsafeCollectionMutation(map, "replace", fileLoc(sourceFile, line));
                try {
                    return RewindCollectionHooks.mapReplace(map, key, value, sourceFile, line);
                } finally {
                    if (entered) {
                        sched.endUnsafeCollectionMutation(map);
                    }
                }
            }
        }
        return RewindCollectionHooks.mapReplace(map, key, value, sourceFile, line);
    }

    public static <K, V> boolean mapReplace(
            Map<K, V> map, K key, V oldValue, V newValue, String sourceFile, int line) {
        if (isNonThreadSafeMap(map) && RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                boolean entered = sched.beginUnsafeCollectionMutation(map, "replace", fileLoc(sourceFile, line));
                try {
                    return RewindCollectionHooks.mapReplace(map, key, oldValue, newValue, sourceFile, line);
                } finally {
                    if (entered) {
                        sched.endUnsafeCollectionMutation(map);
                    }
                }
            }
        }
        return RewindCollectionHooks.mapReplace(map, key, oldValue, newValue, sourceFile, line);
    }

    public static <E> boolean unsafeCollectionAdd(
            Collection<E> col, E element, String sourceFile, int line) {
        if (isNonThreadSafeContainer(col) && RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                boolean entered = sched.beginUnsafeCollectionMutation(col, "add", fileLoc(sourceFile, line));
                try {
                    return col.add(element);
                } finally {
                    if (entered) {
                        sched.endUnsafeCollectionMutation(col);
                    }
                }
            }
        }
        return col.add(element);
    }

    public static <K, V> V unsafeMapMerge(
            Map<K, V> map,
            K key,
            V value,
            BiFunction<? super V, ? super V, ? extends V> remappingFunction,
            String sourceFile,
            int line) {
        if (isNonThreadSafeContainer(map) && RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                boolean entered = sched.beginUnsafeCollectionMutation(map, "merge", fileLoc(sourceFile, line));
                try {
                    return map.merge(key, value, remappingFunction);
                } finally {
                    if (entered) {
                        sched.endUnsafeCollectionMutation(map);
                    }
                }
            }
        }
        return map.merge(key, value, remappingFunction);
    }

    public static StringBuilder unsafeStringBuilderAppend(
            StringBuilder sb, CharSequence s, String sourceFile, int line) {
        if (isNonThreadSafeContainer(sb) && RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                boolean entered = sched.beginUnsafeCollectionMutation(sb, "append", fileLoc(sourceFile, line));
                try {
                    return sb.append(s);
                } finally {
                    if (entered) {
                        sched.endUnsafeCollectionMutation(sb);
                    }
                }
            }
        }
        return sb.append(s);
    }

    public static StringBuilder unsafeStringBuilderAppend(
            StringBuilder sb, char c, String sourceFile, int line) {
        if (isNonThreadSafeContainer(sb) && RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                boolean entered = sched.beginUnsafeCollectionMutation(sb, "append", fileLoc(sourceFile, line));
                try {
                    return sb.append(c);
                } finally {
                    if (entered) {
                        sched.endUnsafeCollectionMutation(sb);
                    }
                }
            }
        }
        return sb.append(c);
    }

    public static StringBuilder unsafeStringBuilderAppend(
            StringBuilder sb, Object obj, String sourceFile, int line) {
        if (isNonThreadSafeContainer(sb) && RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                boolean entered = sched.beginUnsafeCollectionMutation(sb, "append", fileLoc(sourceFile, line));
                try {
                    return sb.append(obj);
                } finally {
                    if (entered) {
                        sched.endUnsafeCollectionMutation(sb);
                    }
                }
            }
        }
        return sb.append(obj);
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
            Object key = e.getKey();
            int existingKeyId = peekIdentityHashCode(key);
            String keyPart;
            if (key == null) {
                keyPart = "\u0000";
            } else if (usesDefaultObjectHashCode(key.getClass())) {
                keyPart = existingKeyId != 0
                        ? ("I:" + padUnsignedHex(existingKeyId))
                        : ("U:" + key.getClass().getName());
            } else {
                keyPart = existingKeyId != 0
                        ? (canonicalSortKey(key) + "@" + padUnsignedHex(existingKeyId))
                        : canonicalSortKey(key);
            }
            return keyPart + "\u0001" + canonicalSortKey(e.getValue());
        }
        if (obj instanceof String || obj instanceof Number || obj instanceof Boolean
                || obj instanceof Character || obj instanceof Enum<?>) {
            return obj.getClass().getName() + ":" + obj;
        }
        if (obj instanceof Class<?>) {
            return "Class:" + ((Class<?>) obj).getName();
        }
        Class<?> cls = obj.getClass();
        String clsName = cls.getName();
        if (usesDefaultObjectHashCode(cls)) {
            int existingId = peekIdentityHashCode(obj);
            if (existingId != 0) {
                return clsName + "@I" + padUnsignedHex(existingId);
            }
            String str;
            try {
                str = String.valueOf(obj);
            } catch (Throwable t) {
                str = clsName + "@";
            }
            if (!str.startsWith(clsName + "@")) {
                return clsName + ":" + str;
            }
            return clsName + "@U";
        }
        String str;
        try {
            str = String.valueOf(obj);
        } catch (Throwable t) {
            str = clsName;
        }
        int detHash = objectHashCode(obj);
        return clsName + ":" + str + "#" + padUnsignedHex(detHash);
    }

    private static final Comparator<Object> CANONICAL_COMPARATOR =
            (a, b) -> canonicalSortKey(a).compareTo(canonicalSortKey(b));

    private static boolean isIdentityHashOrderedMap(Map<?, ?> map) {
        if (!isUnorderedMap(map)) {
            return false;
        }
        if (map instanceof IdentityHashMap) {
            return true;
        }
        if (map.size() <= 1) {
            return false;
        }
        if (map.getClass().getName().startsWith("java.util.ImmutableCollections$Map")) {
            return true;
        }
        for (Object k : map.keySet()) {
            if (k != null && usesDefaultObjectHashCode(k.getClass())) {
                return true;
            }
        }
        return false;
    }

    private static boolean isIdentityHashOrderedCollection(Collection<?> col) {
        if (!isUnorderedCollection(col)) {
            return false;
        }
        if (col.size() <= 1) {
            return false;
        }
        String name = col.getClass().getName();
        if (name.startsWith("java.util.IdentityHashMap$")
                || name.startsWith("java.util.ImmutableCollections$")) {
            return true;
        }
        for (Object e : col) {
            Object k = (e instanceof Map.Entry<?, ?>) ? ((Map.Entry<?, ?>) e).getKey() : e;
            if (k != null && usesDefaultObjectHashCode(k.getClass())) {
                return true;
            }
        }
        return false;
    }

    static <T> List<T> canonicalOrderedList(Collection<T> src) {
        ArrayList<T> list = new ArrayList<>(src);
        if (list.size() > 1) {
            list.sort(CANONICAL_COMPARATOR);
        }
        return list;
    }

    static <K, V> List<V> canonicalOrderedMapValues(Map<K, V> map) {
        List<Map.Entry<K, V>> entries = canonicalOrderedList(map.entrySet());
        ArrayList<V> values = new ArrayList<>(entries.size());
        for (int i = 0; i < entries.size(); i++) {
            values.add(entries.get(i).getValue());
        }
        return values;
    }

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

    private static final class CanonicalSetView<E> extends AbstractSet<E> {
        private final Set<E> backing;

        CanonicalSetView(Set<E> backing) {
            this.backing = backing;
        }

        @Override
        public Iterator<E> iterator() {
            if (!RewindScheduler.isActive() || backing.size() <= 1) {
                return backing.iterator();
            }
            return new ShuffledRemovingIterator<>(canonicalOrderedList(backing), backing);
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
            if (!RewindScheduler.isActive() || backing.size() <= 1) {
                return backing.toArray();
            }
            return canonicalOrderedList(backing).toArray();
        }

        @Override
        public <T> T[] toArray(T[] a) {
            if (!RewindScheduler.isActive() || backing.size() <= 1) {
                return backing.toArray(a);
            }
            return canonicalOrderedList(backing).toArray(a);
        }

        @Override
        public Stream<E> stream() {
            if (!RewindScheduler.isActive() || backing.size() <= 1) {
                return backing.stream();
            }
            return canonicalOrderedList(backing).stream();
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

    private static final class CanonicalMapValuesView<K, V> extends AbstractCollection<V> {
        private final Map<K, V> map;
        private final Collection<V> backing;

        CanonicalMapValuesView(Map<K, V> map, Collection<V> backing) {
            this.map = map;
            this.backing = backing;
        }

        @Override
        public Iterator<V> iterator() {
            if (!RewindScheduler.isActive() || map.size() <= 1) {
                return backing.iterator();
            }
            return new ShuffledRemovingIterator<>(canonicalOrderedMapValues(map), backing);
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
        public boolean add(V e) {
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
        public boolean addAll(Collection<? extends V> c) {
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
            if (!RewindScheduler.isActive() || map.size() <= 1) {
                return backing.toArray();
            }
            return canonicalOrderedMapValues(map).toArray();
        }

        @Override
        public <T> T[] toArray(T[] a) {
            if (!RewindScheduler.isActive() || map.size() <= 1) {
                return backing.toArray(a);
            }
            return canonicalOrderedMapValues(map).toArray(a);
        }

        @Override
        public Stream<V> stream() {
            if (!RewindScheduler.isActive() || map.size() <= 1) {
                return backing.stream();
            }
            return canonicalOrderedMapValues(map).stream();
        }
    }

    static <K, V> Set<Map.Entry<K, V>> wrapMapEntrySetIfShuffle(
            Map<K, V> map, Set<Map.Entry<K, V>> set) {
        if (RewindScheduler.isCollectionShuffleActive() && isUnorderedMap(map)) {
            return new ShuffledSetView<>(set, map.getClass().getSimpleName() + ".entrySet");
        }
        if (RewindScheduler.isActive() && isIdentityHashOrderedMap(map)) {
            return new CanonicalSetView<>(set);
        }
        return set;
    }

    static <K, V> Set<K> wrapMapKeySetIfShuffle(Map<K, V> map, Set<K> set) {
        if (RewindScheduler.isCollectionShuffleActive() && isUnorderedMap(map)) {
            return new ShuffledSetView<>(set, map.getClass().getSimpleName() + ".keySet");
        }
        if (RewindScheduler.isActive() && isIdentityHashOrderedMap(map)) {
            return new CanonicalSetView<>(set);
        }
        return set;
    }

    static <K, V> Collection<V> wrapMapValuesIfShuffle(Map<K, V> map, Collection<V> values) {
        if (RewindScheduler.isCollectionShuffleActive() && isUnorderedMap(map)) {
            return new ShuffledCollectionView<>(values, map.getClass().getSimpleName() + ".values");
        }
        if (RewindScheduler.isActive() && isIdentityHashOrderedMap(map)) {
            return new CanonicalMapValuesView<>(map, values);
        }
        return values;
    }

    static <K, V> void runMapForEachBody(Map<K, V> map, BiConsumer<? super K, ? super V> action) {
        Objects.requireNonNull(action);
        if (RewindScheduler.isCollectionShuffleActive() && isUnorderedMap(map)) {
            List<Map.Entry<K, V>> entries = canonicalShuffledList(
                    map.entrySet(), map.getClass().getSimpleName() + ".forEach");
            for (int i = 0; i < entries.size(); i++) {
                Map.Entry<K, V> e = entries.get(i);
                action.accept(e.getKey(), e.getValue());
            }
            return;
        }
        if (RewindScheduler.isActive() && isIdentityHashOrderedMap(map)) {
            List<Map.Entry<K, V>> entries = canonicalOrderedList(map.entrySet());
            for (int i = 0; i < entries.size(); i++) {
                Map.Entry<K, V> e = entries.get(i);
                action.accept(e.getKey(), e.getValue());
            }
            return;
        }
        map.forEach(action);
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

    @SuppressWarnings("unchecked")
    public static <T> Iterator<T> iterableIterator(Iterable<T> iterable) {
        if (RewindScheduler.isCollectionShuffleActive()
                && iterable instanceof Collection<?>
                && isUnorderedCollection((Collection<?>) iterable)) {
            Collection<T> col = (Collection<T>) iterable;
            return new ShuffledRemovingIterator<>(
                    canonicalShuffledList(col, col.getClass().getSimpleName() + ".iterator"), col);
        }
        if (RewindScheduler.isActive()
                && iterable instanceof Collection<?>
                && isIdentityHashOrderedCollection((Collection<?>) iterable)) {
            Collection<T> col = (Collection<T>) iterable;
            return new ShuffledRemovingIterator<>(canonicalOrderedList(col), col);
        }
        return iterable.iterator();
    }

    public static <T> Object[] collectionToArray(Collection<T> col) {
        if (RewindScheduler.isCollectionShuffleActive() && isUnorderedCollection(col)) {
            return canonicalShuffledList(col, col.getClass().getSimpleName() + ".toArray").toArray();
        }
        if (RewindScheduler.isActive() && isIdentityHashOrderedCollection(col)) {
            return canonicalOrderedList(col).toArray();
        }
        return col.toArray();
    }

    public static <T> T[] collectionToArray(Collection<?> col, T[] a) {
        if (RewindScheduler.isCollectionShuffleActive() && isUnorderedCollection(col)) {
            return canonicalShuffledList(col, col.getClass().getSimpleName() + ".toArray").toArray(a);
        }
        if (RewindScheduler.isActive() && isIdentityHashOrderedCollection(col)) {
            return canonicalOrderedList(col).toArray(a);
        }
        return col.toArray(a);
    }

    public static <T> Stream<T> collectionStream(Collection<T> col) {
        if (RewindScheduler.isCollectionShuffleActive() && isUnorderedCollection(col)) {
            return canonicalShuffledList(col, col.getClass().getSimpleName() + ".stream").stream();
        }
        if (RewindScheduler.isActive() && isIdentityHashOrderedCollection(col)) {
            return canonicalOrderedList(col).stream();
        }
        return col.stream();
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
        return wrapParallelStream(
                iface, iface, sequentialDelegate, Collections.<StageOp>emptyList(), true);
    }

    @SuppressWarnings("unchecked")
    private static <S> S wrapParallelStream(
            Class<S> iface,
            Class<?> sourceIface,
            Object sourceDelegate,
            List<StageOp> ops,
            boolean splittable) {
        return (S) Proxy.newProxyInstance(
                iface.getClassLoader(),
                new Class<?>[] { iface },
                new ParallelStreamHandler(iface, sourceIface, sourceDelegate, ops, splittable));
    }

    private static final class StageOp {
        final Method method;
        final Object[] args;

        StageOp(Method method, Object[] args) {
            this.method = method;
            this.args = args;
        }
    }

    private static final class UnsafeContainerSnapshot {
        final Object container;
        final int beforeSize;
        final Object[] beforeValues;

        UnsafeContainerSnapshot(Object container, int beforeSize, Object[] beforeValues) {
            this.container = container;
            this.beforeSize = beforeSize;
            this.beforeValues = beforeValues;
        }
    }

    private static boolean isStatelessStreamOp(String name) {
        return "filter".equals(name)
                || "map".equals(name)
                || "mapToInt".equals(name)
                || "mapToLong".equals(name)
                || "mapToDouble".equals(name)
                || "mapToObj".equals(name)
                || "flatMap".equals(name)
                || "flatMapToInt".equals(name)
                || "flatMapToLong".equals(name)
                || "flatMapToDouble".equals(name)
                || "peek".equals(name)
                || "boxed".equals(name)
                || "asLongStream".equals(name)
                || "asDoubleStream".equals(name)
                || "unordered".equals(name);
    }

    private static boolean isParallelTerminalOp(String name, int paramCount) {
        return ("forEach".equals(name) && paramCount == 1)
                || ("forEachOrdered".equals(name) && paramCount == 1)
                || ("count".equals(name) && paramCount == 0)
                || ("sum".equals(name) && paramCount == 0)
                || ("toArray".equals(name) && (paramCount == 0 || paramCount == 1))
                || ("collect".equals(name) && (paramCount == 1 || paramCount == 3))
                || ("reduce".equals(name) && (paramCount == 1 || paramCount == 2 || paramCount == 3))
                || ("anyMatch".equals(name) && paramCount == 1)
                || ("allMatch".equals(name) && paramCount == 1)
                || ("noneMatch".equals(name) && paramCount == 1)
                || ("findFirst".equals(name) && paramCount == 0)
                || ("findAny".equals(name) && paramCount == 0)
                || ("min".equals(name) && (paramCount == 0 || paramCount == 1))
                || ("max".equals(name) && (paramCount == 0 || paramCount == 1))
                || ("summaryStatistics".equals(name) && paramCount == 0)
                || ("average".equals(name) && paramCount == 0);
    }

    private static Class<?> streamInterfaceOf(Class<?> cls) {
        if (cls == Stream.class) return Stream.class;
        if (cls == IntStream.class) return IntStream.class;
        if (cls == LongStream.class) return LongStream.class;
        if (cls == DoubleStream.class) return DoubleStream.class;
        return null;
    }

    private static Class<?> streamInterfaceOfResult(Object result) {
        if (result instanceof Stream) return Stream.class;
        if (result instanceof IntStream) return IntStream.class;
        if (result instanceof LongStream) return LongStream.class;
        if (result instanceof DoubleStream) return DoubleStream.class;
        return null;
    }

    private static Object invokeMethod(Method method, Object target, Object[] args) throws Throwable {
        try {
            return method.invoke(target, args);
        } catch (InvocationTargetException ite) {
            throw ite.getCause();
        }
    }

    private static Object applyOps(Object stream, List<StageOp> ops) throws Throwable {
        Object cur = stream;
        for (int i = 0; i < ops.size(); i++) {
            StageOp op = ops.get(i);
            cur = invokeMethod(op.method, cur, op.args);
        }
        return cur;
    }

    private static Object sliceStream(Class<?> sourceIface, Object arr, int start, int end) {
        if (sourceIface == Stream.class) {
            return Arrays.stream((Object[]) arr, start, end);
        }
        if (sourceIface == IntStream.class) {
            return Arrays.stream((int[]) arr, start, end);
        }
        if (sourceIface == LongStream.class) {
            return Arrays.stream((long[]) arr, start, end);
        }
        return Arrays.stream((double[]) arr, start, end);
    }

    private static void addUniqueIdentity(List<Object> list, Object item) {
        for (int i = 0; i < list.size(); i++) {
            if (list.get(i) == item) {
                return;
            }
        }
        list.add(item);
    }

    private static void collectUnsafeContainersFromArg(Object arg, List<Object> out) {
        if (arg == null
                || arg instanceof Class<?>
                || arg instanceof String
                || arg instanceof Number
                || arg instanceof Boolean
                || arg instanceof Character
                || arg instanceof Enum<?>) {
            return;
        }
        if (isNonThreadSafeContainer(arg)) {
            addUniqueIdentity(out, arg);
            return;
        }
        for (Class<?> cls = arg.getClass(); cls != null && cls != Object.class; cls = cls.getSuperclass()) {
            String clsName = cls.getName();
            if (clsName.startsWith("java.")
                    || clsName.startsWith("javax.")
                    || clsName.startsWith("sun.")
                    || clsName.startsWith("jdk.")) {
                break;
            }
            Field[] fields;
            try {
                fields = cls.getDeclaredFields();
            } catch (Throwable ignored) {
                break;
            }
            for (int i = 0; i < fields.length; i++) {
                Field f = fields[i];
                if (Modifier.isStatic(f.getModifiers())) {
                    continue;
                }
                try {
                    f.setAccessible(true);
                    Object val = f.get(arg);
                    if (isNonThreadSafeContainer(val)) {
                        addUniqueIdentity(out, val);
                    }
                } catch (Throwable ignored) {
                }
            }
        }
    }

    private static List<Object> extractCapturedUnsafeContainers(
            List<StageOp> ops, Object[] terminalArgs) {
        List<Object> out = new ArrayList<>();
        if (ops != null) {
            for (int i = 0; i < ops.size(); i++) {
                Object[] stageArgs = ops.get(i).args;
                if (stageArgs != null) {
                    for (int j = 0; j < stageArgs.length; j++) {
                        collectUnsafeContainersFromArg(stageArgs[j], out);
                    }
                }
            }
        }
        if (terminalArgs != null) {
            for (int i = 0; i < terminalArgs.length; i++) {
                collectUnsafeContainersFromArg(terminalArgs[i], out);
            }
        }
        return out;
    }

    private static int containerSize(Object c) {
        if (c instanceof Collection<?>) {
            return ((Collection<?>) c).size();
        }
        if (c instanceof Map<?, ?>) {
            return ((Map<?, ?>) c).size();
        }
        if (c instanceof StringBuilder) {
            return ((StringBuilder) c).length();
        }
        return -1;
    }

    private static List<UnsafeContainerSnapshot> snapshotUnsafeContainers(List<Object> containers) {
        if (containers == null || containers.isEmpty()) {
            return Collections.emptyList();
        }
        List<UnsafeContainerSnapshot> snaps = new ArrayList<>(containers.size());
        for (int i = 0; i < containers.size(); i++) {
            Object c = containers.get(i);
            int size = containerSize(c);
            Object[] vals = null;
            if (c instanceof Map<?, ?> && size > 0 && size <= 64) {
                try {
                    vals = ((Map<?, ?>) c).values().toArray();
                } catch (Throwable ignored) {
                    vals = null;
                }
            }
            snaps.add(new UnsafeContainerSnapshot(c, size, vals));
        }
        return snaps;
    }

    private static void checkUnsafeContainerMutations(
            List<UnsafeContainerSnapshot> snaps, RewindScheduler sched, String op, long beforeEpoch) {
        if (sched == null || snaps.isEmpty()) {
            return;
        }
        for (int i = 0; i < snaps.size(); i++) {
            UnsafeContainerSnapshot s = snaps.get(i);
            Object c = s.container;
            boolean mutated = false;
            try {
                int afterSize = containerSize(c);
                if (afterSize != s.beforeSize) {
                    mutated = true;
                } else if (c instanceof Map<?, ?> && s.beforeValues != null && afterSize <= 64) {
                    Object[] afterVals = ((Map<?, ?>) c).values().toArray();
                    if (!Arrays.equals(s.beforeValues, afterVals)) {
                        mutated = true;
                    }
                }
            } catch (ConcurrentModificationException cme) {
                mutated = true;
            } catch (Throwable ignored) {
                mutated = true;
            }
            if (mutated) {
                sched.recordParallelStreamUnsafeMutation(c, op, "", beforeEpoch);
            }
        }
    }

    private static List<Object> invokeParallelChunks(List<Callable<Object>> tasks) {
        List<Future<Object>> futures = forkJoinCommonPool().invokeAll(tasks);
        List<Object> results = new ArrayList<>(futures.size());
        for (int i = 0; i < futures.size(); i++) {
            try {
                results.add(futures.get(i).get());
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
        return results;
    }

    private static final class ParallelStreamHandler implements InvocationHandler {
        private final Class<?> iface;
        private final Class<?> sourceIface;
        private final Object sourceDelegate;
        private final List<StageOp> ops;
        private final boolean splittable;

        ParallelStreamHandler(
                Class<?> iface,
                Class<?> sourceIface,
                Object sourceDelegate,
                List<StageOp> ops,
                boolean splittable) {
            this.iface = iface;
            this.sourceIface = sourceIface;
            this.sourceDelegate = sourceDelegate;
            this.ops = ops;
            this.splittable = splittable;
        }

        private Object materializeSequential() throws Throwable {
            return applyOps(sourceDelegate, ops);
        }

        @SuppressWarnings("unchecked")
        private static Object runChunkTerminal(
                Method method,
                Class<?> iface,
                String name,
                int paramCount,
                Object[] args,
                Object appliedChunk)
                throws Throwable {
            if ("forEach".equals(name) && paramCount == 1) {
                invokeMethod(method, appliedChunk, args);
                return null;
            }
            if ("forEachOrdered".equals(name) && paramCount == 1) {
                if (iface == Stream.class) return ((Stream<Object>) appliedChunk).toArray();
                if (iface == IntStream.class) return ((IntStream) appliedChunk).toArray();
                if (iface == LongStream.class) return ((LongStream) appliedChunk).toArray();
                return ((DoubleStream) appliedChunk).toArray();
            }
            if ("toArray".equals(name) && paramCount == 1 && iface == Stream.class) {
                return ((Stream<Object>) appliedChunk).toArray();
            }
            if ("collect".equals(name) && paramCount == 1 && iface == Stream.class) {
                Collector<Object, Object, Object> collector =
                        (Collector<Object, Object, Object>) args[0];
                Object acc = collector.supplier().get();
                BiConsumer<Object, Object> accFn = collector.accumulator();
                ((Stream<Object>) appliedChunk).forEach(e -> accFn.accept(acc, e));
                return acc;
            }
            if ("collect".equals(name) && paramCount == 3) {
                Supplier<Object> supplier = (Supplier<Object>) args[0];
                Object acc = supplier.get();
                if (iface == Stream.class) {
                    BiConsumer<Object, Object> accFn = (BiConsumer<Object, Object>) args[1];
                    ((Stream<Object>) appliedChunk).forEach(e -> accFn.accept(acc, e));
                } else if (iface == IntStream.class) {
                    ObjIntConsumer<Object> accFn = (ObjIntConsumer<Object>) args[1];
                    ((IntStream) appliedChunk).forEach(e -> accFn.accept(acc, e));
                } else if (iface == LongStream.class) {
                    ObjLongConsumer<Object> accFn = (ObjLongConsumer<Object>) args[1];
                    ((LongStream) appliedChunk).forEach(e -> accFn.accept(acc, e));
                } else {
                    ObjDoubleConsumer<Object> accFn = (ObjDoubleConsumer<Object>) args[1];
                    ((DoubleStream) appliedChunk).forEach(e -> accFn.accept(acc, e));
                }
                return acc;
            }
            if ("reduce".equals(name) && paramCount == 2) {
                if (iface == Stream.class) {
                    return ((Stream<Object>) appliedChunk).reduce((BinaryOperator<Object>) args[1]);
                }
                if (iface == IntStream.class) {
                    return ((IntStream) appliedChunk).reduce((IntBinaryOperator) args[1]);
                }
                if (iface == LongStream.class) {
                    return ((LongStream) appliedChunk).reduce((LongBinaryOperator) args[1]);
                }
                return ((DoubleStream) appliedChunk).reduce((DoubleBinaryOperator) args[1]);
            }
            if ("reduce".equals(name) && paramCount == 3 && iface == Stream.class) {
                return ((Stream<Object>) appliedChunk).reduce(
                        args[0],
                        (BiFunction<Object, Object, Object>) args[1],
                        (BinaryOperator<Object>) args[2]);
            }
            if ("average".equals(name) && paramCount == 0) {
                if (iface == IntStream.class) return ((IntStream) appliedChunk).summaryStatistics();
                if (iface == LongStream.class) return ((LongStream) appliedChunk).summaryStatistics();
                return ((DoubleStream) appliedChunk).summaryStatistics();
            }
            return invokeMethod(method, appliedChunk, args);
        }

        @SuppressWarnings("unchecked")
        private static Object combineChunkResults(
                Class<?> iface,
                String name,
                int paramCount,
                Object[] args,
                List<Object> results) {
            if ("forEach".equals(name)) {
                return null;
            }
            if ("forEachOrdered".equals(name)) {
                if (iface == Stream.class) {
                    Consumer<Object> action = (Consumer<Object>) args[0];
                    for (int i = 0; i < results.size(); i++) {
                        Object[] chunk = (Object[]) results.get(i);
                        for (int j = 0; j < chunk.length; j++) {
                            action.accept(chunk[j]);
                        }
                    }
                } else if (iface == IntStream.class) {
                    IntConsumer action = (IntConsumer) args[0];
                    for (int i = 0; i < results.size(); i++) {
                        int[] chunk = (int[]) results.get(i);
                        for (int j = 0; j < chunk.length; j++) {
                            action.accept(chunk[j]);
                        }
                    }
                } else if (iface == LongStream.class) {
                    LongConsumer action = (LongConsumer) args[0];
                    for (int i = 0; i < results.size(); i++) {
                        long[] chunk = (long[]) results.get(i);
                        for (int j = 0; j < chunk.length; j++) {
                            action.accept(chunk[j]);
                        }
                    }
                } else {
                    DoubleConsumer action = (DoubleConsumer) args[0];
                    for (int i = 0; i < results.size(); i++) {
                        double[] chunk = (double[]) results.get(i);
                        for (int j = 0; j < chunk.length; j++) {
                            action.accept(chunk[j]);
                        }
                    }
                }
                return null;
            }
            if ("count".equals(name)) {
                long total = 0L;
                for (int i = 0; i < results.size(); i++) {
                    total += ((Long) results.get(i)).longValue();
                }
                return Long.valueOf(total);
            }
            if ("sum".equals(name)) {
                if (iface == IntStream.class) {
                    int total = 0;
                    for (int i = 0; i < results.size(); i++) {
                        total += ((Integer) results.get(i)).intValue();
                    }
                    return Integer.valueOf(total);
                }
                if (iface == LongStream.class) {
                    long total = 0L;
                    for (int i = 0; i < results.size(); i++) {
                        total += ((Long) results.get(i)).longValue();
                    }
                    return Long.valueOf(total);
                }
                double total = 0.0d;
                for (int i = 0; i < results.size(); i++) {
                    total += ((Double) results.get(i)).doubleValue();
                }
                return Double.valueOf(total);
            }
            if ("toArray".equals(name)) {
                if (iface == Stream.class) {
                    int total = 0;
                    for (int i = 0; i < results.size(); i++) {
                        total += ((Object[]) results.get(i)).length;
                    }
                    Object[] out = paramCount == 1
                            ? ((IntFunction<Object[]>) args[0]).apply(total)
                            : new Object[total];
                    int pos = 0;
                    for (int i = 0; i < results.size(); i++) {
                        Object[] chunk = (Object[]) results.get(i);
                        System.arraycopy(chunk, 0, out, pos, chunk.length);
                        pos += chunk.length;
                    }
                    return out;
                }
                if (iface == IntStream.class) {
                    int total = 0;
                    for (int i = 0; i < results.size(); i++) {
                        total += ((int[]) results.get(i)).length;
                    }
                    int[] out = new int[total];
                    int pos = 0;
                    for (int i = 0; i < results.size(); i++) {
                        int[] chunk = (int[]) results.get(i);
                        System.arraycopy(chunk, 0, out, pos, chunk.length);
                        pos += chunk.length;
                    }
                    return out;
                }
                if (iface == LongStream.class) {
                    int total = 0;
                    for (int i = 0; i < results.size(); i++) {
                        total += ((long[]) results.get(i)).length;
                    }
                    long[] out = new long[total];
                    int pos = 0;
                    for (int i = 0; i < results.size(); i++) {
                        long[] chunk = (long[]) results.get(i);
                        System.arraycopy(chunk, 0, out, pos, chunk.length);
                        pos += chunk.length;
                    }
                    return out;
                }
                int total = 0;
                for (int i = 0; i < results.size(); i++) {
                    total += ((double[]) results.get(i)).length;
                }
                double[] out = new double[total];
                int pos = 0;
                for (int i = 0; i < results.size(); i++) {
                    double[] chunk = (double[]) results.get(i);
                    System.arraycopy(chunk, 0, out, pos, chunk.length);
                    pos += chunk.length;
                }
                return out;
            }
            if ("collect".equals(name)) {
                if (paramCount == 1) {
                    Collector<Object, Object, Object> collector =
                            (Collector<Object, Object, Object>) args[0];
                    BinaryOperator<Object> combiner = collector.combiner();
                    Object acc = results.get(0);
                    for (int i = 1; i < results.size(); i++) {
                        acc = combiner.apply(acc, results.get(i));
                    }
                    return collector.finisher().apply(acc);
                }
                BiConsumer<Object, Object> combiner = (BiConsumer<Object, Object>) args[2];
                Object acc = results.get(0);
                for (int i = 1; i < results.size(); i++) {
                    combiner.accept(acc, results.get(i));
                }
                return acc;
            }
            if ("reduce".equals(name)) {
                if (paramCount == 1) {
                    if (iface == Stream.class) {
                        BinaryOperator<Object> op = (BinaryOperator<Object>) args[0];
                        boolean has = false;
                        Object acc = null;
                        for (int i = 0; i < results.size(); i++) {
                            Optional<Object> opt = (Optional<Object>) results.get(i);
                            if (opt.isPresent()) {
                                acc = has ? op.apply(acc, opt.get()) : opt.get();
                                has = true;
                            }
                        }
                        return has ? Optional.of(acc) : Optional.empty();
                    }
                    if (iface == IntStream.class) {
                        IntBinaryOperator op = (IntBinaryOperator) args[0];
                        boolean has = false;
                        int acc = 0;
                        for (int i = 0; i < results.size(); i++) {
                            OptionalInt opt = (OptionalInt) results.get(i);
                            if (opt.isPresent()) {
                                acc = has ? op.applyAsInt(acc, opt.getAsInt()) : opt.getAsInt();
                                has = true;
                            }
                        }
                        return has ? OptionalInt.of(acc) : OptionalInt.empty();
                    }
                    if (iface == LongStream.class) {
                        LongBinaryOperator op = (LongBinaryOperator) args[0];
                        boolean has = false;
                        long acc = 0L;
                        for (int i = 0; i < results.size(); i++) {
                            OptionalLong opt = (OptionalLong) results.get(i);
                            if (opt.isPresent()) {
                                acc = has ? op.applyAsLong(acc, opt.getAsLong()) : opt.getAsLong();
                                has = true;
                            }
                        }
                        return has ? OptionalLong.of(acc) : OptionalLong.empty();
                    }
                    DoubleBinaryOperator op = (DoubleBinaryOperator) args[0];
                    boolean has = false;
                    double acc = 0.0d;
                    for (int i = 0; i < results.size(); i++) {
                        OptionalDouble opt = (OptionalDouble) results.get(i);
                        if (opt.isPresent()) {
                            acc = has ? op.applyAsDouble(acc, opt.getAsDouble()) : opt.getAsDouble();
                            has = true;
                        }
                    }
                    return has ? OptionalDouble.of(acc) : OptionalDouble.empty();
                }
                if (paramCount == 2) {
                    if (iface == Stream.class) {
                        Object acc = args[0];
                        BinaryOperator<Object> op = (BinaryOperator<Object>) args[1];
                        for (int i = 0; i < results.size(); i++) {
                            Optional<Object> opt = (Optional<Object>) results.get(i);
                            if (opt.isPresent()) {
                                acc = op.apply(acc, opt.get());
                            }
                        }
                        return acc;
                    }
                    if (iface == IntStream.class) {
                        int acc = ((Integer) args[0]).intValue();
                        IntBinaryOperator op = (IntBinaryOperator) args[1];
                        for (int i = 0; i < results.size(); i++) {
                            OptionalInt opt = (OptionalInt) results.get(i);
                            if (opt.isPresent()) {
                                acc = op.applyAsInt(acc, opt.getAsInt());
                            }
                        }
                        return Integer.valueOf(acc);
                    }
                    if (iface == LongStream.class) {
                        long acc = ((Long) args[0]).longValue();
                        LongBinaryOperator op = (LongBinaryOperator) args[1];
                        for (int i = 0; i < results.size(); i++) {
                            OptionalLong opt = (OptionalLong) results.get(i);
                            if (opt.isPresent()) {
                                acc = op.applyAsLong(acc, opt.getAsLong());
                            }
                        }
                        return Long.valueOf(acc);
                    }
                    double acc = ((Double) args[0]).doubleValue();
                    DoubleBinaryOperator op = (DoubleBinaryOperator) args[1];
                    for (int i = 0; i < results.size(); i++) {
                        OptionalDouble opt = (OptionalDouble) results.get(i);
                        if (opt.isPresent()) {
                            acc = op.applyAsDouble(acc, opt.getAsDouble());
                        }
                    }
                    return Double.valueOf(acc);
                }
                BinaryOperator<Object> combiner = (BinaryOperator<Object>) args[2];
                Object acc = results.get(0);
                for (int i = 1; i < results.size(); i++) {
                    acc = combiner.apply(acc, results.get(i));
                }
                return acc;
            }
            if ("anyMatch".equals(name)) {
                for (int i = 0; i < results.size(); i++) {
                    if (Boolean.TRUE.equals(results.get(i))) {
                        return Boolean.TRUE;
                    }
                }
                return Boolean.FALSE;
            }
            if ("allMatch".equals(name) || "noneMatch".equals(name)) {
                for (int i = 0; i < results.size(); i++) {
                    if (!Boolean.TRUE.equals(results.get(i))) {
                        return Boolean.FALSE;
                    }
                }
                return Boolean.TRUE;
            }
            if ("findFirst".equals(name) || "findAny".equals(name)) {
                if (iface == Stream.class) {
                    for (int i = 0; i < results.size(); i++) {
                        Optional<Object> opt = (Optional<Object>) results.get(i);
                        if (opt.isPresent()) {
                            return opt;
                        }
                    }
                    return Optional.empty();
                }
                if (iface == IntStream.class) {
                    for (int i = 0; i < results.size(); i++) {
                        OptionalInt opt = (OptionalInt) results.get(i);
                        if (opt.isPresent()) {
                            return opt;
                        }
                    }
                    return OptionalInt.empty();
                }
                if (iface == LongStream.class) {
                    for (int i = 0; i < results.size(); i++) {
                        OptionalLong opt = (OptionalLong) results.get(i);
                        if (opt.isPresent()) {
                            return opt;
                        }
                    }
                    return OptionalLong.empty();
                }
                for (int i = 0; i < results.size(); i++) {
                    OptionalDouble opt = (OptionalDouble) results.get(i);
                    if (opt.isPresent()) {
                        return opt;
                    }
                }
                return OptionalDouble.empty();
            }
            if ("min".equals(name) || "max".equals(name)) {
                boolean isMin = "min".equals(name);
                if (iface == Stream.class) {
                    Comparator<Object> comp = (Comparator<Object>) args[0];
                    boolean has = false;
                    Object best = null;
                    for (int i = 0; i < results.size(); i++) {
                        Optional<Object> opt = (Optional<Object>) results.get(i);
                        if (opt.isPresent()) {
                            Object cur = opt.get();
                            if (!has || (isMin ? comp.compare(best, cur) > 0 : comp.compare(best, cur) < 0)) {
                                best = cur;
                                has = true;
                            }
                        }
                    }
                    return has ? Optional.of(best) : Optional.empty();
                }
                if (iface == IntStream.class) {
                    boolean has = false;
                    int best = 0;
                    for (int i = 0; i < results.size(); i++) {
                        OptionalInt opt = (OptionalInt) results.get(i);
                        if (opt.isPresent()) {
                            int cur = opt.getAsInt();
                            best = has ? (isMin ? Math.min(best, cur) : Math.max(best, cur)) : cur;
                            has = true;
                        }
                    }
                    return has ? OptionalInt.of(best) : OptionalInt.empty();
                }
                if (iface == LongStream.class) {
                    boolean has = false;
                    long best = 0L;
                    for (int i = 0; i < results.size(); i++) {
                        OptionalLong opt = (OptionalLong) results.get(i);
                        if (opt.isPresent()) {
                            long cur = opt.getAsLong();
                            best = has ? (isMin ? Math.min(best, cur) : Math.max(best, cur)) : cur;
                            has = true;
                        }
                    }
                    return has ? OptionalLong.of(best) : OptionalLong.empty();
                }
                boolean has = false;
                double best = 0.0d;
                for (int i = 0; i < results.size(); i++) {
                    OptionalDouble opt = (OptionalDouble) results.get(i);
                    if (opt.isPresent()) {
                        double cur = opt.getAsDouble();
                        best = has ? (isMin ? Math.min(best, cur) : Math.max(best, cur)) : cur;
                        has = true;
                    }
                }
                return has ? OptionalDouble.of(best) : OptionalDouble.empty();
            }
            boolean isAvg = "average".equals(name);
            if (iface == IntStream.class) {
                IntSummaryStatistics acc = (IntSummaryStatistics) results.get(0);
                for (int i = 1; i < results.size(); i++) {
                    acc.combine((IntSummaryStatistics) results.get(i));
                }
                if (isAvg) {
                    return acc.getCount() > 0
                            ? OptionalDouble.of(acc.getAverage())
                            : OptionalDouble.empty();
                }
                return acc;
            }
            if (iface == LongStream.class) {
                LongSummaryStatistics acc = (LongSummaryStatistics) results.get(0);
                for (int i = 1; i < results.size(); i++) {
                    acc.combine((LongSummaryStatistics) results.get(i));
                }
                if (isAvg) {
                    return acc.getCount() > 0
                            ? OptionalDouble.of(acc.getAverage())
                            : OptionalDouble.empty();
                }
                return acc;
            }
            DoubleSummaryStatistics acc = (DoubleSummaryStatistics) results.get(0);
            for (int i = 1; i < results.size(); i++) {
                acc.combine((DoubleSummaryStatistics) results.get(i));
            }
            if (isAvg) {
                return acc.getCount() > 0
                        ? OptionalDouble.of(acc.getAverage())
                        : OptionalDouble.empty();
            }
            return acc;
        }

        @SuppressWarnings("unchecked")
        private Object executeParallelTerminal(
                Method method, String name, int paramCount, Object[] args) throws Throwable {
            if ("forEach".equals(name)
                    || "forEachOrdered".equals(name)
                    || "anyMatch".equals(name)
                    || "allMatch".equals(name)
                    || "noneMatch".equals(name)
                    || ("toArray".equals(name) && paramCount == 1)
                    || ("min".equals(name) && paramCount == 1)
                    || ("max".equals(name) && paramCount == 1)
                    || ("reduce".equals(name) && paramCount == 1)) {
                Objects.requireNonNull(args[0]);
            } else if ("collect".equals(name)) {
                if (paramCount == 1) {
                    Objects.requireNonNull(args[0]);
                } else {
                    Objects.requireNonNull(args[0]);
                    Objects.requireNonNull(args[1]);
                    Objects.requireNonNull(args[2]);
                }
            } else if ("reduce".equals(name)) {
                if (paramCount == 2) {
                    Objects.requireNonNull(args[1]);
                } else if (paramCount == 3) {
                    Objects.requireNonNull(args[1]);
                    Objects.requireNonNull(args[2]);
                }
            }

            Object seqFromSpliterator;
            long est;
            if (sourceIface == Stream.class) {
                Spliterator<Object> sp = ((Stream<Object>) sourceDelegate).spliterator();
                est = sp.estimateSize();
                seqFromSpliterator = StreamSupport.stream(sp, false);
            } else if (sourceIface == IntStream.class) {
                Spliterator.OfInt sp = ((IntStream) sourceDelegate).spliterator();
                est = sp.estimateSize();
                seqFromSpliterator = StreamSupport.intStream(sp, false);
            } else if (sourceIface == LongStream.class) {
                Spliterator.OfLong sp = ((LongStream) sourceDelegate).spliterator();
                est = sp.estimateSize();
                seqFromSpliterator = StreamSupport.longStream(sp, false);
            } else {
                Spliterator.OfDouble sp = ((DoubleStream) sourceDelegate).spliterator();
                est = sp.estimateSize();
                seqFromSpliterator = StreamSupport.doubleStream(sp, false);
            }
            boolean bounded = est >= 0L && est < Long.MAX_VALUE && est <= 1_000_000L;
            if (!bounded) {
                Object applied = applyOps(seqFromSpliterator, ops);
                return invokeMethod(method, applied, args);
            }

            Object arr;
            int len;
            if (sourceIface == Stream.class) {
                Object[] a = ((Stream<Object>) seqFromSpliterator).toArray();
                arr = a;
                len = a.length;
            } else if (sourceIface == IntStream.class) {
                int[] a = ((IntStream) seqFromSpliterator).toArray();
                arr = a;
                len = a.length;
            } else if (sourceIface == LongStream.class) {
                long[] a = ((LongStream) seqFromSpliterator).toArray();
                arr = a;
                len = a.length;
            } else {
                double[] a = ((DoubleStream) seqFromSpliterator).toArray();
                arr = a;
                len = a.length;
            }
            if (len <= 1) {
                Object singleStream = sliceStream(sourceIface, arr, 0, len);
                Object applied = applyOps(singleStream, ops);
                return invokeMethod(method, applied, args);
            }

            final List<Object> capturedUnsafe = extractCapturedUnsafeContainers(
                    ops, "forEachOrdered".equals(name) ? null : args);
            int chunks = Math.min(Math.max(2, availableProcessors()), len);
            List<Callable<Object>> tasks = new ArrayList<>(chunks);
            int base = len / chunks;
            int rem = len % chunks;
            int pos = 0;
            for (int c = 0; c < chunks; c++) {
                final int start = pos;
                final int end = start + base + (c < rem ? 1 : 0);
                pos = end;
                tasks.add(() -> {
                    RewindScheduler sched = RewindScheduler.current();
                    long beforeEpoch = (sched != null && !capturedUnsafe.isEmpty())
                            ? sched.currentThreadHbEpoch()
                            : 0L;
                    List<UnsafeContainerSnapshot> snaps = snapshotUnsafeContainers(capturedUnsafe);
                    Object chunkStream = sliceStream(sourceIface, arr, start, end);
                    try {
                        Object appliedChunk = applyOps(chunkStream, ops);
                        Object chunkResult =
                                runChunkTerminal(method, iface, name, paramCount, args, appliedChunk);
                        checkUnsafeContainerMutations(snaps, sched, name, beforeEpoch);
                        return chunkResult;
                    } catch (Throwable t) {
                        if (t instanceof Exception) {
                            throw (Exception) t;
                        }
                        if (t instanceof Error) {
                            throw (Error) t;
                        }
                        throw new CompletionException(t);
                    }
                });
            }
            List<Object> results = invokeParallelChunks(tasks);
            return combineChunkResults(iface, name, paramCount, args, results);
        }

        @Override
        public Object invoke(Object proxy, Method method, Object[] args) throws Throwable {
            String name = method.getName();
            int paramCount = method.getParameterCount();
            if (method.getDeclaringClass() == Object.class) {
                if ("equals".equals(name) && paramCount == 1) {
                    return Boolean.valueOf(proxy == args[0]);
                }
                if ("hashCode".equals(name) && paramCount == 0) {
                    return Integer.valueOf(System.identityHashCode(proxy));
                }
                if ("toString".equals(name) && paramCount == 0) {
                    return sourceDelegate.toString();
                }
            }
            if ("isParallel".equals(name) && paramCount == 0) {
                return Boolean.TRUE;
            }
            if ("parallel".equals(name) && paramCount == 0) {
                return proxy;
            }
            if ("sequential".equals(name) && paramCount == 0) {
                return materializeSequential();
            }
            if (splittable && isStatelessStreamOp(name)) {
                Class<?> nextIface = streamInterfaceOf(method.getReturnType());
                if (nextIface == null && method.getReturnType() == BaseStream.class) {
                    nextIface = iface;
                }
                if (nextIface != null) {
                    List<StageOp> nextOps = new ArrayList<>(ops.size() + 1);
                    nextOps.addAll(ops);
                    nextOps.add(new StageOp(method, args != null ? args.clone() : null));
                    return wrapParallelStream(nextIface, sourceIface, sourceDelegate, nextOps, true);
                }
            }
            if (splittable
                    && RewindScheduler.isActive()
                    && CURRENT_FJ_EXECUTOR.get() == null
                    && isParallelTerminalOp(name, paramCount)) {
                return executeParallelTerminal(method, name, paramCount, args);
            }
            Object cur = materializeSequential();
            Object result = invokeMethod(method, cur, args);
            Class<?> nextIface = streamInterfaceOfResult(result);
            if (nextIface != null) {
                boolean nextSplittable = splittable && !"onClose".equals(name);
                return wrapParallelStream(
                        nextIface,
                        nextIface,
                        result,
                        Collections.<StageOp>emptyList(),
                        nextSplittable);
            }
            return result;
        }
    }
}
