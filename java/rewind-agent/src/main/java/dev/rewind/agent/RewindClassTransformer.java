package dev.rewind.agent;

import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassVisitor;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Handle;
import org.objectweb.asm.Label;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.Type;
import org.objectweb.asm.commons.AdviceAdapter;

import java.lang.instrument.ClassFileTransformer;
import java.security.ProtectionDomain;
import java.util.Set;

/**
 * ASM 9.8 bytecode transformer implementing section 4.3 instrumentation rules.
 */
public final class RewindClassTransformer implements ClassFileTransformer {
    private static final String HOOKS = "dev/rewind/rt/RewindHooks";
    private static final String REWIND_LOC = "dev/rewind/rt/RewindLoc";
    private static final String REWIND_THREAD = "dev/rewind/rt/RewindThread";
    private static final String REWIND_LOCK = "dev/rewind/rt/RewindReentrantLock";
    private static final String REWIND_RANDOM = "dev/rewind/rt/RewindRandom";
    private static final String REWIND_SEMAPHORE = "dev/rewind/rt/RewindSemaphore";
    private static final String REWIND_LATCH = "dev/rewind/rt/RewindCountDownLatch";
    private static final String REWIND_CYCLIC_BARRIER = "dev/rewind/rt/RewindCyclicBarrier";
    private static final String REWIND_TPE = "dev/rewind/rt/RewindThreadPoolExecutor";
    private static final String REWIND_STPE = "dev/rewind/rt/RewindScheduledThreadPoolExecutor";
    private static final String REWIND_FJP = "dev/rewind/rt/RewindForkJoinPool";
    private static final String REWIND_ABQ = "dev/rewind/rt/RewindArrayBlockingQueue";
    private static final String REWIND_LBQ = "dev/rewind/rt/RewindLinkedBlockingQueue";
    private static final String REWIND_LBD = "dev/rewind/rt/RewindLinkedBlockingDeque";
    private static final String REWIND_SQ = "dev/rewind/rt/RewindSynchronousQueue";
    private static final String REWIND_DELAY_QUEUE = "dev/rewind/rt/RewindDelayQueue";
    private static final String REWIND_PBQ = "dev/rewind/rt/RewindPriorityBlockingQueue";
    private static final String REWIND_TIMER = "dev/rewind/rt/RewindTimer";
    private static final String REWIND_RW_LOCK = "dev/rewind/rt/RewindReentrantReadWriteLock";
    private static final String REWIND_COMPLETABLE_FUTURE = "dev/rewind/rt/RewindCompletableFuture";
    private static final String REWIND_PHASER = "dev/rewind/rt/RewindPhaser";
    private static final String REWIND_FIS = "dev/rewind/rt/RewindFileInputStream";
    private static final String REWIND_FOS = "dev/rewind/rt/RewindFileOutputStream";
    private static final String REWIND_FR = "dev/rewind/rt/RewindFileReader";
    private static final String REWIND_FW = "dev/rewind/rt/RewindFileWriter";
    private static final String REWIND_RAF = "dev/rewind/rt/RewindRandomAccessFile";
    private static final String REWIND_SERVER_SOCKET = "dev/rewind/rt/RewindServerSocket";
    private static final String REWIND_STAMPED_LOCK = "dev/rewind/rt/RewindStampedLock";
    private static final String REWIND_EXCHANGER = "dev/rewind/rt/RewindExchanger";
    private static final String REWIND_PIPED_IS = "dev/rewind/rt/RewindPipedInputStream";
    private static final String REWIND_PIPED_OS = "dev/rewind/rt/RewindPipedOutputStream";

    private static final java.util.Map<String, String> TYPE_REWRITES = java.util.Map.ofEntries(
            java.util.Map.entry("java/lang/Thread", REWIND_THREAD),
            java.util.Map.entry("java/util/concurrent/locks/ReentrantLock", REWIND_LOCK),
            java.util.Map.entry("java/util/concurrent/locks/ReentrantReadWriteLock", REWIND_RW_LOCK),
            java.util.Map.entry("java/util/concurrent/Semaphore", REWIND_SEMAPHORE),
            java.util.Map.entry("java/util/concurrent/CountDownLatch", REWIND_LATCH),
            java.util.Map.entry("java/util/concurrent/CyclicBarrier", REWIND_CYCLIC_BARRIER),
            java.util.Map.entry("java/util/concurrent/Phaser", REWIND_PHASER),
            java.util.Map.entry("java/util/concurrent/ThreadPoolExecutor", REWIND_TPE),
            java.util.Map.entry("java/util/concurrent/ScheduledThreadPoolExecutor", REWIND_STPE),
            java.util.Map.entry("java/util/concurrent/ForkJoinPool", REWIND_FJP),
            java.util.Map.entry("java/util/concurrent/ArrayBlockingQueue", REWIND_ABQ),
            java.util.Map.entry("java/util/concurrent/LinkedBlockingQueue", REWIND_LBQ),
            java.util.Map.entry("java/util/concurrent/LinkedBlockingDeque", REWIND_LBD),
            java.util.Map.entry("java/util/concurrent/SynchronousQueue", REWIND_SQ),
            java.util.Map.entry("java/util/concurrent/DelayQueue", REWIND_DELAY_QUEUE),
            java.util.Map.entry("java/util/concurrent/PriorityBlockingQueue", REWIND_PBQ),
            java.util.Map.entry("java/util/Timer", REWIND_TIMER),
            java.util.Map.entry("java/util/concurrent/CompletableFuture", REWIND_COMPLETABLE_FUTURE),
            java.util.Map.entry("java/io/FileInputStream", REWIND_FIS),
            java.util.Map.entry("java/io/FileOutputStream", REWIND_FOS),
            java.util.Map.entry("java/io/FileReader", REWIND_FR),
            java.util.Map.entry("java/io/FileWriter", REWIND_FW),
            java.util.Map.entry("java/io/RandomAccessFile", REWIND_RAF),
            java.util.Map.entry("java/net/ServerSocket", REWIND_SERVER_SOCKET),
            java.util.Map.entry("java/util/concurrent/locks/StampedLock", REWIND_STAMPED_LOCK),
            java.util.Map.entry("java/util/concurrent/Exchanger", REWIND_EXCHANGER),
            java.util.Map.entry("java/io/PipedInputStream", REWIND_PIPED_IS),
            java.util.Map.entry("java/io/PipedOutputStream", REWIND_PIPED_OS)
    );

    private static final java.util.Map<String, String> REVERSE_TYPE_REWRITES = java.util.Map.ofEntries(
            java.util.Map.entry(REWIND_THREAD, "java/lang/Thread"),
            java.util.Map.entry(REWIND_LOCK, "java/util/concurrent/locks/ReentrantLock"),
            java.util.Map.entry(REWIND_RW_LOCK, "java/util/concurrent/locks/ReentrantReadWriteLock"),
            java.util.Map.entry(REWIND_RANDOM, "java/util/Random"),
            java.util.Map.entry(REWIND_SEMAPHORE, "java/util/concurrent/Semaphore"),
            java.util.Map.entry(REWIND_LATCH, "java/util/concurrent/CountDownLatch"),
            java.util.Map.entry(REWIND_CYCLIC_BARRIER, "java/util/concurrent/CyclicBarrier"),
            java.util.Map.entry(REWIND_PHASER, "java/util/concurrent/Phaser"),
            java.util.Map.entry(REWIND_TPE, "java/util/concurrent/ThreadPoolExecutor"),
            java.util.Map.entry(REWIND_STPE, "java/util/concurrent/ScheduledThreadPoolExecutor"),
            java.util.Map.entry(REWIND_FJP, "java/util/concurrent/ForkJoinPool"),
            java.util.Map.entry(REWIND_ABQ, "java/util/concurrent/ArrayBlockingQueue"),
            java.util.Map.entry(REWIND_LBQ, "java/util/concurrent/LinkedBlockingQueue"),
            java.util.Map.entry(REWIND_LBD, "java/util/concurrent/LinkedBlockingDeque"),
            java.util.Map.entry(REWIND_SQ, "java/util/concurrent/SynchronousQueue"),
            java.util.Map.entry(REWIND_DELAY_QUEUE, "java/util/concurrent/DelayQueue"),
            java.util.Map.entry(REWIND_PBQ, "java/util/concurrent/PriorityBlockingQueue"),
            java.util.Map.entry(REWIND_TIMER, "java/util/Timer"),
            java.util.Map.entry(REWIND_COMPLETABLE_FUTURE, "java/util/concurrent/CompletableFuture"),
            java.util.Map.entry(REWIND_FIS, "java/io/FileInputStream"),
            java.util.Map.entry(REWIND_FOS, "java/io/FileOutputStream"),
            java.util.Map.entry(REWIND_FR, "java/io/FileReader"),
            java.util.Map.entry(REWIND_FW, "java/io/FileWriter"),
            java.util.Map.entry(REWIND_RAF, "java/io/RandomAccessFile"),
            java.util.Map.entry(REWIND_SERVER_SOCKET, "java/net/ServerSocket"),
            java.util.Map.entry(REWIND_STAMPED_LOCK, "java/util/concurrent/locks/StampedLock"),
            java.util.Map.entry(REWIND_EXCHANGER, "java/util/concurrent/Exchanger"),
            java.util.Map.entry(REWIND_PIPED_IS, "java/io/PipedInputStream"),
            java.util.Map.entry(REWIND_PIPED_OS, "java/io/PipedOutputStream")
    );

    private static final String[] EXCLUDED_PREFIXES = {
            "dev/rewind/rt/",
            "dev/rewind/agent/",
            "dev/rewind/junit/",
            "dev/rewind/junit4/",
            "dev/rewind/testng/",
            "dev/rewind/shaded/",
            "dev/rewind/gradle/",
            "java/",
            "javax/",
            "jdk/",
            "sun/",
            "com/sun/",
            "org/junit/",
            "junit/",
            "org/testng/",
            "com/beust/",
            "org/hamcrest/",
            "org/opentest4j/",
            "org/mockito/",
            "net/bytebuddy/",
            "org/objenesis/",
            "worker/org/gradle/",
            "com/gradle/",
            "org/gradle/",
            "kotlin/",
            "com/intellij/rt/coverage/"
    };

    private static final Set<String> FUTURE_INTERFACE_OWNERS = Set.of(
            "java/util/concurrent/Future",
            "java/util/concurrent/ScheduledFuture",
            "java/util/concurrent/RunnableFuture",
            "java/util/concurrent/RunnableScheduledFuture"
    );

    private static final Set<String> FORK_JOIN_TASK_OWNERS = Set.of(
            "java/util/concurrent/ForkJoinTask",
            "java/util/concurrent/RecursiveTask",
            "java/util/concurrent/RecursiveAction",
            "java/util/concurrent/CountedCompleter"
    );

    private static final Set<String> FUTURE_CONCRETE_OWNERS = Set.of(
            "java/util/concurrent/FutureTask",
            "java/util/concurrent/ForkJoinTask",
            "java/util/concurrent/RecursiveTask",
            "java/util/concurrent/RecursiveAction",
            "java/util/concurrent/CountedCompleter"
    );

    private static final Set<String> ATOMIC_OWNERS = Set.of(
            "java/util/concurrent/atomic/AtomicInteger",
            "java/util/concurrent/atomic/AtomicLong",
            "java/util/concurrent/atomic/AtomicBoolean",
            "java/util/concurrent/atomic/AtomicReference",
            "java/util/concurrent/atomic/AtomicIntegerArray",
            "java/util/concurrent/atomic/AtomicLongArray",
            "java/util/concurrent/atomic/AtomicReferenceArray",
            "java/util/concurrent/atomic/AtomicIntegerFieldUpdater",
            "java/util/concurrent/atomic/AtomicLongFieldUpdater",
            "java/util/concurrent/atomic/AtomicReferenceFieldUpdater",
            "java/util/concurrent/atomic/AtomicStampedReference",
            "java/util/concurrent/atomic/AtomicMarkableReference"
    );

    private static final Set<String> ATOMIC_METHODS = Set.of(
            "get", "getAcquire", "getOpaque", "getPlain",
            "set", "lazySet", "setRelease", "setOpaque", "setPlain",
            "getAndSet",
            "compareAndSet", "weakCompareAndSet",
            "weakCompareAndSetPlain", "weakCompareAndSetAcquire",
            "weakCompareAndSetRelease", "weakCompareAndSetVolatile",
            "compareAndExchange", "compareAndExchangeAcquire", "compareAndExchangeRelease",
            "getAndIncrement", "incrementAndGet",
            "getAndDecrement", "decrementAndGet",
            "getAndAdd", "addAndGet",
            "updateAndGet", "getAndUpdate",
            "accumulateAndGet", "getAndAccumulate"
    );

    private static final String VARHANDLE_OWNER = "java/lang/invoke/VarHandle";

    private static final Set<String> VARHANDLE_METHODS = Set.of(
            "get", "getVolatile", "getAcquire", "getOpaque", "getPlain",
            "set", "setVolatile", "setRelease", "setOpaque", "setPlain",
            "compareAndSet", "weakCompareAndSet",
            "weakCompareAndSetPlain", "weakCompareAndSetAcquire", "weakCompareAndSetRelease",
            "compareAndExchange", "compareAndExchangeAcquire", "compareAndExchangeRelease",
            "getAndSet", "getAndSetAcquire", "getAndSetRelease",
            "getAndAdd", "getAndAddAcquire", "getAndAddRelease",
            "getAndBitwiseOr", "getAndBitwiseOrAcquire", "getAndBitwiseOrRelease",
            "getAndBitwiseAnd", "getAndBitwiseAndAcquire", "getAndBitwiseAndRelease",
            "getAndBitwiseXor", "getAndBitwiseXorAcquire", "getAndBitwiseXorRelease"
    );

    private static final Set<String> MAP_SHUFFLE_OWNERS = Set.of(
            "java/util/Map",
            "java/util/HashMap",
            "java/util/concurrent/ConcurrentHashMap",
            "java/util/concurrent/ConcurrentMap",
            "java/util/WeakHashMap",
            "java/util/IdentityHashMap",
            "java/util/Hashtable",
            "java/util/AbstractMap"
    );

    private static final Set<String> MAP_CTA_OWNERS = Set.of(
            "java/util/Map",
            "java/util/concurrent/ConcurrentMap",
            "java/util/concurrent/ConcurrentHashMap",
            "java/util/HashMap"
    );

    private static final Set<String> COLLECTION_ITERATOR_SHUFFLE_OWNERS = Set.of(
            "java/lang/Iterable",
            "java/util/Collection",
            "java/util/Set",
            "java/util/HashSet",
            "java/util/concurrent/ConcurrentHashMap$KeySetView"
    );

    private static final Set<String> COLLECTION_STREAM_SHUFFLE_OWNERS = Set.of(
            "java/util/Collection",
            "java/util/Set",
            "java/util/HashSet"
    );

    private static final Set<String> PARALLEL_STREAM_COLLECTION_OWNERS = Set.of(
            "java/util/Collection",
            "java/util/List",
            "java/util/Set",
            "java/util/Queue",
            "java/util/Deque",
            "java/util/ArrayList",
            "java/util/LinkedList",
            "java/util/HashSet",
            "java/util/LinkedHashSet",
            "java/util/TreeSet",
            "java/util/Vector",
            "java/util/ArrayDeque",
            "java/util/PriorityQueue",
            "java/util/SortedSet",
            "java/util/NavigableSet",
            "java/util/concurrent/CopyOnWriteArrayList",
            "java/util/concurrent/CopyOnWriteArraySet",
            "java/util/concurrent/ConcurrentLinkedQueue",
            "java/util/concurrent/ConcurrentHashMap$KeySetView",
            "java/util/AbstractCollection",
            "java/util/AbstractList",
            "java/util/AbstractSet"
    );

    private static final Set<String> LOCK_LOC_OWNERS = Set.of(
            "java/util/concurrent/locks/Lock",
            "java/util/concurrent/locks/ReentrantLock",
            REWIND_LOCK,
            "java/util/concurrent/locks/Condition"
    );

    private static final Set<String> LOCK_LOC_METHODS = Set.of(
            "lock",
            "lockInterruptibly",
            "tryLock",
            "unlock",
            "await",
            "awaitUninterruptibly",
            "awaitNanos",
            "awaitUntil",
            "signal",
            "signalAll"
    );

    private static boolean shouldEmitRewindLocSet(int opcode, String owner, String name, String descriptor) {
        if (LOCK_LOC_OWNERS.contains(owner)) {
            return !"<init>".equals(name) && LOCK_LOC_METHODS.contains(name);
        }
        if (opcode == Opcodes.INVOKESPECIAL && "<init>".equals(name)) {
            return "java/util/concurrent/ThreadPoolExecutor".equals(owner)
                    || REWIND_TPE.equals(owner)
                    || "java/util/concurrent/ScheduledThreadPoolExecutor".equals(owner)
                    || REWIND_STPE.equals(owner)
                    || "java/net/ServerSocket".equals(owner)
                    || REWIND_SERVER_SOCKET.equals(owner);
        }
        if (opcode == Opcodes.INVOKESTATIC) {
            if ("java/util/concurrent/Executors".equals(owner)) {
                return RewindMethodVisitor.executorsStaticHook(name, descriptor) != null;
            }
            if ("java/nio/channels/ServerSocketChannel".equals(owner)
                    && "open".equals(name)
                    && "()Ljava/nio/channels/ServerSocketChannel;".equals(descriptor)) {
                return true;
            }
        }
        return false;
    }

    private static volatile String cachedEffectiveAgentFp;

    private static String effectiveAgentFingerprint() {
        String cached = cachedEffectiveAgentFp;
        if (cached != null) {
            return cached;
        }
        String fp = RewindAgent.getAgentFingerprint();
        if ("dev-v1".equals(fp)) {
            try (java.io.InputStream in = RewindClassTransformer.class.getResourceAsStream(
                    "RewindClassTransformer.class")) {
                if (in != null) {
                    java.security.MessageDigest md = java.security.MessageDigest.getInstance("SHA-256");
                    byte[] buf = new byte[8192];
                    int n;
                    while ((n = in.read(buf)) >= 0) {
                        if (n > 0) {
                            md.update(buf, 0, n);
                        }
                    }
                    byte[] digest = md.digest();
                    StringBuilder sb = new StringBuilder(fp.length() + 17);
                    sb.append(fp).append(':');
                    for (int i = 0; i < 8 && i < digest.length; i++) {
                        int b = digest[i] & 0xFF;
                        sb.append(Character.forDigit(b >>> 4, 16));
                        sb.append(Character.forDigit(b & 0xF, 16));
                    }
                    fp = sb.toString();
                }
            } catch (Throwable ignored) {
            }
        }
        cachedEffectiveAgentFp = fp;
        return fp;
    }

    private final FieldMetaCache fieldMetaCache = new FieldMetaCache();

    @Override
    public byte[] transform(
            Module module,
            ClassLoader loader,
            String className,
            Class<?> classBeingRedefined,
            ProtectionDomain protectionDomain,
            byte[] classfileBuffer
    ) {
        if (className == null || isExcluded(className)) {
            return null;
        }
        dev.rewind.rt.RewindScheduler.touchHeartbeat();
        try {
            FieldMetaCache.ClassFieldInfo metaInfo =
                    fieldMetaCache.registerClassFromBytes(loader, className, classfileBuffer);
            boolean syncGranularity = "sync".equalsIgnoreCase(System.getProperty("rewind.granularity", "full"));
            boolean staleReadsProp = Boolean.getBoolean("rewind.staleReads");
            boolean cacheEnabled = BytecodeCache.isEnabled();
            String cacheKey = null;
            if (cacheEnabled) {
                String hierarchyFp = fieldMetaCache.computeHierarchyFingerprint(loader, className);
                String transformFlags = "v3|gran=" + (syncGranularity ? "sync" : "full")
                        + "|sr=" + staleReadsProp
                        + "|hier=" + hierarchyFp;
                cacheKey = BytecodeCache.computeKey(classfileBuffer, effectiveAgentFingerprint(), transformFlags);
                byte[] cached = BytecodeCache.get(cacheKey);
                if (cached != null) {
                    registerTransformedUserClass(className, loader, metaInfo);
                    return cached;
                }
            }

            ClassReader cr = new ClassReader(classfileBuffer);
            byte[] transformed;
            try {
                transformed = transformWithFlags(cr, loader, ClassWriter.COMPUTE_FRAMES, syncGranularity, metaInfo);
            } catch (IllegalArgumentException iae) {
                if (iae.getMessage() != null && iae.getMessage().contains("JSR/RET")) {
                    int majorVersion = cr.readUnsignedShort(6);
                    if (majorVersion < Opcodes.V1_6) {
                        try {
                            transformed = transformWithFlags(
                                    cr, loader, ClassWriter.COMPUTE_MAXS, syncGranularity, metaInfo);
                        } catch (Throwable ignored) {
                            return null;
                        }
                    } else {
                        return null;
                    }
                } else {
                    throw iae;
                }
            }
            if (transformed != null) {
                if (cacheEnabled && cacheKey != null) {
                    BytecodeCache.put(cacheKey, transformed);
                }
                registerTransformedUserClass(className, loader, metaInfo);
            }
            return transformed;
        } catch (Throwable t) {
            System.err.println("[rewind-agent] Warning: failed to transform " + className + ": " + t);
            return null;
        } finally {
            dev.rewind.rt.RewindScheduler.touchHeartbeat();
        }
    }

    private byte[] transformWithFlags(
            ClassReader cr,
            ClassLoader loader,
            int writerFlags,
            boolean syncGranularity,
            FieldMetaCache.ClassFieldInfo metaInfo
    ) {
        ClassWriter cw = new LoaderAwareClassWriter(cr, writerFlags, loader);
        boolean hasMutableStaticFields = metaInfo != null && metaInfo.hasMutableStaticFields();
        boolean hasClinit = metaInfo != null && metaInfo.hasClinit();
        RewindClassVisitor cv = new RewindClassVisitor(
                cw, loader, fieldMetaCache, syncGranularity, hasMutableStaticFields, hasClinit);
        cr.accept(cv, ClassReader.EXPAND_FRAMES);
        return cw.toByteArray();
    }

    private static void registerTransformedUserClass(
            String className,
            ClassLoader loader,
            FieldMetaCache.ClassFieldInfo metaInfo
    ) {
        if (metaInfo != null && metaInfo.hasMutableStaticFields()) {
            dev.rewind.rt.RewindStaticMutationTracker.registerUserClass(className, loader, metaInfo.hasClinit());
        }
    }

    private static boolean isRewindInternal(String internalName) {
        return internalName.startsWith("dev/rewind/rt/")
                || internalName.startsWith("dev/rewind/agent/")
                || internalName.startsWith("dev/rewind/junit/")
                || internalName.startsWith("dev/rewind/junit4/")
                || internalName.startsWith("dev/rewind/shaded/")
                || internalName.startsWith("dev/rewind/gradle/");
    }

    static boolean isExcluded(String internalName) {
        if ("org/junit/internal/runners/statements/FailOnTimeout".equals(internalName)
                || internalName.startsWith("org/junit/internal/runners/statements/FailOnTimeout$")) {
            return false;
        }
        if ("org/junit/jupiter/api/AssertTimeoutPreemptively".equals(internalName)
                || internalName.startsWith("org/junit/jupiter/api/AssertTimeoutPreemptively$")) {
            return false;
        }
        if ("org/codehaus/groovy/util/ReferenceManager".equals(internalName)
                || internalName.startsWith("org/codehaus/groovy/util/ReferenceManager$")) {
            return true;
        }
        if ("org/mockito/internal/verification/VerificationOverTimeImpl".equals(internalName)
                || internalName.startsWith("org/mockito/internal/verification/VerificationOverTimeImpl$")
                || "org/mockito/internal/util/Timer".equals(internalName)
                || internalName.startsWith("org/mockito/internal/util/Timer$")) {
            return false;
        }
        if (internalName.startsWith("kotlin/concurrent/")
                || internalName.startsWith("kotlin/time/")) {
            return false;
        }
        if (internalName.contains("$MockitoMock$")
                || internalName.contains("$ByteBuddy$")
                || internalName.contains("$$EnhancerBy")
                || internalName.contains("$$FastClassBy")) {
            return true;
        }
        for (String prefix : EXCLUDED_PREFIXES) {
            if (internalName.startsWith(prefix)) {
                return true;
            }
        }
        return false;
    }

    static final class TypeInfo {
        final String superName;
        final String[] interfaces;
        final boolean isInterface;

        TypeInfo(String superName, String[] interfaces, boolean isInterface) {
            this.superName = superName;
            this.interfaces = interfaces != null ? interfaces : new String[0];
            this.isInterface = isInterface;
        }
    }

    private static final java.util.concurrent.ConcurrentHashMap<String, TypeInfo> TYPE_INFO_CACHE =
            new java.util.concurrent.ConcurrentHashMap<>();

    static final class LoaderAwareClassWriter extends ClassWriter {
        private final ClassLoader loader;

        LoaderAwareClassWriter(ClassReader cr, int flags, ClassLoader loader) {
            super(cr, flags);
            this.loader = loader;
        }

        LoaderAwareClassWriter(int flags, ClassLoader loader) {
            super(flags);
            this.loader = loader;
        }

        @Override
        protected String getCommonSuperClass(String type1, String type2) {
            if (type1.equals(type2)) {
                return type1;
            }
            if ("java/lang/Object".equals(type1) || "java/lang/Object".equals(type2)) {
                return "java/lang/Object";
            }
            String t1 = mapInternal(type1);
            String t2 = mapInternal(type2);
            if (t1.equals(t2)) {
                return t1;
            }
            if (isAssignable(t1, t2)) {
                return type1;
            }
            if (isAssignable(t2, t1)) {
                return type2;
            }
            TypeInfo info1 = readTypeInfo(t1);
            TypeInfo info2 = readTypeInfo(t2);
            if (info1 == null || info2 == null || info1.isInterface || info2.isInterface) {
                return "java/lang/Object";
            }
            java.util.HashSet<String> ancestors1 = new java.util.HashSet<>();
            String cur = t1;
            while (cur != null) {
                ancestors1.add(cur);
                TypeInfo info = readTypeInfo(cur);
                cur = (info != null) ? info.superName : null;
            }
            cur = t2;
            while (cur != null) {
                if (ancestors1.contains(cur)) {
                    return cur;
                }
                TypeInfo info = readTypeInfo(cur);
                cur = (info != null) ? info.superName : null;
            }
            return "java/lang/Object";
        }

        private boolean isAssignable(String target, String candidate) {
            if (target.equals(candidate) || "java/lang/Object".equals(target)) {
                return true;
            }
            java.util.ArrayDeque<String> queue = new java.util.ArrayDeque<>();
            java.util.HashSet<String> visited = new java.util.HashSet<>();
            queue.add(candidate);
            visited.add(candidate);
            while (!queue.isEmpty()) {
                String cur = queue.poll();
                TypeInfo info = readTypeInfo(cur);
                if (info == null) {
                    continue;
                }
                if (info.superName != null) {
                    if (target.equals(info.superName)) {
                        return true;
                    }
                    if (visited.add(info.superName)) {
                        queue.add(info.superName);
                    }
                }
                for (String iface : info.interfaces) {
                    if (target.equals(iface)) {
                        return true;
                    }
                    if (visited.add(iface)) {
                        queue.add(iface);
                    }
                }
            }
            return false;
        }

        private TypeInfo readTypeInfo(String internalName) {
            return RewindClassTransformer.readTypeInfo(loader, internalName);
        }

        static TypeInfo readBootstrapTypeInfo(String internalName) {
            return RewindClassTransformer.readBootstrapTypeInfo(internalName);
        }

        private static String mapInternal(String internalName) {
            String mapped = REVERSE_TYPE_REWRITES.get(internalName);
            return mapped != null ? mapped : internalName;
        }
    }

    static TypeInfo readTypeInfo(ClassLoader loader, String internalName) {
        if (internalName == null) {
            return null;
        }
        TypeInfo cached = TYPE_INFO_CACHE.get(internalName);
        if (cached != null) {
            return cached;
        }
        String resource = internalName + ".class";
        java.io.InputStream in = null;
        if (loader != null) {
            try {
                in = loader.getResourceAsStream(resource);
            } catch (Throwable ignored) {
                in = null;
            }
        }
        if (in == null) {
            try {
                in = ClassLoader.getSystemResourceAsStream(resource);
            } catch (Throwable ignored) {
                in = null;
            }
        }
        if (in != null) {
            try (java.io.InputStream stream = in) {
                ClassReader reader = new ClassReader(stream);
                TypeInfo info = new TypeInfo(
                        reader.getSuperName(),
                        reader.getInterfaces(),
                        (reader.getAccess() & Opcodes.ACC_INTERFACE) != 0
                );
                TYPE_INFO_CACHE.put(internalName, info);
                return info;
            } catch (Throwable ignored) {
                // Fall through to bootstrap fallback if eligible
            }
        }
        if (internalName.startsWith("java/")
                || internalName.startsWith("javax/")
                || internalName.startsWith("jdk/")) {
            TypeInfo info = readBootstrapTypeInfo(internalName);
            if (info != null) {
                TYPE_INFO_CACHE.put(internalName, info);
                return info;
            }
        }
        return null;
    }

    static TypeInfo readBootstrapTypeInfo(String internalName) {
        try {
            Class<?> cls = Class.forName(internalName.replace('/', '.'), false, null);
            Class<?> superCls = cls.getSuperclass();
            String superName = cls.isInterface()
                    ? "java/lang/Object"
                    : (superCls != null ? superCls.getName().replace('.', '/') : null);
            Class<?>[] ifaces = cls.getInterfaces();
            String[] ifaceNames = new String[ifaces.length];
            for (int i = 0; i < ifaces.length; i++) {
                ifaceNames[i] = ifaces[i].getName().replace('.', '/');
            }
            return new TypeInfo(superName, ifaceNames, cls.isInterface());
        } catch (Throwable ignored) {
            return null;
        }
    }

    static boolean isThreadSubclass(ClassLoader loader, String superName) {
        String cur = superName;
        int depth = 0;
        while (cur != null && !"java/lang/Object".equals(cur) && depth < 64) {
            if ("java/lang/Thread".equals(cur) || REWIND_THREAD.equals(cur)) {
                return true;
            }
            TypeInfo info = readTypeInfo(loader, cur);
            if (info == null) {
                return false;
            }
            cur = info.superName;
            depth++;
        }
        return false;
    }

    private static final class RewindClassVisitor extends ClassVisitor {
        private final ClassLoader loader;
        private final FieldMetaCache fieldMetaCache;
        private final boolean syncGranularity;
        private boolean hasMutableStaticFields;
        private final boolean hasClinit;
        private int classVersion = Opcodes.V1_5;
        private String className = "";
        private String superName = "";
        private String sourceFile = "";
        private boolean isThreadSubclass = false;
        private boolean isLockSubclass = false;
        private boolean isInterface = false;
        private final java.util.Set<String> skipFields = new java.util.HashSet<>();
        private final java.util.Set<String> volatileFields = new java.util.HashSet<>();
        private boolean fieldsRegistered = false;

        RewindClassVisitor(
                ClassVisitor cv,
                ClassLoader loader,
                FieldMetaCache fieldMetaCache,
                boolean syncGranularity,
                boolean hasMutableStaticFields,
                boolean hasClinit
        ) {
            super(Opcodes.ASM9, cv);
            this.loader = loader;
            this.fieldMetaCache = fieldMetaCache;
            this.syncGranularity = syncGranularity;
            this.hasMutableStaticFields = hasMutableStaticFields;
            this.hasClinit = hasClinit;
        }

        @Override
        public void visit(int version, int access, String name, String signature, String superName, String[] interfaces) {
            this.classVersion = version;
            this.className = name;
            this.superName = superName;
            this.isInterface = (access & Opcodes.ACC_INTERFACE) != 0;
            String rewrittenSuper = TYPE_REWRITES.get(superName);
            if (rewrittenSuper == null && "java/util/Random".equals(superName)) {
                rewrittenSuper = REWIND_RANDOM;
            }
            String actualSuper = rewrittenSuper != null ? rewrittenSuper : superName;
            if (isThreadSubclass(loader, superName)) {
                this.isThreadSubclass = true;
            } else if ("java/util/concurrent/locks/ReentrantLock".equals(superName)) {
                this.isLockSubclass = true;
            }
            super.visit(version, access, name, signature, actualSuper, interfaces);
        }

        @Override
        public void visitSource(String source, String debug) {
            this.sourceFile = source != null ? source : "";
            super.visitSource(source, debug);
        }

        @Override
        public org.objectweb.asm.FieldVisitor visitField(int access, String name, String descriptor, String signature, Object value) {
            if ((access & (Opcodes.ACC_FINAL | Opcodes.ACC_SYNTHETIC)) != 0) {
                skipFields.add(name);
            } else {
                if ((access & Opcodes.ACC_VOLATILE) != 0) {
                    volatileFields.add(name);
                }
                if ((access & Opcodes.ACC_STATIC) != 0 && name != null && !name.startsWith("$")) {
                    hasMutableStaticFields = true;
                }
            }
            return super.visitField(access, name, descriptor, signature, value);
        }

        @Override
        public MethodVisitor visitMethod(int access, String name, String descriptor, String signature, String[] exceptions) {
            if (!fieldsRegistered) {
                fieldsRegistered = true;
                fieldMetaCache.registerClassMeta(
                        loader, className, superName, skipFields, volatileFields, hasMutableStaticFields, hasClinit);
            }
            boolean hasBody = (access & (Opcodes.ACC_ABSTRACT | Opcodes.ACC_NATIVE)) == 0;
            boolean wrapSynchronized = hasBody && (access & Opcodes.ACC_SYNCHRONIZED) != 0;
            int outAccess = wrapSynchronized ? (access & ~Opcodes.ACC_SYNCHRONIZED) : access;

            MethodVisitor mv = super.visitMethod(outAccess, name, descriptor, signature, exceptions);
            if (mv == null || !hasBody) {
                return mv;
            }
            boolean isClinit = "<clinit>".equals(name);
            boolean isInit = "<init>".equals(name);
            boolean isStatic = (outAccess & Opcodes.ACC_STATIC) != 0;
            boolean isThreadRun = isThreadSubclass && "run".equals(name) && "()V".equals(descriptor) && !isStatic;

            return new RewindMethodVisitor(
                    mv, outAccess, name, descriptor,
                    classVersion, className, sourceFile, isStatic, isClinit, isInit, isInterface,
                    isThreadSubclass, isLockSubclass, wrapSynchronized, isThreadRun,
                    syncGranularity, hasMutableStaticFields, loader, fieldMetaCache
            );
        }
    }

    private static final class RewindMethodVisitor extends AdviceAdapter {
        private final int classVersion;
        private final String className;
        private final String sourceFile;
        private final boolean isStatic;
        private final boolean isClinit;
        private final boolean isInit;
        private final boolean isInterface;
        private final boolean isThreadSubclass;
        private final boolean isLockSubclass;
        private final boolean wrapSynchronized;
        private final boolean isThreadRun;
        private final boolean syncGranularity;
        private final boolean hasMutableStaticFields;
        private final ClassLoader loader;
        private final FieldMetaCache fieldMetaCache;

        private int currentLine = 0;
        private boolean methodEntered = false;
        private Label tryStart;
        private Label tryEnd;
        private Label catchHandler;

        RewindMethodVisitor(
                MethodVisitor mv,
                int access,
                String name,
                String descriptor,
                int classVersion,
                String className,
                String sourceFile,
                boolean isStatic,
                boolean isClinit,
                boolean isInit,
                boolean isInterface,
                boolean isThreadSubclass,
                boolean isLockSubclass,
                boolean wrapSynchronized,
                boolean isThreadRun,
                boolean syncGranularity,
                boolean hasMutableStaticFields,
                ClassLoader loader,
                FieldMetaCache fieldMetaCache
        ) {
            super(Opcodes.ASM9, mv, access, name, descriptor);
            this.classVersion = classVersion;
            this.className = className;
            this.sourceFile = sourceFile;
            this.isStatic = isStatic;
            this.isClinit = isClinit;
            this.isInit = isInit;
            this.isInterface = isInterface;
            this.isThreadSubclass = isThreadSubclass;
            this.isLockSubclass = isLockSubclass;
            this.wrapSynchronized = wrapSynchronized;
            this.isThreadRun = isThreadRun;
            this.syncGranularity = syncGranularity;
            this.hasMutableStaticFields = hasMutableStaticFields;
            this.loader = loader;
            this.fieldMetaCache = fieldMetaCache;
        }

        @Override
        protected void onMethodEnter() {
            methodEntered = true;
            if (isClinit) {
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onClinitEnter", "()V", false);
            }
            if (isThreadRun) {
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onThreadBodyEnter", "()V", false);
            }
            if (wrapSynchronized) {
                pushSynchronizedTarget();
                mv.visitLdcInsn(sourceFile);
                emitInt(mv, currentLine);
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "monitorEnter", "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
            }
            if (wrapSynchronized || isThreadRun || isClinit) {
                tryStart = new Label();
                tryEnd = new Label();
                catchHandler = new Label();
                mv.visitLabel(tryStart);
            }
        }

        @Override
        protected void onMethodExit(int opcode) {
            if (opcode == Opcodes.ATHROW) {
                return;
            }
            if (wrapSynchronized) {
                pushSynchronizedTarget();
                mv.visitLdcInsn(sourceFile);
                emitInt(mv, currentLine);
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "monitorExit", "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
            }
            if (isThreadRun) {
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onThreadBodyExit", "()V", false);
            }
            if (isClinit) {
                if (hasMutableStaticFields) {
                    mv.visitLdcInsn(className);
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onClinitDone", "(Ljava/lang/String;)V", false);
                }
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onClinitExit", "()V", false);
            }
        }

        @Override
        public void visitMaxs(int maxStack, int maxLocals) {
            if ((wrapSynchronized || isThreadRun || isClinit) && tryStart != null) {
                mv.visitLabel(tryEnd);
                mv.visitLabel(catchHandler);
                if (wrapSynchronized) {
                    pushSynchronizedTarget();
                    mv.visitLdcInsn(sourceFile);
                    emitInt(mv, currentLine);
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "monitorExit", "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
                }
                if (isThreadRun) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onThreadBodyExit", "()V", false);
                }
                if (isClinit) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onClinitExit", "()V", false);
                }
                mv.visitInsn(Opcodes.ATHROW);
                mv.visitTryCatchBlock(tryStart, tryEnd, catchHandler, null);
            }
            super.visitMaxs(maxStack, maxLocals);
        }

        @Override
        public void visitLineNumber(int line, Label start) {
            this.currentLine = line;
            super.visitLineNumber(line, start);
            if (!syncGranularity && !isClinit && (!isInit || methodEntered)) {
                super.visitLdcInsn(className);
                super.visitLdcInsn(sourceFile);
                pushInt(line);
                super.visitLdcInsn("line");
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onStep", "(Ljava/lang/String;Ljava/lang/String;ILjava/lang/String;)V", false);
            }
        }

        @Override
        public void visitFieldInsn(int opcode, String owner, String name, String descriptor) {
            if (!isClinit && !isInit && !isInterface
                    && !owner.startsWith("java/") && !owner.startsWith("javax/")
                    && !isRewindInternal(owner)) {
                boolean instrumentField = (syncGranularity && !Boolean.getBoolean("rewind.staleReads"))
                        ? fieldMetaCache.isVolatileField(loader, owner, name)
                        : !fieldMetaCache.shouldSkipField(loader, owner, name);
                if (instrumentField) {
                    boolean isVolatile = fieldMetaCache.isVolatileField(loader, owner, name);
                    if (opcode == Opcodes.GETSTATIC) {
                        super.visitLdcInsn(owner);
                        emitOnFieldAccess(owner, name, false, isVolatile);
                        super.visitFieldInsn(opcode, owner, name, descriptor);
                        if (!isVolatile) {
                            Label skipStale = new Label();
                            super.visitFieldInsn(Opcodes.GETSTATIC, HOOKS, "STALE_READS_ACTIVE", "Z");
                            super.visitJumpInsn(Opcodes.IFEQ, skipStale);
                            Type fieldType = Type.getType(descriptor);
                            int valLocal = newLocal(fieldType);
                            storeLocal(valLocal);
                            super.visitLdcInsn(owner);
                            super.visitLdcInsn(owner);
                            super.visitLdcInsn(name);
                            loadLocal(valLocal);
                            pushFileLine();
                            emitMaybeStaleReadCall(fieldType, descriptor);
                            super.visitLabel(skipStale);
                        }
                        return;
                    } else if (opcode == Opcodes.PUTSTATIC) {
                        super.visitLdcInsn(owner);
                        emitOnFieldAccess(owner, name, true, isVolatile);
                        if (!isVolatile) {
                            Label skipStale = new Label();
                            super.visitFieldInsn(Opcodes.GETSTATIC, HOOKS, "STALE_READS_ACTIVE", "Z");
                            super.visitJumpInsn(Opcodes.IFEQ, skipStale);
                            Type fieldType = Type.getType(descriptor);
                            int newValLocal = newLocal(fieldType);
                            storeLocal(newValLocal);
                            super.visitLdcInsn(owner);
                            super.visitLdcInsn(owner);
                            super.visitLdcInsn(name);
                            super.visitFieldInsn(Opcodes.GETSTATIC, owner, name, descriptor);
                            box(fieldType);
                            loadLocal(newValLocal);
                            box(fieldType);
                            pushFileLine();
                            super.visitMethodInsn(
                                    Opcodes.INVOKESTATIC,
                                    HOOKS,
                                    "recordNonVolatileWrite",
                                    "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;I)V",
                                    false
                            );
                            loadLocal(newValLocal);
                            super.visitLabel(skipStale);
                        }
                        super.visitFieldInsn(opcode, owner, name, descriptor);
                        return;
                    } else if (opcode == Opcodes.GETFIELD) {
                        super.visitInsn(Opcodes.DUP);
                        emitOnFieldAccess(owner, name, false, isVolatile);
                        if (!isVolatile) {
                            Label fastPath = new Label();
                            Label doneLabel = new Label();
                            super.visitFieldInsn(Opcodes.GETSTATIC, HOOKS, "STALE_READS_ACTIVE", "Z");
                            super.visitJumpInsn(Opcodes.IFEQ, fastPath);
                            int objLocal = newLocal(Type.getObjectType(owner));
                            super.visitInsn(Opcodes.DUP);
                            storeLocal(objLocal);
                            super.visitFieldInsn(opcode, owner, name, descriptor);
                            Type fieldType = Type.getType(descriptor);
                            int valLocal = newLocal(fieldType);
                            storeLocal(valLocal);
                            loadLocal(objLocal);
                            super.visitLdcInsn(owner);
                            super.visitLdcInsn(name);
                            loadLocal(valLocal);
                            pushFileLine();
                            emitMaybeStaleReadCall(fieldType, descriptor);
                            super.visitJumpInsn(Opcodes.GOTO, doneLabel);
                            super.visitLabel(fastPath);
                            super.visitFieldInsn(opcode, owner, name, descriptor);
                            super.visitLabel(doneLabel);
                            return;
                        }
                    } else if (opcode == Opcodes.PUTFIELD) {
                        Type valType = Type.getType(descriptor);
                        int tmpVal = newLocal(valType);
                        storeLocal(tmpVal);
                        super.visitInsn(Opcodes.DUP);
                        emitOnFieldAccess(owner, name, true, isVolatile);
                        if (!isVolatile) {
                            Label skipStale = new Label();
                            super.visitFieldInsn(Opcodes.GETSTATIC, HOOKS, "STALE_READS_ACTIVE", "Z");
                            super.visitJumpInsn(Opcodes.IFEQ, skipStale);
                            super.visitInsn(Opcodes.DUP);
                            super.visitJumpInsn(Opcodes.IFNULL, skipStale);
                            int objLocal = newLocal(Type.getObjectType(owner));
                            super.visitInsn(Opcodes.DUP);
                            storeLocal(objLocal);
                            loadLocal(objLocal);
                            super.visitLdcInsn(owner);
                            super.visitLdcInsn(name);
                            loadLocal(objLocal);
                            super.visitFieldInsn(Opcodes.GETFIELD, owner, name, descriptor);
                            box(valType);
                            loadLocal(tmpVal);
                            box(valType);
                            pushFileLine();
                            super.visitMethodInsn(
                                    Opcodes.INVOKESTATIC,
                                    HOOKS,
                                    "recordNonVolatileWrite",
                                    "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;I)V",
                                    false
                            );
                            super.visitLabel(skipStale);
                        }
                        loadLocal(tmpVal);
                    }
                }
            }
            super.visitFieldInsn(opcode, owner, name, descriptor);
        }

        private void emitMaybeStaleReadCall(Type fieldType, String descriptor) {
            String methodName;
            String methodDesc;
            boolean needCheckcast = false;
            switch (fieldType.getSort()) {
                case Type.BOOLEAN:
                    methodName = "maybeStaleReadBoolean";
                    methodDesc = "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;ZLjava/lang/String;I)Z";
                    break;
                case Type.BYTE:
                    methodName = "maybeStaleReadByte";
                    methodDesc = "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;BLjava/lang/String;I)B";
                    break;
                case Type.CHAR:
                    methodName = "maybeStaleReadChar";
                    methodDesc = "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;CLjava/lang/String;I)C";
                    break;
                case Type.SHORT:
                    methodName = "maybeStaleReadShort";
                    methodDesc = "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;SLjava/lang/String;I)S";
                    break;
                case Type.INT:
                    methodName = "maybeStaleReadInt";
                    methodDesc = "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;ILjava/lang/String;I)I";
                    break;
                case Type.LONG:
                    methodName = "maybeStaleReadLong";
                    methodDesc = "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;JLjava/lang/String;I)J";
                    break;
                case Type.FLOAT:
                    methodName = "maybeStaleReadFloat";
                    methodDesc = "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;FLjava/lang/String;I)F";
                    break;
                case Type.DOUBLE:
                    methodName = "maybeStaleReadDouble";
                    methodDesc = "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;DLjava/lang/String;I)D";
                    break;
                default:
                    methodName = "maybeStaleReadObject";
                    methodDesc = "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Ljava/lang/Object;Ljava/lang/String;I)Ljava/lang/Object;";
                    needCheckcast = !"Ljava/lang/Object;".equals(descriptor);
                    break;
            }
            super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, methodName, methodDesc, false);
            if (needCheckcast) {
                super.visitTypeInsn(Opcodes.CHECKCAST, fieldType.getInternalName());
            }
        }

        private void emitOnFieldAccess(String owner, String name, boolean isWrite, boolean isVolatile) {
            super.visitLdcInsn(owner);
            super.visitLdcInsn(name);
            super.visitInsn(isWrite ? Opcodes.ICONST_1 : Opcodes.ICONST_0);
            super.visitInsn(isVolatile ? Opcodes.ICONST_1 : Opcodes.ICONST_0);
            pushFileLine();
            super.visitMethodInsn(
                    Opcodes.INVOKESTATIC,
                    HOOKS,
                    "onFieldAccess",
                    "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;ZZLjava/lang/String;I)V",
                    false
            );
        }

        @Override
        public void visitInsn(int opcode) {
            if (!isClinit && opcode == Opcodes.MONITORENTER) {
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "monitorEnter", "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
                return;
            }
            if (!isClinit && opcode == Opcodes.MONITOREXIT) {
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "monitorExit", "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
                return;
            }
            if (!isClinit && opcode == Opcodes.LCMP) {
                emitRewindLocSet();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "lcmp", "(JJ)I", false);
                return;
            }
            super.visitInsn(opcode);
        }

        @Override
        public void visitTypeInsn(int opcode, String type) {
            if (opcode == Opcodes.NEW) {
                String rewritten = TYPE_REWRITES.get(type);
                if (rewritten != null) {
                    super.visitTypeInsn(opcode, rewritten);
                    return;
                }
                if ("java/util/Random".equals(type)) {
                    super.visitTypeInsn(opcode, REWIND_RANDOM);
                    return;
                }
            }
            super.visitTypeInsn(opcode, type);
        }

        @Override
        public void visitInvokeDynamicInsn(String name, String descriptor, Handle bsm, Object... bsmArgs) {
            Object[] effectiveArgs = bsmArgs;
            if (bsm != null && "java/lang/invoke/LambdaMetafactory".equals(bsm.getOwner()) && bsmArgs != null) {
                Object[] cloned = null;
                for (int i = 0; i < bsmArgs.length; i++) {
                    if (bsmArgs[i] instanceof Handle) {
                        Handle h = (Handle) bsmArgs[i];
                        Handle rewritten = rewriteLambdaHandle(h);
                        if (rewritten != h) {
                            if (cloned == null) {
                                cloned = bsmArgs.clone();
                            }
                            cloned[i] = rewritten;
                        }
                    }
                }
                if (cloned != null) {
                    effectiveArgs = cloned;
                }
            }
            super.visitInvokeDynamicInsn(name, descriptor, bsm, effectiveArgs);
        }

        private static String javaTimeNowHook(String owner, String name, String desc) {
            if (!"now".equals(name)) {
                return null;
            }
            if ("java/time/Instant".equals(owner) && "()Ljava/time/Instant;".equals(desc)) {
                return "instantNow";
            }
            if ("java/time/LocalDate".equals(owner)
                    && ("()Ljava/time/LocalDate;".equals(desc) || "(Ljava/time/ZoneId;)Ljava/time/LocalDate;".equals(desc))) {
                return "localDateNow";
            }
            if ("java/time/LocalDateTime".equals(owner)
                    && ("()Ljava/time/LocalDateTime;".equals(desc) || "(Ljava/time/ZoneId;)Ljava/time/LocalDateTime;".equals(desc))) {
                return "localDateTimeNow";
            }
            if ("java/time/OffsetDateTime".equals(owner)
                    && ("()Ljava/time/OffsetDateTime;".equals(desc) || "(Ljava/time/ZoneId;)Ljava/time/OffsetDateTime;".equals(desc))) {
                return "offsetDateTimeNow";
            }
            if ("java/time/ZonedDateTime".equals(owner)
                    && ("()Ljava/time/ZonedDateTime;".equals(desc) || "(Ljava/time/ZoneId;)Ljava/time/ZonedDateTime;".equals(desc))) {
                return "zonedDateTimeNow";
            }
            return null;
        }

        private static boolean isCalendarGetInstanceDesc(String descriptor) {
            return "()Ljava/util/Calendar;".equals(descriptor)
                    || "(Ljava/util/TimeZone;)Ljava/util/Calendar;".equals(descriptor)
                    || "(Ljava/util/Locale;)Ljava/util/Calendar;".equals(descriptor)
                    || "(Ljava/util/TimeZone;Ljava/util/Locale;)Ljava/util/Calendar;".equals(descriptor);
        }

        private static String executorsStaticHook(String name, String descriptor) {
            if ("newFixedThreadPool".equals(name)
                    && ("(I)Ljava/util/concurrent/ExecutorService;".equals(descriptor)
                    || "(ILjava/util/concurrent/ThreadFactory;)Ljava/util/concurrent/ExecutorService;".equals(descriptor))) {
                return "newFixedThreadPool";
            }
            if ("newCachedThreadPool".equals(name)
                    && ("()Ljava/util/concurrent/ExecutorService;".equals(descriptor)
                    || "(Ljava/util/concurrent/ThreadFactory;)Ljava/util/concurrent/ExecutorService;".equals(descriptor))) {
                return "newCachedThreadPool";
            }
            if ("newSingleThreadExecutor".equals(name)
                    && ("()Ljava/util/concurrent/ExecutorService;".equals(descriptor)
                    || "(Ljava/util/concurrent/ThreadFactory;)Ljava/util/concurrent/ExecutorService;".equals(descriptor))) {
                return "newSingleThreadExecutor";
            }
            if ("newVirtualThreadPerTaskExecutor".equals(name)
                    && "()Ljava/util/concurrent/ExecutorService;".equals(descriptor)) {
                return "newVirtualThreadPerTaskExecutor";
            }
            if ("newThreadPerTaskExecutor".equals(name)
                    && "(Ljava/util/concurrent/ThreadFactory;)Ljava/util/concurrent/ExecutorService;".equals(descriptor)) {
                return "newThreadPerTaskExecutor";
            }
            if ("newScheduledThreadPool".equals(name)
                    && ("(I)Ljava/util/concurrent/ScheduledExecutorService;".equals(descriptor)
                    || "(ILjava/util/concurrent/ThreadFactory;)Ljava/util/concurrent/ScheduledExecutorService;".equals(descriptor))) {
                return "newScheduledThreadPool";
            }
            if ("newSingleThreadScheduledExecutor".equals(name)
                    && ("()Ljava/util/concurrent/ScheduledExecutorService;".equals(descriptor)
                    || "(Ljava/util/concurrent/ThreadFactory;)Ljava/util/concurrent/ScheduledExecutorService;".equals(descriptor))) {
                return "newSingleThreadScheduledExecutor";
            }
            if (("defaultThreadFactory".equals(name) || "privilegedThreadFactory".equals(name))
                    && "()Ljava/util/concurrent/ThreadFactory;".equals(descriptor)) {
                return "defaultThreadFactory";
            }
            return null;
        }

        private static String filesStaticHook(String name, String descriptor) {
            if ("list".equals(name) && "(Ljava/nio/file/Path;)Ljava/util/stream/Stream;".equals(descriptor)) {
                return "filesList";
            }
            if ("newDirectoryStream".equals(name)
                    && ("(Ljava/nio/file/Path;)Ljava/nio/file/DirectoryStream;".equals(descriptor)
                    || "(Ljava/nio/file/Path;Ljava/lang/String;)Ljava/nio/file/DirectoryStream;".equals(descriptor)
                    || "(Ljava/nio/file/Path;Ljava/nio/file/DirectoryStream$Filter;)Ljava/nio/file/DirectoryStream;".equals(descriptor))) {
                return "filesNewDirectoryStream";
            }
            if ("readString".equals(name)
                    && ("(Ljava/nio/file/Path;)Ljava/lang/String;".equals(descriptor)
                    || "(Ljava/nio/file/Path;Ljava/nio/charset/Charset;)Ljava/lang/String;".equals(descriptor))) {
                return "filesReadString";
            }
            if ("readAllBytes".equals(name) && "(Ljava/nio/file/Path;)[B".equals(descriptor)) {
                return "filesReadAllBytes";
            }
            if ("readAllLines".equals(name)
                    && ("(Ljava/nio/file/Path;)Ljava/util/List;".equals(descriptor)
                    || "(Ljava/nio/file/Path;Ljava/nio/charset/Charset;)Ljava/util/List;".equals(descriptor))) {
                return "filesReadAllLines";
            }
            if ("lines".equals(name)
                    && ("(Ljava/nio/file/Path;)Ljava/util/stream/Stream;".equals(descriptor)
                    || "(Ljava/nio/file/Path;Ljava/nio/charset/Charset;)Ljava/util/stream/Stream;".equals(descriptor))) {
                return "filesLines";
            }
            if ("newBufferedReader".equals(name)
                    && ("(Ljava/nio/file/Path;)Ljava/io/BufferedReader;".equals(descriptor)
                    || "(Ljava/nio/file/Path;Ljava/nio/charset/Charset;)Ljava/io/BufferedReader;".equals(descriptor))) {
                return "filesNewBufferedReader";
            }
            if ("newInputStream".equals(name)
                    && "(Ljava/nio/file/Path;[Ljava/nio/file/OpenOption;)Ljava/io/InputStream;".equals(descriptor)) {
                return "filesNewInputStream";
            }
            if ("newByteChannel".equals(name)
                    && ("(Ljava/nio/file/Path;[Ljava/nio/file/OpenOption;)Ljava/nio/channels/SeekableByteChannel;".equals(descriptor)
                    || "(Ljava/nio/file/Path;Ljava/util/Set;[Ljava/nio/file/attribute/FileAttribute;)Ljava/nio/channels/SeekableByteChannel;".equals(descriptor))) {
                return "filesNewByteChannel";
            }
            if ("writeString".equals(name)
                    && ("(Ljava/nio/file/Path;Ljava/lang/CharSequence;[Ljava/nio/file/OpenOption;)Ljava/nio/file/Path;".equals(descriptor)
                    || "(Ljava/nio/file/Path;Ljava/lang/CharSequence;Ljava/nio/charset/Charset;[Ljava/nio/file/OpenOption;)Ljava/nio/file/Path;".equals(descriptor))) {
                return "filesWriteString";
            }
            if ("write".equals(name)
                    && ("(Ljava/nio/file/Path;[B[Ljava/nio/file/OpenOption;)Ljava/nio/file/Path;".equals(descriptor)
                    || "(Ljava/nio/file/Path;Ljava/lang/Iterable;[Ljava/nio/file/OpenOption;)Ljava/nio/file/Path;".equals(descriptor)
                    || "(Ljava/nio/file/Path;Ljava/lang/Iterable;Ljava/nio/charset/Charset;[Ljava/nio/file/OpenOption;)Ljava/nio/file/Path;".equals(descriptor))) {
                return "filesWrite";
            }
            if ("newBufferedWriter".equals(name)
                    && ("(Ljava/nio/file/Path;[Ljava/nio/file/OpenOption;)Ljava/io/BufferedWriter;".equals(descriptor)
                    || "(Ljava/nio/file/Path;Ljava/nio/charset/Charset;[Ljava/nio/file/OpenOption;)Ljava/io/BufferedWriter;".equals(descriptor))) {
                return "filesNewBufferedWriter";
            }
            if ("newOutputStream".equals(name)
                    && "(Ljava/nio/file/Path;[Ljava/nio/file/OpenOption;)Ljava/io/OutputStream;".equals(descriptor)) {
                return "filesNewOutputStream";
            }
            if ("createFile".equals(name)
                    && "(Ljava/nio/file/Path;[Ljava/nio/file/attribute/FileAttribute;)Ljava/nio/file/Path;".equals(descriptor)) {
                return "filesCreateFile";
            }
            if ("createDirectory".equals(name)
                    && "(Ljava/nio/file/Path;[Ljava/nio/file/attribute/FileAttribute;)Ljava/nio/file/Path;".equals(descriptor)) {
                return "filesCreateDirectory";
            }
            if ("createDirectories".equals(name)
                    && "(Ljava/nio/file/Path;[Ljava/nio/file/attribute/FileAttribute;)Ljava/nio/file/Path;".equals(descriptor)) {
                return "filesCreateDirectories";
            }
            if ("delete".equals(name) && "(Ljava/nio/file/Path;)V".equals(descriptor)) {
                return "filesDelete";
            }
            if ("deleteIfExists".equals(name) && "(Ljava/nio/file/Path;)Z".equals(descriptor)) {
                return "filesDeleteIfExists";
            }
            if ("copy".equals(name)
                    && ("(Ljava/nio/file/Path;Ljava/nio/file/Path;[Ljava/nio/file/CopyOption;)Ljava/nio/file/Path;".equals(descriptor)
                    || "(Ljava/io/InputStream;Ljava/nio/file/Path;[Ljava/nio/file/CopyOption;)J".equals(descriptor)
                    || "(Ljava/nio/file/Path;Ljava/io/OutputStream;)J".equals(descriptor))) {
                return "filesCopy";
            }
            if ("move".equals(name)
                    && "(Ljava/nio/file/Path;Ljava/nio/file/Path;[Ljava/nio/file/CopyOption;)Ljava/nio/file/Path;".equals(descriptor)) {
                return "filesMove";
            }
            if ("getLastModifiedTime".equals(name)
                    && "(Ljava/nio/file/Path;[Ljava/nio/file/LinkOption;)Ljava/nio/file/attribute/FileTime;".equals(descriptor)) {
                return "filesGetLastModifiedTime";
            }
            return null;
        }

        private static String fileChannelStaticHook(String name, String descriptor) {
            if ("open".equals(name)
                    && ("(Ljava/nio/file/Path;[Ljava/nio/file/OpenOption;)Ljava/nio/channels/FileChannel;".equals(descriptor)
                    || "(Ljava/nio/file/Path;Ljava/util/Set;[Ljava/nio/file/attribute/FileAttribute;)Ljava/nio/channels/FileChannel;".equals(descriptor))) {
                return "fileChannelOpen";
            }
            return null;
        }

        private static String secureRandomHook(String name, String descriptor) {
            if ("nextBytes".equals(name) && "([B)V".equals(descriptor)) {
                return "secureRandomNextBytes";
            }
            if ("nextInt".equals(name) && ("()I".equals(descriptor) || "(I)I".equals(descriptor))) {
                return "secureRandomNextInt";
            }
            if ("nextLong".equals(name) && "()J".equals(descriptor)) {
                return "secureRandomNextLong";
            }
            return null;
        }

        private static String fileInstanceHook(String name, String descriptor) {
            if ("list".equals(name)
                    && ("()[Ljava/lang/String;".equals(descriptor)
                    || "(Ljava/io/FilenameFilter;)[Ljava/lang/String;".equals(descriptor))) {
                return "fileList";
            }
            if ("listFiles".equals(name)
                    && ("()[Ljava/io/File;".equals(descriptor)
                    || "(Ljava/io/FilenameFilter;)[Ljava/io/File;".equals(descriptor)
                    || "(Ljava/io/FileFilter;)[Ljava/io/File;".equals(descriptor))) {
                return "fileListFiles";
            }
            if ("createNewFile".equals(name) && "()Z".equals(descriptor)) {
                return "fileCreateNewFile";
            }
            if ("mkdir".equals(name) && "()Z".equals(descriptor)) {
                return "fileMkdir";
            }
            if ("mkdirs".equals(name) && "()Z".equals(descriptor)) {
                return "fileMkdirs";
            }
            if ("delete".equals(name) && "()Z".equals(descriptor)) {
                return "fileDelete";
            }
            if ("renameTo".equals(name) && "(Ljava/io/File;)Z".equals(descriptor)) {
                return "fileRenameTo";
            }
            if ("lastModified".equals(name) && "()J".equals(descriptor)) {
                return "fileLastModified";
            }
            return null;
        }

        private Handle rewriteLambdaHandle(Handle h) {
            int tag = h.getTag();
            String owner = h.getOwner();
            String name = h.getName();
            String desc = h.getDesc();
            if (tag == Opcodes.H_NEWINVOKESPECIAL && "<init>".equals(name)) {
                if ("java/lang/Thread".equals(owner)) {
                    return new Handle(Opcodes.H_NEWINVOKESPECIAL, REWIND_THREAD, "<init>", desc, false);
                }
                if ("java/util/concurrent/locks/ReentrantLock".equals(owner)) {
                    return new Handle(Opcodes.H_NEWINVOKESPECIAL, REWIND_LOCK, "<init>", desc, false);
                }
                if ("java/util/concurrent/locks/ReentrantReadWriteLock".equals(owner)) {
                    return new Handle(Opcodes.H_NEWINVOKESPECIAL, REWIND_RW_LOCK, "<init>", desc, false);
                }
                if ("java/util/concurrent/DelayQueue".equals(owner)) {
                    return new Handle(Opcodes.H_NEWINVOKESPECIAL, REWIND_DELAY_QUEUE, "<init>", desc, false);
                }
                if ("java/util/concurrent/PriorityBlockingQueue".equals(owner)) {
                    return new Handle(Opcodes.H_NEWINVOKESPECIAL, REWIND_PBQ, "<init>", desc, false);
                }
                if ("java/util/Timer".equals(owner)) {
                    return new Handle(Opcodes.H_NEWINVOKESPECIAL, REWIND_TIMER, "<init>", desc, false);
                }
                if ("java/util/Date".equals(owner) && "()V".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "newDate", "()Ljava/util/Date;", false);
                }
                if ("java/util/concurrent/ExecutorCompletionService".equals(owner)
                        && "(Ljava/util/concurrent/Executor;)V".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "newExecutorCompletionService",
                            "(Ljava/util/concurrent/Executor;)Ljava/util/concurrent/ExecutorCompletionService;", false);
                }
                if ("java/util/concurrent/CyclicBarrier".equals(owner)) {
                    return new Handle(Opcodes.H_NEWINVOKESPECIAL, REWIND_CYCLIC_BARRIER, "<init>", desc, false);
                }
                if ("java/util/concurrent/Phaser".equals(owner)) {
                    return new Handle(Opcodes.H_NEWINVOKESPECIAL, REWIND_PHASER, "<init>", desc, false);
                }
                if ("java/util/concurrent/CompletableFuture".equals(owner) && "()V".equals(desc)) {
                    return new Handle(Opcodes.H_NEWINVOKESPECIAL, REWIND_COMPLETABLE_FUTURE, "<init>", desc, false);
                }
                if ("java/util/concurrent/ForkJoinPool".equals(owner)) {
                    return new Handle(Opcodes.H_NEWINVOKESPECIAL, REWIND_FJP, "<init>", desc, false);
                }
                if ("java/util/concurrent/LinkedBlockingDeque".equals(owner)) {
                    return new Handle(Opcodes.H_NEWINVOKESPECIAL, REWIND_LBD, "<init>", desc, false);
                }
                if ("java/util/Random".equals(owner)) {
                    if ("()V".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "newRandom", "()Ljava/util/Random;", false);
                    }
                    if ("(J)V".equals(desc)) {
                        return new Handle(Opcodes.H_NEWINVOKESPECIAL, REWIND_RANDOM, "<init>", desc, false);
                    }
                }
                if ("java/util/concurrent/SubmissionPublisher".equals(owner) && "()V".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "newSubmissionPublisher",
                            "()Ljava/util/concurrent/SubmissionPublisher;", false);
                }
                String mappedCtor = TYPE_REWRITES.get(owner);
                if (mappedCtor != null && !"java/util/concurrent/CompletableFuture".equals(owner)) {
                    return new Handle(Opcodes.H_NEWINVOKESPECIAL, mappedCtor, "<init>", desc, false);
                }
            }
            if (tag == Opcodes.H_INVOKESTATIC) {
                if ("java/lang/Thread".equals(owner)) {
                    if ("onSpinWait".equals(name) && "()V".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "onSpinWait", "()V", false);
                    }
                    if ("holdsLock".equals(name) && "(Ljava/lang/Object;)Z".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "threadHoldsLock", "(Ljava/lang/Object;)Z", false);
                    }
                    if ("startVirtualThread".equals(name) && "(Ljava/lang/Runnable;)Ljava/lang/Thread;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "startVirtualThread", desc, false);
                    }
                }
                if ("java/lang/System".equals(owner)) {
                    if ("nanoTime".equals(name) && "()J".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "nanoTime", "()J", false);
                    }
                    if ("currentTimeMillis".equals(name) && "()J".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "currentTimeMillis", "()J", false);
                    }
                    if ("identityHashCode".equals(name) && "(Ljava/lang/Object;)I".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "identityHashCode", desc, false);
                    }
                    if ("getenv".equals(name)
                            && ("(Ljava/lang/String;)Ljava/lang/String;".equals(desc) || "()Ljava/util/Map;".equals(desc))) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "getenv", desc, false);
                    }
                    if ("getProperty".equals(name)
                            && ("(Ljava/lang/String;)Ljava/lang/String;".equals(desc)
                            || "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;".equals(desc))) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "getProperty", desc, false);
                    }
                    if ("getProperties".equals(name) && "()Ljava/util/Properties;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "getProperties", desc, false);
                    }
                }
                String timeNowHook = javaTimeNowHook(owner, name, desc);
                if (timeNowHook != null) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, timeNowHook, desc, false);
                }
                if ("java/util/concurrent/Executors".equals(owner)) {
                    String hook = executorsStaticHook(name, desc);
                    if (hook != null) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, hook, desc, false);
                    }
                }
                if ("java/time/Clock".equals(owner)) {
                    if ("systemUTC".equals(name) && "()Ljava/time/Clock;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "clockSystemUTC", "()Ljava/time/Clock;", false);
                    }
                    if ("systemDefaultZone".equals(name) && "()Ljava/time/Clock;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "clockSystemDefaultZone", "()Ljava/time/Clock;", false);
                    }
                    if ("system".equals(name) && "(Ljava/time/ZoneId;)Ljava/time/Clock;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "clockSystem", "(Ljava/time/ZoneId;)Ljava/time/Clock;", false);
                    }
                }
                if ("java/time/ZoneId".equals(owner) && "systemDefault".equals(name) && "()Ljava/time/ZoneId;".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "zoneIdSystemDefault", "()Ljava/time/ZoneId;", false);
                }
                if ("java/util/TimeZone".equals(owner) && "getDefault".equals(name) && "()Ljava/util/TimeZone;".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "timeZoneGetDefault", "()Ljava/util/TimeZone;", false);
                }
                if ("java/util/Locale".equals(owner) && "getDefault".equals(name) && "()Ljava/util/Locale;".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "localeGetDefault", "()Ljava/util/Locale;", false);
                }
                if ("java/util/Calendar".equals(owner) && "getInstance".equals(name)
                        && isCalendarGetInstanceDesc(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "calendarGetInstance", desc, false);
                }
                if ("java/lang/Math".equals(owner) && "random".equals(name) && "()D".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "mathRandom", "()D", false);
                }
                if ("java/util/UUID".equals(owner) && "randomUUID".equals(name) && "()Ljava/util/UUID;".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "uuidRandomUUID", "()Ljava/util/UUID;", false);
                }
                if ("java/util/Objects".equals(owner)) {
                    if ("hashCode".equals(name) && "(Ljava/lang/Object;)I".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "objectHashCode", desc, false);
                    }
                    if ("hash".equals(name) && "([Ljava/lang/Object;)I".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "objectsHash", desc, false);
                    }
                }
                if ("java/util/Arrays".equals(owner) && "hashCode".equals(name) && "([Ljava/lang/Object;)I".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "arraysHashCode", desc, false);
                }
                if ("java/util/concurrent/ForkJoinPool".equals(owner)
                        && "commonPool".equals(name)
                        && "()Ljava/util/concurrent/ForkJoinPool;".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "forkJoinCommonPool", desc, false);
                }
                if ("java/util/concurrent/CompletableFuture".equals(owner)) {
                    if ("anyOf".equals(name)
                            && "([Ljava/util/concurrent/CompletableFuture;)Ljava/util/concurrent/CompletableFuture;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "cfAnyOf", desc, false);
                    }
                    if ("allOf".equals(name)
                            && "([Ljava/util/concurrent/CompletableFuture;)Ljava/util/concurrent/CompletableFuture;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "cfAllOf", desc, false);
                    }
                    if ("runAsync".equals(name)
                            && ("(Ljava/lang/Runnable;)Ljava/util/concurrent/CompletableFuture;".equals(desc)
                            || "(Ljava/lang/Runnable;Ljava/util/concurrent/Executor;)Ljava/util/concurrent/CompletableFuture;".equals(desc))) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "cfRunAsync", desc, false);
                    }
                    if ("supplyAsync".equals(name)
                            && ("(Ljava/util/function/Supplier;)Ljava/util/concurrent/CompletableFuture;".equals(desc)
                            || "(Ljava/util/function/Supplier;Ljava/util/concurrent/Executor;)Ljava/util/concurrent/CompletableFuture;".equals(desc))) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "cfSupplyAsync", desc, false);
                    }
                    if ("delayedExecutor".equals(name)
                            && ("(JLjava/util/concurrent/TimeUnit;)Ljava/util/concurrent/Executor;".equals(desc)
                            || "(JLjava/util/concurrent/TimeUnit;Ljava/util/concurrent/Executor;)Ljava/util/concurrent/Executor;".equals(desc))) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "delayedExecutor", desc, false);
                    }
                }
                if ("java/lang/ref/Cleaner".equals(owner)
                        && "create".equals(name)
                        && ("()Ljava/lang/ref/Cleaner;".equals(desc)
                        || "(Ljava/util/concurrent/ThreadFactory;)Ljava/lang/ref/Cleaner;".equals(desc))) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "cleanerCreate", desc, false);
                }
                if ("java/nio/file/Files".equals(owner)) {
                    String fsHook = filesStaticHook(name, desc);
                    if (fsHook != null) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, fsHook, desc, false);
                    }
                }
                if ("java/nio/channels/FileChannel".equals(owner)) {
                    String fcHook = fileChannelStaticHook(name, desc);
                    if (fcHook != null) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, fcHook, desc, false);
                    }
                }
            }
            if (tag == Opcodes.H_INVOKEVIRTUAL) {
                if ("java/lang/Thread".equals(owner) || REWIND_THREAD.equals(owner)) {
                    if ("isAlive".equals(name) && "()Z".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "threadIsAlive", "(Ljava/lang/Thread;)Z", false);
                    }
                    if ("isVirtual".equals(name) && "()Z".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "threadIsVirtual", "(Ljava/lang/Thread;)Z", false);
                    }
                    if ("getState".equals(name) && "()Ljava/lang/Thread$State;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "threadGetState", "(Ljava/lang/Thread;)Ljava/lang/Thread$State;", false);
                    }
                    if (("getId".equals(name) || "threadId".equals(name)) && "()J".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "threadGetId", "(Ljava/lang/Thread;)J", false);
                    }
                }
                if ("hashCode".equals(name) && "()I".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "objectHashCode", "(Ljava/lang/Object;)I", false);
                }
                if ("java/lang/reflect/Method".equals(owner)
                        && "invoke".equals(name)
                        && "(Ljava/lang/Object;[Ljava/lang/Object;)Ljava/lang/Object;".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "methodInvoke",
                            "(Ljava/lang/reflect/Method;Ljava/lang/Object;[Ljava/lang/Object;)Ljava/lang/Object;", false);
                }
                if (fieldMetaCache.isSecureRandomClass(loader, owner)) {
                    String srHook = secureRandomHook(name, desc);
                    if (srHook != null) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, srHook,
                                "(Ljava/security/SecureRandom;" + desc.substring(1), false);
                    }
                }
                if ("java/lang/Runtime".equals(owner) && "availableProcessors".equals(name) && "()I".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "availableProcessors", "(Ljava/lang/Runtime;)I", false);
                }
                if ("java/util/concurrent/CompletableFuture".equals(owner)) {
                    if ("get".equals(name) && "()Ljava/lang/Object;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "cfGet",
                                "(Ljava/util/concurrent/CompletableFuture;)Ljava/lang/Object;", false);
                    }
                    if ("join".equals(name) && "()Ljava/lang/Object;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "cfJoin",
                                "(Ljava/util/concurrent/CompletableFuture;)Ljava/lang/Object;", false);
                    }
                }
                if ("fork".equals(name) && "()Ljava/util/concurrent/ForkJoinTask;".equals(desc)
                        && (FORK_JOIN_TASK_OWNERS.contains(owner) || fieldMetaCache.isForkJoinTaskClass(loader, owner))) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "forkJoinTaskFork",
                            "(Ljava/util/concurrent/ForkJoinTask;)Ljava/util/concurrent/ForkJoinTask;", false);
                }
                if ("join".equals(name) && "()Ljava/lang/Object;".equals(desc)
                        && (FORK_JOIN_TASK_OWNERS.contains(owner) || fieldMetaCache.isForkJoinTaskClass(loader, owner))) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "forkJoinTaskJoin",
                            "(Ljava/util/concurrent/ForkJoinTask;)Ljava/lang/Object;", false);
                }
                if (FUTURE_CONCRETE_OWNERS.contains(owner)
                        && "get".equals(name) && "()Ljava/lang/Object;".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "futureGet",
                            "(Ljava/util/concurrent/Future;)Ljava/lang/Object;", false);
                }
                if ("java/util/TimerTask".equals(owner)) {
                    if ("cancel".equals(name) && "()Z".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "timerTaskCancel",
                                "(Ljava/util/TimerTask;)Z", false);
                    }
                    if ("scheduledExecutionTime".equals(name) && "()J".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "timerTaskScheduledExecutionTime",
                                "(Ljava/util/TimerTask;)J", false);
                    }
                }
                if (("java/util/concurrent/Phaser".equals(owner) || REWIND_PHASER.equals(owner))
                        && "getPhase".equals(name) && "()I".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "phaserGetPhase",
                            "(Ljava/util/concurrent/Phaser;)I", false);
                }
                if ("java/io/File".equals(owner)) {
                    String fileHook = fileInstanceHook(name, desc);
                    if (fileHook != null) {
                        String hookDesc = "(Ljava/io/File;" + desc.substring(1);
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, fileHook, hookDesc, false);
                    }
                }
                if ("java/net/Socket".equals(owner)) {
                    if ("bind".equals(name) && "(Ljava/net/SocketAddress;)V".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "socketBind",
                                "(Ljava/net/Socket;Ljava/net/SocketAddress;)V", false);
                    }
                    if ("getInputStream".equals(name) && "()Ljava/io/InputStream;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "socketGetInputStream",
                                "(Ljava/net/Socket;)Ljava/io/InputStream;", false);
                    }
                }
                if (("java/net/ServerSocket".equals(owner) || REWIND_SERVER_SOCKET.equals(owner))
                        && "bind".equals(name)) {
                    if ("(Ljava/net/SocketAddress;)V".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "serverSocketBind",
                                "(Ljava/net/ServerSocket;Ljava/net/SocketAddress;)V", false);
                    }
                    if ("(Ljava/net/SocketAddress;I)V".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "serverSocketBind",
                                "(Ljava/net/ServerSocket;Ljava/net/SocketAddress;I)V", false);
                    }
                }
                if ("java/nio/channels/ServerSocketChannel".equals(owner) && "bind".equals(name)) {
                    if ("(Ljava/net/SocketAddress;)Ljava/nio/channels/ServerSocketChannel;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "serverSocketChannelBind",
                                "(Ljava/nio/channels/ServerSocketChannel;Ljava/net/SocketAddress;)Ljava/nio/channels/ServerSocketChannel;", false);
                    }
                    if ("(Ljava/net/SocketAddress;I)Ljava/nio/channels/ServerSocketChannel;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "serverSocketChannelBind",
                                "(Ljava/nio/channels/ServerSocketChannel;Ljava/net/SocketAddress;I)Ljava/nio/channels/ServerSocketChannel;", false);
                    }
                }
                if ("java/nio/channels/SocketChannel".equals(owner)) {
                    if ("bind".equals(name) && "(Ljava/net/SocketAddress;)Ljava/nio/channels/SocketChannel;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "socketChannelBind",
                                "(Ljava/nio/channels/SocketChannel;Ljava/net/SocketAddress;)Ljava/nio/channels/SocketChannel;", false);
                    }
                    if ("read".equals(name) && "(Ljava/nio/ByteBuffer;)I".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "socketChannelRead",
                                "(Ljava/nio/channels/SocketChannel;Ljava/nio/ByteBuffer;)I", false);
                    }
                }
                if ("java/nio/channels/DatagramChannel".equals(owner) && "bind".equals(name)
                        && "(Ljava/net/SocketAddress;)Ljava/nio/channels/DatagramChannel;".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "datagramChannelBind",
                            "(Ljava/nio/channels/DatagramChannel;Ljava/net/SocketAddress;)Ljava/nio/channels/DatagramChannel;", false);
                }
                if (fieldMetaCache.isReferenceQueueClass(loader, owner) && "remove".equals(name)) {
                    if ("()Ljava/lang/ref/Reference;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "referenceQueueRemove",
                                "(Ljava/lang/ref/ReferenceQueue;)Ljava/lang/ref/Reference;", false);
                    }
                    if ("(J)Ljava/lang/ref/Reference;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "referenceQueueRemove",
                                "(Ljava/lang/ref/ReferenceQueue;J)Ljava/lang/ref/Reference;", false);
                    }
                }
            }
            if (tag == Opcodes.H_INVOKEINTERFACE
                    && ("java/lang/Thread$Builder".equals(owner)
                    || "java/lang/Thread$Builder$OfVirtual".equals(owner)
                    || "java/lang/Thread$Builder$OfPlatform".equals(owner))) {
                if ("start".equals(name) && "(Ljava/lang/Runnable;)Ljava/lang/Thread;".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "builderStart",
                            "(Ljava/lang/Object;Ljava/lang/Runnable;)Ljava/lang/Thread;", false);
                }
                if ("unstarted".equals(name) && "(Ljava/lang/Runnable;)Ljava/lang/Thread;".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "builderUnstarted",
                            "(Ljava/lang/Object;Ljava/lang/Runnable;)Ljava/lang/Thread;", false);
                }
                if ("factory".equals(name) && "()Ljava/util/concurrent/ThreadFactory;".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "builderFactory",
                            "(Ljava/lang/Object;)Ljava/util/concurrent/ThreadFactory;", false);
                }
            }
            if (tag == Opcodes.H_INVOKEINTERFACE && FUTURE_INTERFACE_OWNERS.contains(owner)
                    && "get".equals(name) && "()Ljava/lang/Object;".equals(desc)) {
                return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "futureGet",
                        "(Ljava/util/concurrent/Future;)Ljava/lang/Object;", false);
            }
            if (tag == Opcodes.H_INVOKEINTERFACE && "hashCode".equals(name) && "()I".equals(desc)) {
                return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "objectHashCode", "(Ljava/lang/Object;)I", false);
            }
            return h;
        }

        @Override
        public void visitMethodInsn(int opcode, String owner, String name, String descriptor, boolean isInterface) {
            if (!isClinit && shouldEmitRewindLocSet(opcode, owner, name, descriptor)) {
                emitRewindLocSet();
            }

            // Constructor rewrites (also active in <clinit> and <init>)
            if (opcode == Opcodes.INVOKESPECIAL && "<init>".equals(name)) {
                if ("java/util/Date".equals(owner) && "()V".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "currentTimeMillis", "()J", false);
                    super.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/Date", "<init>", "(J)V", false);
                    return;
                }
                if ("java/util/concurrent/ExecutorCompletionService".equals(owner)
                        && "(Ljava/util/concurrent/Executor;)V".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "newLinkedBlockingQueue",
                            "()Ljava/util/concurrent/BlockingQueue;", false);
                    super.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/concurrent/ExecutorCompletionService",
                            "<init>", "(Ljava/util/concurrent/Executor;Ljava/util/concurrent/BlockingQueue;)V", false);
                    return;
                }
                if ("java/util/concurrent/SubmissionPublisher".equals(owner) && "()V".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "forkJoinCommonPool",
                            "()Ljava/util/concurrent/ForkJoinPool;", false);
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/concurrent/Flow",
                            "defaultBufferSize", "()I", false);
                    super.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/concurrent/SubmissionPublisher",
                            "<init>", "(Ljava/util/concurrent/Executor;I)V", false);
                    return;
                }
                String rewritten = TYPE_REWRITES.get(owner);
                if (rewritten != null) {
                    super.visitMethodInsn(opcode, rewritten, name, descriptor, false);
                    return;
                }
                if ("java/util/Random".equals(owner) && ("()V".equals(descriptor) || "(J)V".equals(descriptor))) {
                    super.visitMethodInsn(opcode, REWIND_RANDOM, name, descriptor, false);
                    return;
                }
            }

            // Executors factory rewrites
            if (opcode == Opcodes.INVOKESTATIC && "java/util/concurrent/Executors".equals(owner)) {
                String hook = executorsStaticHook(name, descriptor);
                if (hook != null) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, hook, descriptor, false);
                    return;
                }
            }

            // Virtual System.nanoTime / currentTimeMillis / identityHashCode / getenv / getProperty* (also active in <clinit>)
            if (opcode == Opcodes.INVOKESTATIC && "java/lang/System".equals(owner)) {
                if ("nanoTime".equals(name) && "()J".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "nanoTime", "()J", false);
                    return;
                }
                if ("currentTimeMillis".equals(name) && "()J".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "currentTimeMillis", "()J", false);
                    return;
                }
                if ("identityHashCode".equals(name) && "(Ljava/lang/Object;)I".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "identityHashCode", "(Ljava/lang/Object;)I", false);
                    return;
                }
                if ("getenv".equals(name)
                        && ("(Ljava/lang/String;)Ljava/lang/String;".equals(descriptor)
                        || "()Ljava/util/Map;".equals(descriptor))) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "getenv", descriptor, false);
                    return;
                }
                if ("getProperty".equals(name)
                        && ("(Ljava/lang/String;)Ljava/lang/String;".equals(descriptor)
                        || "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;".equals(descriptor))) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "getProperty", descriptor, false);
                    return;
                }
                if ("getProperties".equals(name) && "()Ljava/util/Properties;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "getProperties", descriptor, false);
                    return;
                }
            }

            // Virtual java.time.Instant, LocalDate*, OffsetDateTime, ZonedDateTime & Clock (also active in <clinit>)
            if (opcode == Opcodes.INVOKESTATIC) {
                String timeNowHook = javaTimeNowHook(owner, name, descriptor);
                if (timeNowHook != null) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, timeNowHook, descriptor, false);
                    return;
                }
            }
            if (opcode == Opcodes.INVOKESTATIC && "java/time/Clock".equals(owner)) {
                if ("systemUTC".equals(name) && "()Ljava/time/Clock;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "clockSystemUTC", "()Ljava/time/Clock;", false);
                    return;
                }
                if ("systemDefaultZone".equals(name) && "()Ljava/time/Clock;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "clockSystemDefaultZone", "()Ljava/time/Clock;", false);
                    return;
                }
                if ("system".equals(name) && "(Ljava/time/ZoneId;)Ljava/time/Clock;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "clockSystem", "(Ljava/time/ZoneId;)Ljava/time/Clock;", false);
                    return;
                }
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/lang/Runtime".equals(owner)
                    && "availableProcessors".equals(name) && "()I".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "availableProcessors", "(Ljava/lang/Runtime;)I", false);
                return;
            }
            if (opcode == Opcodes.INVOKESTATIC && "java/time/ZoneId".equals(owner)
                    && "systemDefault".equals(name) && "()Ljava/time/ZoneId;".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "zoneIdSystemDefault", "()Ljava/time/ZoneId;", false);
                return;
            }
            if (opcode == Opcodes.INVOKESTATIC && "java/util/TimeZone".equals(owner)
                    && "getDefault".equals(name) && "()Ljava/util/TimeZone;".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "timeZoneGetDefault", "()Ljava/util/TimeZone;", false);
                return;
            }
            if (opcode == Opcodes.INVOKESTATIC && "java/util/Locale".equals(owner)
                    && "getDefault".equals(name) && "()Ljava/util/Locale;".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "localeGetDefault", "()Ljava/util/Locale;", false);
                return;
            }
            if (opcode == Opcodes.INVOKESTATIC && "java/util/Calendar".equals(owner)
                    && "getInstance".equals(name) && isCalendarGetInstanceDesc(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "calendarGetInstance", descriptor, false);
                return;
            }

            // Cleaner.create() / create(ThreadFactory) / register(Object, Runnable)
            if ("java/lang/ref/Cleaner".equals(owner)) {
                if (opcode == Opcodes.INVOKESTATIC && "create".equals(name)
                        && ("()Ljava/lang/ref/Cleaner;".equals(descriptor)
                        || "(Ljava/util/concurrent/ThreadFactory;)Ljava/lang/ref/Cleaner;".equals(descriptor))) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "cleanerCreate", descriptor, false);
                    return;
                }
                if (opcode == Opcodes.INVOKEVIRTUAL && "register".equals(name)
                        && "(Ljava/lang/Object;Ljava/lang/Runnable;)Ljava/lang/ref/Cleaner$Cleanable;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "cleanerRegister",
                            "(Ljava/lang/ref/Cleaner;Ljava/lang/Object;Ljava/lang/Runnable;)Ljava/lang/ref/Cleaner$Cleanable;",
                            false);
                    return;
                }
            }

            // ForkJoinPool.commonPool() -> cooperative shared RewindForkJoinPool
            if (opcode == Opcodes.INVOKESTATIC && "java/util/concurrent/ForkJoinPool".equals(owner)
                    && "commonPool".equals(name) && "()Ljava/util/concurrent/ForkJoinPool;".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "forkJoinCommonPool", descriptor, false);
                return;
            }

            // CompletableFuture combinators & async factories -> cooperative
            if (opcode == Opcodes.INVOKESTATIC && "java/util/concurrent/CompletableFuture".equals(owner)) {
                if ("anyOf".equals(name)
                        && "([Ljava/util/concurrent/CompletableFuture;)Ljava/util/concurrent/CompletableFuture;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "cfAnyOf", descriptor, false);
                    return;
                }
                if ("allOf".equals(name)
                        && "([Ljava/util/concurrent/CompletableFuture;)Ljava/util/concurrent/CompletableFuture;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "cfAllOf", descriptor, false);
                    return;
                }
                if ("runAsync".equals(name)
                        && ("(Ljava/lang/Runnable;)Ljava/util/concurrent/CompletableFuture;".equals(descriptor)
                        || "(Ljava/lang/Runnable;Ljava/util/concurrent/Executor;)Ljava/util/concurrent/CompletableFuture;".equals(descriptor))) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "cfRunAsync", descriptor, false);
                    return;
                }
                if ("supplyAsync".equals(name)
                        && ("(Ljava/util/function/Supplier;)Ljava/util/concurrent/CompletableFuture;".equals(descriptor)
                        || "(Ljava/util/function/Supplier;Ljava/util/concurrent/Executor;)Ljava/util/concurrent/CompletableFuture;".equals(descriptor))) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "cfSupplyAsync", descriptor, false);
                    return;
                }
                if ("delayedExecutor".equals(name)
                        && ("(JLjava/util/concurrent/TimeUnit;)Ljava/util/concurrent/Executor;".equals(descriptor)
                        || "(JLjava/util/concurrent/TimeUnit;Ljava/util/concurrent/Executor;)Ljava/util/concurrent/Executor;".equals(descriptor))) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "delayedExecutor", descriptor, false);
                    return;
                }
            }

            // Thread.getId / Thread.threadId & consistent Object.hashCode (also active in <clinit>)
            if (opcode == Opcodes.INVOKEVIRTUAL
                    && ("getId".equals(name) || "threadId".equals(name))
                    && "()J".equals(descriptor)
                    && fieldMetaCache.isThreadClass(loader, owner)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadGetId", "(Ljava/lang/Thread;)J", false);
                return;
            }
            if ("hashCode".equals(name) && "()I".equals(descriptor)) {
                if (opcode == Opcodes.INVOKEVIRTUAL || opcode == Opcodes.INVOKEINTERFACE) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "objectHashCode", "(Ljava/lang/Object;)I", false);
                    return;
                }
                if (opcode == Opcodes.INVOKESPECIAL && "java/lang/Object".equals(owner)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "identityHashCode", "(Ljava/lang/Object;)I", false);
                    return;
                }
            }

            // Reflective Method.invoke (also active in <clinit>)
            if (opcode == Opcodes.INVOKEVIRTUAL
                    && "java/lang/reflect/Method".equals(owner)
                    && "invoke".equals(name)
                    && "(Ljava/lang/Object;[Ljava/lang/Object;)Ljava/lang/Object;".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "methodInvoke",
                        "(Ljava/lang/reflect/Method;Ljava/lang/Object;[Ljava/lang/Object;)Ljava/lang/Object;", false);
                return;
            }

            // --seed-entropy (UUID.randomUUID & SecureRandom) (also active in <clinit>)
            if (opcode == Opcodes.INVOKESTATIC && "java/util/UUID".equals(owner)
                    && "randomUUID".equals(name) && "()Ljava/util/UUID;".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "uuidRandomUUID", "()Ljava/util/UUID;", false);
                return;
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && fieldMetaCache.isSecureRandomClass(loader, owner)) {
                String srHook = secureRandomHook(name, descriptor);
                if (srHook != null) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, srHook,
                            "(Ljava/security/SecureRandom;" + descriptor.substring(1), false);
                    return;
                }
            }

            // Deterministic Objects.hashCode / Objects.hash / Arrays.hashCode (also active in <clinit>)
            if (opcode == Opcodes.INVOKESTATIC) {
                if ("java/util/Objects".equals(owner)) {
                    if ("hashCode".equals(name) && "(Ljava/lang/Object;)I".equals(descriptor)) {
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "objectHashCode", descriptor, false);
                        return;
                    }
                    if ("hash".equals(name) && "([Ljava/lang/Object;)I".equals(descriptor)) {
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "objectsHash", descriptor, false);
                        return;
                    }
                }
                if ("java/util/Arrays".equals(owner)
                        && "hashCode".equals(name) && "([Ljava/lang/Object;)I".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "arraysHashCode", descriptor, false);
                    return;
                }
            }

            if (tryRewriteParallelStreams(opcode, owner, name, descriptor)
                    || tryRewriteCollectionShuffle(opcode, owner, name, descriptor)) {
                return;
            }

            if (isClinit) {
                if (tryRewriteFilesystem(opcode, owner, name, descriptor)
                        || tryRewriteExternalIo(opcode, owner, name, descriptor, isInterface)) {
                    return;
                }
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                return;
            }

            // Duration.compareTo -> fragile assert timing comparison
            if (opcode == Opcodes.INVOKEVIRTUAL
                    && "java/time/Duration".equals(owner)
                    && "compareTo".equals(name)
                    && "(Ljava/time/Duration;)I".equals(descriptor)) {
                emitRewindLocSet();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "durationCompareTo",
                        "(Ljava/time/Duration;Ljava/time/Duration;)I", false);
                return;
            }

            if (tryRewriteMapCheckThenAct(opcode, owner, name, descriptor)) {
                return;
            }

            // Object.wait / notify / notifyAll (both INVOKEVIRTUAL and INVOKEINTERFACE)
            if (opcode == Opcodes.INVOKEVIRTUAL || opcode == Opcodes.INVOKEINTERFACE) {
                if ("wait".equals(name)) {
                    if ("()V".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "objectWait", "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
                        return;
                    }
                    if ("(J)V".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "objectWait", "(Ljava/lang/Object;JLjava/lang/String;I)V", false);
                        return;
                    }
                    if ("(JI)V".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "objectWait", "(Ljava/lang/Object;JILjava/lang/String;I)V", false);
                        return;
                    }
                }
                if ("notify".equals(name) && "()V".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "objectNotify", "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
                    return;
                }
                if ("notifyAll".equals(name) && "()V".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "objectNotifyAll", "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
                    return;
                }
            }

            // CompletableFuture.get() / get(long, TimeUnit) / join() -> cooperative parking
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/util/concurrent/CompletableFuture".equals(owner)) {
                if ("get".equals(name) && "()Ljava/lang/Object;".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "cfGet",
                            "(Ljava/util/concurrent/CompletableFuture;Ljava/lang/String;I)Ljava/lang/Object;", false);
                    return;
                }
                if ("get".equals(name) && "(JLjava/util/concurrent/TimeUnit;)Ljava/lang/Object;".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "cfGet",
                            "(Ljava/util/concurrent/CompletableFuture;JLjava/util/concurrent/TimeUnit;Ljava/lang/String;I)Ljava/lang/Object;", false);
                    return;
                }
                if ("join".equals(name) && "()Ljava/lang/Object;".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "cfJoin",
                            "(Ljava/util/concurrent/CompletableFuture;Ljava/lang/String;I)Ljava/lang/Object;", false);
                    return;
                }
            }

            // ForkJoinTask.fork() / join() -> cooperative ForkJoin execution & parking
            if (opcode == Opcodes.INVOKEVIRTUAL) {
                if ("fork".equals(name) && "()Ljava/util/concurrent/ForkJoinTask;".equals(descriptor)
                        && (FORK_JOIN_TASK_OWNERS.contains(owner) || fieldMetaCache.isForkJoinTaskClass(loader, owner))) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "forkJoinTaskFork",
                            "(Ljava/util/concurrent/ForkJoinTask;)Ljava/util/concurrent/ForkJoinTask;", false);
                    return;
                }
                if ("join".equals(name) && "()Ljava/lang/Object;".equals(descriptor)
                        && (FORK_JOIN_TASK_OWNERS.contains(owner) || fieldMetaCache.isForkJoinTaskClass(loader, owner))) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "forkJoinTaskJoin",
                            "(Ljava/util/concurrent/ForkJoinTask;Ljava/lang/String;I)Ljava/lang/Object;", false);
                    return;
                }
            }

            // Future.get() / Future.get(long, TimeUnit) / FutureTask.get(...) -> cooperative parking
            if ((opcode == Opcodes.INVOKEINTERFACE && FUTURE_INTERFACE_OWNERS.contains(owner))
                    || (opcode == Opcodes.INVOKEVIRTUAL && FUTURE_CONCRETE_OWNERS.contains(owner))) {
                if ("get".equals(name) && "()Ljava/lang/Object;".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "futureGet",
                            "(Ljava/util/concurrent/Future;Ljava/lang/String;I)Ljava/lang/Object;", false);
                    return;
                }
                if ("get".equals(name) && "(JLjava/util/concurrent/TimeUnit;)Ljava/lang/Object;".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "futureGet",
                            "(Ljava/util/concurrent/Future;JLjava/util/concurrent/TimeUnit;Ljava/lang/String;I)Ljava/lang/Object;", false);
                    return;
                }
            }

            // ReentrantLock / Semaphore final query methods
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/util/concurrent/locks/ReentrantLock".equals(owner)) {
                if ("hasQueuedThreads".equals(name) && "()Z".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "lockHasQueuedThreads", "(Ljava/util/concurrent/locks/ReentrantLock;)Z", false);
                    return;
                }
                if ("hasQueuedThread".equals(name) && "(Ljava/lang/Thread;)Z".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "lockHasQueuedThread", "(Ljava/util/concurrent/locks/ReentrantLock;Ljava/lang/Thread;)Z", false);
                    return;
                }
                if ("getQueueLength".equals(name) && "()I".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "lockGetQueueLength", "(Ljava/util/concurrent/locks/ReentrantLock;)I", false);
                    return;
                }
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/util/concurrent/Semaphore".equals(owner)) {
                if ("hasQueuedThreads".equals(name) && "()Z".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "semaphoreHasQueuedThreads", "(Ljava/util/concurrent/Semaphore;)Z", false);
                    return;
                }
                if ("getQueueLength".equals(name) && "()I".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "semaphoreGetQueueLength", "(Ljava/util/concurrent/Semaphore;)I", false);
                    return;
                }
            }
            if ((opcode == Opcodes.INVOKEVIRTUAL || opcode == Opcodes.INVOKESPECIAL)
                    && "getPhase".equals(name) && "()I".equals(descriptor)
                    && fieldMetaCache.isPhaserClass(loader, owner)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "phaserGetPhase", "(Ljava/util/concurrent/Phaser;)I", false);
                return;
            }
            if ((opcode == Opcodes.INVOKEVIRTUAL || opcode == Opcodes.INVOKESPECIAL)
                    && "remove".equals(name)
                    && fieldMetaCache.isReferenceQueueClass(loader, owner)) {
                String hookName = (opcode == Opcodes.INVOKESPECIAL)
                        ? "referenceQueueRemoveSuper"
                        : "referenceQueueRemove";
                if ("()Ljava/lang/ref/Reference;".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, hookName,
                            "(Ljava/lang/ref/ReferenceQueue;Ljava/lang/String;I)Ljava/lang/ref/Reference;", false);
                    return;
                }
                if ("(J)Ljava/lang/ref/Reference;".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, hookName,
                            "(Ljava/lang/ref/ReferenceQueue;JLjava/lang/String;I)Ljava/lang/ref/Reference;", false);
                    return;
                }
            }

            // Thread.join / Thread.isAlive / Thread.interrupt / Thread.isVirtual / Thread.getState (on Thread or subclass)
            if (opcode == Opcodes.INVOKEVIRTUAL && fieldMetaCache.isThreadClass(loader, owner)) {
                if ("join".equals(name)
                        && ("()V".equals(descriptor) || "(J)V".equals(descriptor) || "(JI)V".equals(descriptor))) {
                    pushFileLine();
                    String hookDesc = "(" + "Ljava/lang/Thread;" + descriptor.substring(1, descriptor.indexOf(')')) + "Ljava/lang/String;I)V";
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadJoin", hookDesc, false);
                    return;
                }
                if ("isAlive".equals(name) && "()Z".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadIsAlive", "(Ljava/lang/Thread;)Z", false);
                    return;
                }
                if ("interrupt".equals(name) && "()V".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadInterrupt", "(Ljava/lang/Thread;)V", false);
                    return;
                }
                if ("isVirtual".equals(name) && "()Z".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadIsVirtual", "(Ljava/lang/Thread;)Z", false);
                    return;
                }
                if ("getState".equals(name) && "()Ljava/lang/Thread$State;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadGetState", "(Ljava/lang/Thread;)Ljava/lang/Thread$State;", false);
                    return;
                }
            }

            // TimerTask.cancel / TimerTask.scheduledExecutionTime (on TimerTask or subclass)
            if (opcode == Opcodes.INVOKEVIRTUAL && fieldMetaCache.isTimerTaskClass(loader, owner)) {
                if ("cancel".equals(name) && "()Z".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "timerTaskCancel", "(Ljava/util/TimerTask;)Z", false);
                    return;
                }
                if ("scheduledExecutionTime".equals(name) && "()J".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "timerTaskScheduledExecutionTime", "(Ljava/util/TimerTask;)J", false);
                    return;
                }
            }

            // Thread.Builder (Java 21+) start / unstarted / factory
            if (opcode == Opcodes.INVOKEINTERFACE
                    && ("java/lang/Thread$Builder".equals(owner)
                    || "java/lang/Thread$Builder$OfVirtual".equals(owner)
                    || "java/lang/Thread$Builder$OfPlatform".equals(owner))) {
                if ("start".equals(name) && "(Ljava/lang/Runnable;)Ljava/lang/Thread;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "builderStart",
                            "(Ljava/lang/Object;Ljava/lang/Runnable;)Ljava/lang/Thread;", false);
                    return;
                }
                if ("unstarted".equals(name) && "(Ljava/lang/Runnable;)Ljava/lang/Thread;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "builderUnstarted",
                            "(Ljava/lang/Object;Ljava/lang/Runnable;)Ljava/lang/Thread;", false);
                    return;
                }
                if ("factory".equals(name) && "()Ljava/util/concurrent/ThreadFactory;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "builderFactory",
                            "(Ljava/lang/Object;)Ljava/util/concurrent/ThreadFactory;", false);
                    return;
                }
            }

            // TimeUnit.sleep / timedJoin / timedWait
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/util/concurrent/TimeUnit".equals(owner)) {
                if ("sleep".equals(name) && "(J)V".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "timeUnitSleep", "(Ljava/util/concurrent/TimeUnit;JLjava/lang/String;I)V", false);
                    return;
                }
                if ("timedJoin".equals(name) && "(Ljava/lang/Thread;J)V".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "timeUnitTimedJoin", "(Ljava/util/concurrent/TimeUnit;Ljava/lang/Thread;JLjava/lang/String;I)V", false);
                    return;
                }
                if ("timedWait".equals(name) && "(Ljava/lang/Object;J)V".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "timeUnitTimedWait", "(Ljava/util/concurrent/TimeUnit;Ljava/lang/Object;JLjava/lang/String;I)V", false);
                    return;
                }
            }

            // Thread.sleep / Thread.yield / Thread.onSpinWait / Thread.holdsLock
            if (opcode == Opcodes.INVOKESTATIC && "java/lang/Thread".equals(owner)) {
                if ("sleep".equals(name) && "(J)V".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadSleep", "(JLjava/lang/String;I)V", false);
                    return;
                }
                if ("sleep".equals(name) && "(JI)V".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadSleep", "(JILjava/lang/String;I)V", false);
                    return;
                }
                if ("yield".equals(name) && "()V".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadYield", "(Ljava/lang/String;I)V", false);
                    return;
                }
                if ("onSpinWait".equals(name) && "()V".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onSpinWait", "(Ljava/lang/String;I)V", false);
                    return;
                }
                if ("holdsLock".equals(name) && "(Ljava/lang/Object;)Z".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadHoldsLock", "(Ljava/lang/Object;)Z", false);
                    return;
                }
                if ("startVirtualThread".equals(name) && "(Ljava/lang/Runnable;)Ljava/lang/Thread;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "startVirtualThread", descriptor, false);
                    return;
                }
            }

            // LockSupport
            if (opcode == Opcodes.INVOKESTATIC && "java/util/concurrent/locks/LockSupport".equals(owner)) {
                if ("park".equals(name) && "()V".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "park", "(Ljava/lang/String;I)V", false);
                    return;
                }
                if ("park".equals(name) && "(Ljava/lang/Object;)V".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "park", "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
                    return;
                }
                if ("parkNanos".equals(name) && "(J)V".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "parkNanos", "(JLjava/lang/String;I)V", false);
                    return;
                }
                if ("parkNanos".equals(name) && "(Ljava/lang/Object;J)V".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "parkNanos", "(Ljava/lang/Object;JLjava/lang/String;I)V", false);
                    return;
                }
                if ("parkUntil".equals(name) && "(J)V".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "parkUntil", "(JLjava/lang/String;I)V", false);
                    return;
                }
                if ("parkUntil".equals(name) && "(Ljava/lang/Object;J)V".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "parkUntil", "(Ljava/lang/Object;JLjava/lang/String;I)V", false);
                    return;
                }
                if ("unpark".equals(name) && "(Ljava/lang/Thread;)V".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "unpark", "(Ljava/lang/Thread;Ljava/lang/String;I)V", false);
                    return;
                }
            }

            // ThreadLocal worker leak tracking
            if (opcode == Opcodes.INVOKEVIRTUAL && fieldMetaCache.isThreadLocalClass(loader, owner)) {
                if ("set".equals(name) && "(Ljava/lang/Object;)V".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadLocalSet",
                            "(Ljava/lang/ThreadLocal;Ljava/lang/Object;Ljava/lang/String;I)V", false);
                    return;
                }
                if ("remove".equals(name) && "()V".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadLocalRemove",
                            "(Ljava/lang/ThreadLocal;)V", false);
                    return;
                }
            }

            // VarHandle weak-memory & spurious weakCompareAndSet* interception
            if (tryRewriteVarHandle(opcode, owner, name, descriptor, isInterface)) {
                return;
            }

            // Atomic* pre-access preemption hook
            if (opcode == Opcodes.INVOKEVIRTUAL && ATOMIC_OWNERS.contains(owner) && ATOMIC_METHODS.contains(name)) {
                boolean isWeakCas = name.startsWith("weakCompareAndSet")
                        && Type.getReturnType(descriptor).getSort() == Type.BOOLEAN;
                Type[] argTypes = Type.getArgumentTypes(descriptor);
                Label normalLabel = new Label();
                Label doneLabel = new Label();
                super.visitFieldInsn(Opcodes.GETSTATIC, HOOKS, "STALE_READS_ACTIVE", "Z");
                super.visitJumpInsn(Opcodes.IFEQ, normalLabel);

                int[] argLocals = new int[argTypes.length];
                for (int i = argTypes.length - 1; i >= 0; i--) {
                    argLocals[i] = newLocal(argTypes[i]);
                    storeLocal(argLocals[i]);
                }
                int targetLocal = newLocal(Type.getObjectType(owner));
                super.visitInsn(Opcodes.DUP);
                storeLocal(targetLocal);
                for (int i = 0; i < argTypes.length; i++) {
                    loadLocal(argLocals[i]);
                }
                if (!isWeakCas) {
                    super.visitLdcInsn(owner);
                    super.visitLdcInsn(name);
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onAtomicAccess",
                            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;I)V", false);
                }
                loadLocal(targetLocal);
                super.visitLdcInsn(owner);
                super.visitLdcInsn(name);
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onAtomicTarget",
                        "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;I)V", false);
                if (isWeakCas) {
                    emitWeakCasOrInvoke(opcode, owner, name, descriptor, isInterface);
                } else {
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                }
                boolean isCasBoolean = "compareAndSet".equals(name) || isWeakCas;
                if (isCasBoolean) {
                    super.visitInsn(Opcodes.DUP);
                    int okLocal = newLocal(Type.BOOLEAN_TYPE);
                    storeLocal(okLocal);
                    loadLocal(targetLocal);
                    super.visitLdcInsn(name);
                    loadLocal(okLocal);
                } else {
                    loadLocal(targetLocal);
                    super.visitLdcInsn(name);
                    super.visitInsn(Opcodes.ICONST_1);
                }
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onAtomicAfter", "(Ljava/lang/Object;Ljava/lang/String;Z)V", false);
                super.visitJumpInsn(Opcodes.GOTO, doneLabel);

                super.visitLabel(normalLabel);
                if (!isWeakCas) {
                    super.visitLdcInsn(owner);
                    super.visitLdcInsn(name);
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onAtomicAccess",
                            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;I)V", false);
                }
                if (argTypes.length == 0) {
                    super.visitInsn(Opcodes.DUP);
                } else {
                    int[] normArgLocals = new int[argTypes.length];
                    for (int i = argTypes.length - 1; i >= 0; i--) {
                        normArgLocals[i] = newLocal(argTypes[i]);
                        storeLocal(normArgLocals[i]);
                    }
                    int normTargetLocal = newLocal(Type.getObjectType(owner));
                    super.visitInsn(Opcodes.DUP);
                    storeLocal(normTargetLocal);
                    for (int i = 0; i < argTypes.length; i++) {
                        loadLocal(normArgLocals[i]);
                    }
                    loadLocal(normTargetLocal);
                }
                super.visitLdcInsn(owner);
                super.visitLdcInsn(name);
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onAtomicTarget",
                        "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;I)V", false);
                if (isWeakCas) {
                    emitWeakCasOrInvoke(opcode, owner, name, descriptor, isInterface);
                } else {
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                }
                super.visitLabel(doneLabel);
                return;
            }

            // Random
            if (opcode == Opcodes.INVOKESTATIC && "java/lang/Math".equals(owner)
                    && "random".equals(name) && "()D".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "mathRandom", "()D", false);
                return;
            }
            if (opcode == Opcodes.INVOKESTATIC && "java/util/Collections".equals(owner)
                    && "shuffle".equals(name) && "(Ljava/util/List;)V".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "shuffle", "(Ljava/util/List;)V", false);
                return;
            }
            if (opcode == Opcodes.INVOKESTATIC && "java/util/concurrent/ThreadLocalRandom".equals(owner)
                    && "current".equals(name) && "()Ljava/util/concurrent/ThreadLocalRandom;".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadLocalRandom", "()Ljava/util/concurrent/ThreadLocalRandom;", false);
                return;
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/util/concurrent/ThreadLocalRandom".equals(owner)) {
                if ("nextInt".equals(name) && ("()I".equals(descriptor) || "(I)I".equals(descriptor) || "(II)I".equals(descriptor))) {
                    String hookDesc = "(Ljava/util/concurrent/ThreadLocalRandom;" + descriptor.substring(1);
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "tlrNextInt", hookDesc, false);
                    return;
                }
                if ("nextLong".equals(name) && ("()J".equals(descriptor) || "(J)J".equals(descriptor))) {
                    String hookDesc = "(Ljava/util/concurrent/ThreadLocalRandom;" + descriptor.substring(1);
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "tlrNextLong", hookDesc, false);
                    return;
                }
                if ("nextDouble".equals(name) && "()D".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "tlrNextDouble", "(Ljava/util/concurrent/ThreadLocalRandom;)D", false);
                    return;
                }
                if ("nextBoolean".equals(name) && "()Z".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "tlrNextBoolean", "(Ljava/util/concurrent/ThreadLocalRandom;)Z", false);
                    return;
                }
            }

            if (tryRewriteFilesystem(opcode, owner, name, descriptor)
                    || tryRewriteExternalIo(opcode, owner, name, descriptor, isInterface)) {
                return;
            }

            super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
        }

        private boolean tryRewriteFilesystem(int opcode, String owner, String name, String descriptor) {
            if (opcode == Opcodes.INVOKESTATIC) {
                if ("java/nio/file/Files".equals(owner)) {
                    String hook = filesStaticHook(name, descriptor);
                    if (hook != null) {
                        int rp = descriptor.indexOf(')');
                        String hookDesc = "(" + descriptor.substring(1, rp) + "Ljava/lang/String;I)"
                                + descriptor.substring(rp + 1);
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, hook, hookDesc, false);
                        return true;
                    }
                }
                if ("java/nio/channels/FileChannel".equals(owner)) {
                    String hook = fileChannelStaticHook(name, descriptor);
                    if (hook != null) {
                        int rp = descriptor.indexOf(')');
                        String hookDesc = "(" + descriptor.substring(1, rp) + "Ljava/lang/String;I)"
                                + descriptor.substring(rp + 1);
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, hook, hookDesc, false);
                        return true;
                    }
                }
                return false;
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/io/File".equals(owner)) {
                String hook = fileInstanceHook(name, descriptor);
                if (hook != null) {
                    int rp = descriptor.indexOf(')');
                    String hookDesc = "(Ljava/io/File;" + descriptor.substring(1, rp) + "Ljava/lang/String;I)"
                            + descriptor.substring(rp + 1);
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, hook, hookDesc, false);
                    return true;
                }
            }
            return false;
        }

        private boolean tryRewriteExternalIo(int opcode, String owner, String name, String descriptor, boolean isInterface) {
            if (opcode == Opcodes.INVOKESTATIC) {
                if ("java/nio/channels/DatagramChannel".equals(owner) && "open".equals(name)) {
                    if ("()Ljava/nio/channels/DatagramChannel;".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "datagramChannelOpen",
                                "(Ljava/lang/String;I)Ljava/nio/channels/DatagramChannel;", false);
                        return true;
                    }
                    if ("(Ljava/net/ProtocolFamily;)Ljava/nio/channels/DatagramChannel;".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "datagramChannelOpen",
                                "(Ljava/net/ProtocolFamily;Ljava/lang/String;I)Ljava/nio/channels/DatagramChannel;", false);
                        return true;
                    }
                }
                if ("java/nio/channels/Selector".equals(owner) && "open".equals(name)
                        && "()Ljava/nio/channels/Selector;".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "selectorOpen",
                            "(Ljava/lang/String;I)Ljava/nio/channels/Selector;", false);
                    return true;
                }
                if ("java/nio/channels/ServerSocketChannel".equals(owner) && "open".equals(name)
                        && "()Ljava/nio/channels/ServerSocketChannel;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "serverSocketChannelOpen",
                            "()Ljava/nio/channels/ServerSocketChannel;", false);
                    return true;
                }
                return false;
            }
            if (opcode != Opcodes.INVOKEVIRTUAL) {
                return false;
            }
            if ("java/nio/channels/DatagramChannel".equals(owner)) {
                if ("bind".equals(name)
                        && "(Ljava/net/SocketAddress;)Ljava/nio/channels/DatagramChannel;".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "datagramChannelBind",
                            "(Ljava/nio/channels/DatagramChannel;Ljava/net/SocketAddress;Ljava/lang/String;I)Ljava/nio/channels/DatagramChannel;", false);
                    return true;
                }
                if ("connect".equals(name)
                        && "(Ljava/net/SocketAddress;)Ljava/nio/channels/DatagramChannel;".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "datagramChannelConnect",
                            "(Ljava/nio/channels/DatagramChannel;Ljava/net/SocketAddress;Ljava/lang/String;I)Ljava/nio/channels/DatagramChannel;", false);
                    return true;
                }
                if ("send".equals(name)
                        && "(Ljava/nio/ByteBuffer;Ljava/net/SocketAddress;)I".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "datagramChannelSend",
                            "(Ljava/nio/channels/DatagramChannel;Ljava/nio/ByteBuffer;Ljava/net/SocketAddress;Ljava/lang/String;I)I", false);
                    return true;
                }
                if ("receive".equals(name)
                        && "(Ljava/nio/ByteBuffer;)Ljava/net/SocketAddress;".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "datagramChannelReceive",
                            "(Ljava/nio/channels/DatagramChannel;Ljava/nio/ByteBuffer;Ljava/lang/String;I)Ljava/net/SocketAddress;", false);
                    return true;
                }
            }
            if ("java/nio/channels/Selector".equals(owner)) {
                if ("select".equals(name)) {
                    if ("()I".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "selectorSelect",
                                "(Ljava/nio/channels/Selector;Ljava/lang/String;I)I", false);
                        return true;
                    }
                    if ("(J)I".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "selectorSelect",
                                "(Ljava/nio/channels/Selector;JLjava/lang/String;I)I", false);
                        return true;
                    }
                    if ("(Ljava/util/function/Consumer;)I".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "selectorSelect",
                                "(Ljava/nio/channels/Selector;Ljava/util/function/Consumer;Ljava/lang/String;I)I", false);
                        return true;
                    }
                    if ("(Ljava/util/function/Consumer;J)I".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "selectorSelect",
                                "(Ljava/nio/channels/Selector;Ljava/util/function/Consumer;JLjava/lang/String;I)I", false);
                        return true;
                    }
                }
                if ("selectNow".equals(name)) {
                    if ("()I".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "selectorSelectNow",
                                "(Ljava/nio/channels/Selector;Ljava/lang/String;I)I", false);
                        return true;
                    }
                    if ("(Ljava/util/function/Consumer;)I".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "selectorSelectNow",
                                "(Ljava/nio/channels/Selector;Ljava/util/function/Consumer;Ljava/lang/String;I)I", false);
                        return true;
                    }
                }
                if ("wakeup".equals(name) && "()Ljava/nio/channels/Selector;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "selectorWakeup",
                            "(Ljava/nio/channels/Selector;)Ljava/nio/channels/Selector;", false);
                    return true;
                }
            }
            if ("java/net/Socket".equals(owner)) {
                if ("connect".equals(name)) {
                    if ("(Ljava/net/SocketAddress;)V".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketConnect",
                                "(Ljava/net/Socket;Ljava/net/SocketAddress;Ljava/lang/String;I)V", false);
                        return true;
                    }
                    if ("(Ljava/net/SocketAddress;I)V".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketConnect",
                                "(Ljava/net/Socket;Ljava/net/SocketAddress;ILjava/lang/String;I)V", false);
                        return true;
                    }
                }
                if ("bind".equals(name) && "(Ljava/net/SocketAddress;)V".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketBind",
                            "(Ljava/net/Socket;Ljava/net/SocketAddress;Ljava/lang/String;I)V", false);
                    return true;
                }
                if ("getInputStream".equals(name) && "()Ljava/io/InputStream;".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketGetInputStream",
                            "(Ljava/net/Socket;Ljava/lang/String;I)Ljava/io/InputStream;", false);
                    return true;
                }
            }
            if ("java/nio/channels/SocketChannel".equals(owner)) {
                if ("connect".equals(name) && "(Ljava/net/SocketAddress;)Z".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketChannelConnect",
                            "(Ljava/nio/channels/SocketChannel;Ljava/net/SocketAddress;Ljava/lang/String;I)Z", false);
                    return true;
                }
                if ("bind".equals(name) && "(Ljava/net/SocketAddress;)Ljava/nio/channels/SocketChannel;".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketChannelBind",
                            "(Ljava/nio/channels/SocketChannel;Ljava/net/SocketAddress;Ljava/lang/String;I)Ljava/nio/channels/SocketChannel;", false);
                    return true;
                }
                if ("read".equals(name) && "(Ljava/nio/ByteBuffer;)I".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketChannelRead",
                            "(Ljava/nio/channels/SocketChannel;Ljava/nio/ByteBuffer;Ljava/lang/String;I)I", false);
                    return true;
                }
            }
            if ("java/nio/channels/ServerSocketChannel".equals(owner)) {
                if ("accept".equals(name) && "()Ljava/nio/channels/SocketChannel;".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "serverSocketChannelAccept",
                            "(Ljava/nio/channels/ServerSocketChannel;Ljava/lang/String;I)Ljava/nio/channels/SocketChannel;", false);
                    return true;
                }
                if ("close".equals(name) && "()V".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "channelClose",
                            "(Ljava/nio/channels/Channel;)V", false);
                    return true;
                }
                if ("bind".equals(name)) {
                    if ("(Ljava/net/SocketAddress;)Ljava/nio/channels/ServerSocketChannel;".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "serverSocketChannelBind",
                                "(Ljava/nio/channels/ServerSocketChannel;Ljava/net/SocketAddress;Ljava/lang/String;I)Ljava/nio/channels/ServerSocketChannel;", false);
                        return true;
                    }
                    if ("(Ljava/net/SocketAddress;I)Ljava/nio/channels/ServerSocketChannel;".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "serverSocketChannelBind",
                                "(Ljava/nio/channels/ServerSocketChannel;Ljava/net/SocketAddress;ILjava/lang/String;I)Ljava/nio/channels/ServerSocketChannel;", false);
                        return true;
                    }
                }
            }
            if ("java/net/ServerSocket".equals(owner) || REWIND_SERVER_SOCKET.equals(owner)) {
                if ("accept".equals(name) && "()Ljava/net/Socket;".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "serverSocketAccept",
                            "(Ljava/net/ServerSocket;Ljava/lang/String;I)Ljava/net/Socket;", false);
                    return true;
                }
                if ("close".equals(name) && "()V".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "serverSocketClose",
                            "(Ljava/net/ServerSocket;)V", false);
                    return true;
                }
                if ("bind".equals(name)) {
                    if ("(Ljava/net/SocketAddress;)V".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "serverSocketBind",
                                "(Ljava/net/ServerSocket;Ljava/net/SocketAddress;Ljava/lang/String;I)V", false);
                        return true;
                    }
                    if ("(Ljava/net/SocketAddress;I)V".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "serverSocketBind",
                                "(Ljava/net/ServerSocket;Ljava/net/SocketAddress;ILjava/lang/String;I)V", false);
                        return true;
                    }
                }
            }
            if ("java/net/URL".equals(owner) && "openConnection".equals(name)) {
                if ("()Ljava/net/URLConnection;".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "urlOpenConnection",
                            "(Ljava/net/URL;Ljava/lang/String;I)Ljava/net/URLConnection;", false);
                    return true;
                }
                if ("(Ljava/net/Proxy;)Ljava/net/URLConnection;".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "urlOpenConnection",
                            "(Ljava/net/URL;Ljava/net/Proxy;Ljava/lang/String;I)Ljava/net/URLConnection;", false);
                    return true;
                }
            }
            if ("java/net/http/HttpClient".equals(owner) && "send".equals(name)
                    && "(Ljava/net/http/HttpRequest;Ljava/net/http/HttpResponse$BodyHandler;)Ljava/net/http/HttpResponse;".equals(descriptor)) {
                super.visitInsn(Opcodes.SWAP);
                super.visitInsn(Opcodes.DUP);
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onHttpSend",
                        "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
                super.visitInsn(Opcodes.SWAP);
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                return true;
            }
            if ("java/lang/ProcessBuilder".equals(owner)
                    && "start".equals(name) && "()Ljava/lang/Process;".equals(descriptor)) {
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "processBuilderStart",
                        "(Ljava/lang/ProcessBuilder;Ljava/lang/String;I)Ljava/lang/Process;", false);
                return true;
            }
            if ("java/lang/Runtime".equals(owner) && "exec".equals(name)
                    && ("(Ljava/lang/String;)Ljava/lang/Process;".equals(descriptor)
                        || "(Ljava/lang/String;[Ljava/lang/String;)Ljava/lang/Process;".equals(descriptor)
                        || "(Ljava/lang/String;[Ljava/lang/String;Ljava/io/File;)Ljava/lang/Process;".equals(descriptor)
                        || "([Ljava/lang/String;)Ljava/lang/Process;".equals(descriptor)
                        || "([Ljava/lang/String;[Ljava/lang/String;)Ljava/lang/Process;".equals(descriptor)
                        || "([Ljava/lang/String;[Ljava/lang/String;Ljava/io/File;)Ljava/lang/Process;".equals(descriptor))) {
                pushFileLine();
                String hookDesc = "(Ljava/lang/Runtime;"
                        + descriptor.substring(1, descriptor.indexOf(')'))
                        + "Ljava/lang/String;I)Ljava/lang/Process;";
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "runtimeExec", hookDesc, false);
                return true;
            }
            return false;
        }

        private void emitRewindLocSet() {
            String file = (sourceFile != null && !sourceFile.isEmpty()) ? sourceFile : "unknown";
            super.visitLdcInsn(file + ":" + currentLine);
            super.visitMethodInsn(Opcodes.INVOKESTATIC, REWIND_LOC, "set", "(Ljava/lang/String;)V", false);
        }

        private void emitWeakCasOrInvoke(
                int opcode,
                String owner,
                String name,
                String descriptor,
                boolean isInterface
        ) {
            super.visitLdcInsn(owner);
            super.visitLdcInsn(name);
            pushFileLine();
            super.visitMethodInsn(
                    Opcodes.INVOKESTATIC,
                    HOOKS,
                    "shouldInjectWeakCasBefore",
                    "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;I)Z",
                    false
            );
            Label doRealLabel = new Label();
            Label endLabel = new Label();
            super.visitJumpInsn(Opcodes.IFEQ, doRealLabel);

            Type[] argTypes = Type.getArgumentTypes(descriptor);
            for (int i = argTypes.length - 1; i >= 0; i--) {
                super.visitInsn(argTypes[i].getSize() == 2 ? Opcodes.POP2 : Opcodes.POP);
            }
            super.visitInsn(Opcodes.POP);
            super.visitInsn(Opcodes.ICONST_0);
            super.visitJumpInsn(Opcodes.GOTO, endLabel);

            super.visitLabel(doRealLabel);
            super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
            super.visitLabel(endLabel);
        }

        private boolean tryRewriteVarHandle(
                int opcode,
                String owner,
                String name,
                String descriptor,
                boolean isInterface
        ) {
            if (opcode != Opcodes.INVOKEVIRTUAL
                    || !VARHANDLE_OWNER.equals(owner)
                    || !VARHANDLE_METHODS.contains(name)) {
                return false;
            }

            Type[] argTypes = Type.getArgumentTypes(descriptor);
            Type retType = Type.getReturnType(descriptor);

            if (name.startsWith("weakCompareAndSet") && retType.getSort() == Type.BOOLEAN) {
                emitWeakCasOrInvoke(opcode, owner, name, descriptor, isInterface);
                return true;
            }

            if (("get".equals(name) || "getPlain".equals(name) || "getOpaque".equals(name))
                    && argTypes.length == 1
                    && argTypes[0].getSort() == Type.OBJECT
                    && isSupportedVarHandleStaleType(retType)) {
                Label normalLabel = new Label();
                Label doneLabel = new Label();
                super.visitFieldInsn(Opcodes.GETSTATIC, HOOKS, "STALE_READS_ACTIVE", "Z");
                super.visitJumpInsn(Opcodes.IFEQ, normalLabel);

                int targetLocal = newLocal(argTypes[0]);
                storeLocal(targetLocal);
                int vhLocal = newLocal(Type.getObjectType(VARHANDLE_OWNER));
                super.visitInsn(Opcodes.DUP);
                storeLocal(vhLocal);
                loadLocal(targetLocal);
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);

                int valLocal = newLocal(retType);
                storeLocal(valLocal);
                loadLocal(vhLocal);
                loadLocal(targetLocal);
                loadLocal(valLocal);
                super.visitInsn(Opcodes.ICONST_0);
                pushFileLine();
                emitVarHandleMaybeStaleCall(retType);
                super.visitJumpInsn(Opcodes.GOTO, doneLabel);

                super.visitLabel(normalLabel);
                super.visitLdcInsn(owner);
                super.visitLdcInsn(name);
                pushFileLine();
                super.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        HOOKS,
                        "onVarHandleAccess",
                        "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;I)V",
                        false
                );
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                super.visitLabel(doneLabel);
                return true;
            }

            if (("set".equals(name) || "setPlain".equals(name) || "setOpaque".equals(name) || "setRelease".equals(name))
                    && argTypes.length == 2
                    && argTypes[0].getSort() == Type.OBJECT
                    && retType.getSort() == Type.VOID) {
                Label normalLabel = new Label();
                Label doneLabel = new Label();
                super.visitFieldInsn(Opcodes.GETSTATIC, HOOKS, "STALE_READS_ACTIVE", "Z");
                super.visitJumpInsn(Opcodes.IFEQ, normalLabel);

                Type valType = argTypes[1];
                int valLocal = newLocal(valType);
                storeLocal(valLocal);
                int targetLocal = newLocal(argTypes[0]);
                storeLocal(targetLocal);
                int vhLocal = newLocal(Type.getObjectType(VARHANDLE_OWNER));
                super.visitInsn(Opcodes.DUP);
                storeLocal(vhLocal);
                loadLocal(targetLocal);
                loadLocal(valLocal);
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);

                loadLocal(vhLocal);
                loadLocal(targetLocal);
                loadLocal(valLocal);
                box(valType);
                super.visitLdcInsn(name);
                super.visitInsn("setRelease".equals(name) ? Opcodes.ICONST_1 : Opcodes.ICONST_0);
                pushFileLine();
                super.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        HOOKS,
                        "varHandleRecordWrite",
                        "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;ZLjava/lang/String;I)V",
                        false
                );
                super.visitJumpInsn(Opcodes.GOTO, doneLabel);

                super.visitLabel(normalLabel);
                super.visitLdcInsn(owner);
                super.visitLdcInsn(name);
                pushFileLine();
                super.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        HOOKS,
                        "onVarHandleAccess",
                        "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;I)V",
                        false
                );
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                super.visitLabel(doneLabel);
                return true;
            }

            super.visitLdcInsn(owner);
            super.visitLdcInsn(name);
            pushFileLine();
            super.visitMethodInsn(
                    Opcodes.INVOKESTATIC,
                    HOOKS,
                    "onVarHandleAccess",
                    "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;I)V",
                    false
            );
            super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
            return true;
        }

        private static boolean isSupportedVarHandleStaleType(Type retType) {
            int sort = retType.getSort();
            return sort == Type.INT
                    || sort == Type.LONG
                    || sort == Type.BOOLEAN
                    || sort == Type.OBJECT
                    || sort == Type.ARRAY;
        }

        private void emitVarHandleMaybeStaleCall(Type retType) {
            switch (retType.getSort()) {
                case Type.INT:
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            HOOKS,
                            "varHandleMaybeStaleInt",
                            "(Ljava/lang/Object;Ljava/lang/Object;IZLjava/lang/String;I)I",
                            false
                    );
                    break;
                case Type.LONG:
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            HOOKS,
                            "varHandleMaybeStaleLong",
                            "(Ljava/lang/Object;Ljava/lang/Object;JZLjava/lang/String;I)J",
                            false
                    );
                    break;
                case Type.BOOLEAN:
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            HOOKS,
                            "varHandleMaybeStaleBoolean",
                            "(Ljava/lang/Object;Ljava/lang/Object;ZZLjava/lang/String;I)Z",
                            false
                    );
                    break;
                default:
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            HOOKS,
                            "varHandleMaybeStaleObject",
                            "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;ZLjava/lang/String;I)Ljava/lang/Object;",
                            false
                    );
                    if (!"java/lang/Object".equals(retType.getInternalName())) {
                        super.visitTypeInsn(Opcodes.CHECKCAST, retType.getInternalName());
                    }
                    break;
            }
        }

        private boolean tryRewriteParallelStreams(int opcode, String owner, String name, String descriptor) {
            if (opcode != Opcodes.INVOKEINTERFACE && opcode != Opcodes.INVOKEVIRTUAL) {
                return false;
            }
            if ("parallelStream".equals(name)
                    && "()Ljava/util/stream/Stream;".equals(descriptor)
                    && isParallelStreamCollectionOwner(owner)) {
                super.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        HOOKS,
                        "collectionParallelStream",
                        "(Ljava/util/Collection;)Ljava/util/stream/Stream;",
                        false
                );
                return true;
            }
            if ("parallel".equals(name)) {
                if ("java/util/stream/Stream".equals(owner)
                        && ("()Ljava/util/stream/Stream;".equals(descriptor)
                        || "()Ljava/util/stream/BaseStream;".equals(descriptor))) {
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            HOOKS,
                            "streamParallel",
                            "(Ljava/util/stream/Stream;)Ljava/util/stream/Stream;",
                            false
                    );
                    return true;
                }
                if ("java/util/stream/IntStream".equals(owner)
                        && ("()Ljava/util/stream/IntStream;".equals(descriptor)
                        || "()Ljava/util/stream/BaseStream;".equals(descriptor))) {
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            HOOKS,
                            "intStreamParallel",
                            "(Ljava/util/stream/IntStream;)Ljava/util/stream/IntStream;",
                            false
                    );
                    return true;
                }
                if ("java/util/stream/LongStream".equals(owner)
                        && ("()Ljava/util/stream/LongStream;".equals(descriptor)
                        || "()Ljava/util/stream/BaseStream;".equals(descriptor))) {
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            HOOKS,
                            "longStreamParallel",
                            "(Ljava/util/stream/LongStream;)Ljava/util/stream/LongStream;",
                            false
                    );
                    return true;
                }
                if ("java/util/stream/DoubleStream".equals(owner)
                        && ("()Ljava/util/stream/DoubleStream;".equals(descriptor)
                        || "()Ljava/util/stream/BaseStream;".equals(descriptor))) {
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            HOOKS,
                            "doubleStreamParallel",
                            "(Ljava/util/stream/DoubleStream;)Ljava/util/stream/DoubleStream;",
                            false
                    );
                    return true;
                }
            }
            return false;
        }

        private boolean isParallelStreamCollectionOwner(String owner) {
            if (PARALLEL_STREAM_COLLECTION_OWNERS.contains(owner)) {
                return true;
            }
            TypeInfo info = readTypeInfo(loader, owner);
            int depth = 0;
            while (info != null && depth < 16) {
                if (info.superName != null && PARALLEL_STREAM_COLLECTION_OWNERS.contains(info.superName)) {
                    return true;
                }
                for (String iface : info.interfaces) {
                    if (PARALLEL_STREAM_COLLECTION_OWNERS.contains(iface)) {
                        return true;
                    }
                }
                if (info.superName == null || "java/lang/Object".equals(info.superName)) {
                    break;
                }
                info = readTypeInfo(loader, info.superName);
                depth++;
            }
            return false;
        }

        private boolean tryRewriteCollectionShuffle(int opcode, String owner, String name, String descriptor) {
            if (opcode != Opcodes.INVOKEINTERFACE && opcode != Opcodes.INVOKEVIRTUAL) {
                return false;
            }
            if (MAP_SHUFFLE_OWNERS.contains(owner)) {
                if ("entrySet".equals(name) && "()Ljava/util/Set;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "mapEntrySet",
                            "(Ljava/util/Map;)Ljava/util/Set;", false);
                    return true;
                }
                if ("keySet".equals(name) && "()Ljava/util/Set;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "mapKeySet",
                            "(Ljava/util/Map;)Ljava/util/Set;", false);
                    return true;
                }
                if ("values".equals(name) && "()Ljava/util/Collection;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "mapValues",
                            "(Ljava/util/Map;)Ljava/util/Collection;", false);
                    return true;
                }
                if ("forEach".equals(name) && "(Ljava/util/function/BiConsumer;)V".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "mapForEach",
                            "(Ljava/util/Map;Ljava/util/function/BiConsumer;)V", false);
                    return true;
                }
            }
            if (COLLECTION_ITERATOR_SHUFFLE_OWNERS.contains(owner)
                    && "iterator".equals(name) && "()Ljava/util/Iterator;".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "iterableIterator",
                        "(Ljava/lang/Iterable;)Ljava/util/Iterator;", false);
                return true;
            }
            if (COLLECTION_STREAM_SHUFFLE_OWNERS.contains(owner)) {
                if ("toArray".equals(name) && "()[Ljava/lang/Object;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "collectionToArray",
                            "(Ljava/util/Collection;)[Ljava/lang/Object;", false);
                    return true;
                }
                if ("toArray".equals(name) && "([Ljava/lang/Object;)[Ljava/lang/Object;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "collectionToArray",
                            "(Ljava/util/Collection;[Ljava/lang/Object;)[Ljava/lang/Object;", false);
                    return true;
                }
                if ("stream".equals(name) && "()Ljava/util/stream/Stream;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "collectionStream",
                            "(Ljava/util/Collection;)Ljava/util/stream/Stream;", false);
                    return true;
                }
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/lang/Class".equals(owner)) {
                if ("getDeclaredMethods".equals(name) && "()[Ljava/lang/reflect/Method;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "classGetDeclaredMethods",
                            "(Ljava/lang/Class;)[Ljava/lang/reflect/Method;", false);
                    return true;
                }
                if ("getDeclaredFields".equals(name) && "()[Ljava/lang/reflect/Field;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "classGetDeclaredFields",
                            "(Ljava/lang/Class;)[Ljava/lang/reflect/Field;", false);
                    return true;
                }
                if ("getMethods".equals(name) && "()[Ljava/lang/reflect/Method;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "classGetMethods",
                            "(Ljava/lang/Class;)[Ljava/lang/reflect/Method;", false);
                    return true;
                }
                if ("getFields".equals(name) && "()[Ljava/lang/reflect/Field;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "classGetFields",
                            "(Ljava/lang/Class;)[Ljava/lang/reflect/Field;", false);
                    return true;
                }
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/util/ServiceLoader".equals(owner)) {
                if ("iterator".equals(name) && "()Ljava/util/Iterator;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "serviceLoaderIterator",
                            "(Ljava/util/ServiceLoader;)Ljava/util/Iterator;", false);
                    return true;
                }
                if ("stream".equals(name) && "()Ljava/util/stream/Stream;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "serviceLoaderStream",
                            "(Ljava/util/ServiceLoader;)Ljava/util/stream/Stream;", false);
                    return true;
                }
            }
            return false;
        }

        private boolean tryRewriteMapCheckThenAct(int opcode, String owner, String name, String descriptor) {
            if ((opcode != Opcodes.INVOKEINTERFACE && opcode != Opcodes.INVOKEVIRTUAL)
                    || !MAP_CTA_OWNERS.contains(owner)) {
                return false;
            }
            if ("get".equals(name) && "(Ljava/lang/Object;)Ljava/lang/Object;".equals(descriptor)) {
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "mapGet",
                        "(Ljava/util/Map;Ljava/lang/Object;Ljava/lang/String;I)Ljava/lang/Object;", false);
                return true;
            }
            if ("containsKey".equals(name) && "(Ljava/lang/Object;)Z".equals(descriptor)) {
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "mapContainsKey",
                        "(Ljava/util/Map;Ljava/lang/Object;Ljava/lang/String;I)Z", false);
                return true;
            }
            if ("put".equals(name) && "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;".equals(descriptor)) {
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "mapPut",
                        "(Ljava/util/Map;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;I)Ljava/lang/Object;", false);
                return true;
            }
            if ("remove".equals(name) && "(Ljava/lang/Object;)Ljava/lang/Object;".equals(descriptor)) {
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "mapRemove",
                        "(Ljava/util/Map;Ljava/lang/Object;Ljava/lang/String;I)Ljava/lang/Object;", false);
                return true;
            }
            if ("remove".equals(name) && "(Ljava/lang/Object;Ljava/lang/Object;)Z".equals(descriptor)) {
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "mapRemove",
                        "(Ljava/util/Map;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;I)Z", false);
                return true;
            }
            if ("replace".equals(name) && "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;".equals(descriptor)) {
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "mapReplace",
                        "(Ljava/util/Map;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;I)Ljava/lang/Object;", false);
                return true;
            }
            if ("replace".equals(name)
                    && "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;)Z".equals(descriptor)) {
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "mapReplace",
                        "(Ljava/util/Map;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;I)Z", false);
                return true;
            }
            return false;
        }

        private void pushSynchronizedTarget() {
            if (isStatic) {
                if ((classVersion & 0xFFFF) < Opcodes.V1_5) {
                    mv.visitLdcInsn(className);
                    mv.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            HOOKS,
                            "classForMonitor",
                            "(Ljava/lang/String;)Ljava/lang/Object;",
                            false
                    );
                } else {
                    mv.visitLdcInsn(Type.getObjectType(className));
                }
            } else {
                mv.visitVarInsn(Opcodes.ALOAD, 0);
            }
        }

        private void pushFileLine() {
            super.visitLdcInsn(sourceFile);
            pushInt(currentLine);
        }

        private void pushInt(int val) {
            if (val >= -1 && val <= 5) {
                super.visitInsn(Opcodes.ICONST_0 + val);
            } else if (val >= Byte.MIN_VALUE && val <= Byte.MAX_VALUE) {
                super.visitIntInsn(Opcodes.BIPUSH, val);
            } else if (val >= Short.MIN_VALUE && val <= Short.MAX_VALUE) {
                super.visitIntInsn(Opcodes.SIPUSH, val);
            } else {
                super.visitLdcInsn(val);
            }
        }

        private static void emitInt(MethodVisitor out, int val) {
            if (val >= -1 && val <= 5) {
                out.visitInsn(Opcodes.ICONST_0 + val);
            } else if (val >= Byte.MIN_VALUE && val <= Byte.MAX_VALUE) {
                out.visitIntInsn(Opcodes.BIPUSH, val);
            } else if (val >= Short.MIN_VALUE && val <= Short.MAX_VALUE) {
                out.visitIntInsn(Opcodes.SIPUSH, val);
            } else {
                out.visitLdcInsn(val);
            }
        }
    }
}
