package dev.rewind.agent;

import dev.rewind.rt.RewindSurgicalStrategy;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassVisitor;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Handle;
import org.objectweb.asm.Label;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.Type;
import org.objectweb.asm.commons.AdviceAdapter;

import java.io.IOException;
import java.io.InputStream;
import java.lang.instrument.ClassFileTransformer;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.security.MessageDigest;
import java.security.ProtectionDomain;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicLong;

/**
 * ASM 9.8 bytecode transformer implementing section 4.3 instrumentation rules.
 */
public final class RewindClassTransformer implements ClassFileTransformer {
    private static final String HOOKS = "dev/rewind/rt/RewindHooks";
    private static final String DURATION_HOOKS = "dev/rewind/rt/RewindDurationHooks";
    private static final String ASYNC_BOUNDARY = "dev/rewind/rt/RewindAsyncBoundary";
    private static final String COLLECTION_HOOKS = "dev/rewind/rt/RewindCollectionHooks";
    private static final String JNI_OBSERVER = "dev/rewind/rt/RewindJniObserver";
    private static final String HTTP_SUPPORT = "dev/rewind/rt/RewindHttpServerSupport";
    private static final String NET_BOUNDARY = "dev/rewind/rt/RewindNetworkBoundary";
    private static final String JAVA9_HOOKS = "dev/rewind/rt/RewindJava9Hooks";
    private static final String RANDOM_HOOKS = "dev/rewind/rt/RewindRandomHooks";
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
    private static final String REWIND_SOCKET = "dev/rewind/rt/RewindSocket";
    private static final String REWIND_STAMPED_LOCK = "dev/rewind/rt/RewindStampedLock";
    private static final String REWIND_EXCHANGER = "dev/rewind/rt/RewindExchanger";
    private static final String REWIND_PIPED_IS = "dev/rewind/rt/RewindPipedInputStream";
    private static final String REWIND_PIPED_OS = "dev/rewind/rt/RewindPipedOutputStream";
    private static final String REWIND_LTQ = "dev/rewind/rt/RewindLinkedTransferQueue";

    private static final Map<String, String> TYPE_REWRITES = buildTypeRewrites();
    private static final Map<String, String> REVERSE_TYPE_REWRITES = buildReverseTypeRewrites();

    private static Map<String, String> buildTypeRewrites() {
        Map<String, String> m = new HashMap<>();
        m.put("java/lang/Thread", REWIND_THREAD);
        m.put("java/util/concurrent/locks/ReentrantLock", REWIND_LOCK);
        m.put("java/util/concurrent/locks/ReentrantReadWriteLock", REWIND_RW_LOCK);
        m.put("java/util/concurrent/Semaphore", REWIND_SEMAPHORE);
        m.put("java/util/concurrent/CountDownLatch", REWIND_LATCH);
        m.put("java/util/concurrent/CyclicBarrier", REWIND_CYCLIC_BARRIER);
        m.put("java/util/concurrent/Phaser", REWIND_PHASER);
        m.put("java/util/concurrent/ThreadPoolExecutor", REWIND_TPE);
        m.put("java/util/concurrent/ScheduledThreadPoolExecutor", REWIND_STPE);
        m.put("java/util/concurrent/ForkJoinPool", REWIND_FJP);
        m.put("java/util/concurrent/ArrayBlockingQueue", REWIND_ABQ);
        m.put("java/util/concurrent/LinkedBlockingQueue", REWIND_LBQ);
        m.put("java/util/concurrent/LinkedBlockingDeque", REWIND_LBD);
        m.put("java/util/concurrent/SynchronousQueue", REWIND_SQ);
        m.put("java/util/concurrent/DelayQueue", REWIND_DELAY_QUEUE);
        m.put("java/util/concurrent/PriorityBlockingQueue", REWIND_PBQ);
        m.put("java/util/Timer", REWIND_TIMER);
        m.put("java/util/concurrent/CompletableFuture", REWIND_COMPLETABLE_FUTURE);
        m.put("java/io/FileInputStream", REWIND_FIS);
        m.put("java/io/FileOutputStream", REWIND_FOS);
        m.put("java/io/FileReader", REWIND_FR);
        m.put("java/io/FileWriter", REWIND_FW);
        m.put("java/io/RandomAccessFile", REWIND_RAF);
        m.put("java/net/ServerSocket", REWIND_SERVER_SOCKET);
        m.put("java/net/Socket", REWIND_SOCKET);
        m.put("java/util/concurrent/locks/StampedLock", REWIND_STAMPED_LOCK);
        m.put("java/util/concurrent/Exchanger", REWIND_EXCHANGER);
        m.put("java/io/PipedInputStream", REWIND_PIPED_IS);
        m.put("java/io/PipedOutputStream", REWIND_PIPED_OS);
        m.put("java/util/concurrent/LinkedTransferQueue", REWIND_LTQ);
        return Collections.unmodifiableMap(m);
    }

    private static Map<String, String> buildReverseTypeRewrites() {
        Map<String, String> m = new HashMap<>();
        m.put(REWIND_THREAD, "java/lang/Thread");
        m.put(REWIND_LOCK, "java/util/concurrent/locks/ReentrantLock");
        m.put(REWIND_RW_LOCK, "java/util/concurrent/locks/ReentrantReadWriteLock");
        m.put(REWIND_RANDOM, "java/util/Random");
        m.put(REWIND_SEMAPHORE, "java/util/concurrent/Semaphore");
        m.put(REWIND_LATCH, "java/util/concurrent/CountDownLatch");
        m.put(REWIND_CYCLIC_BARRIER, "java/util/concurrent/CyclicBarrier");
        m.put(REWIND_PHASER, "java/util/concurrent/Phaser");
        m.put(REWIND_TPE, "java/util/concurrent/ThreadPoolExecutor");
        m.put(REWIND_STPE, "java/util/concurrent/ScheduledThreadPoolExecutor");
        m.put(REWIND_FJP, "java/util/concurrent/ForkJoinPool");
        m.put(REWIND_ABQ, "java/util/concurrent/ArrayBlockingQueue");
        m.put(REWIND_LBQ, "java/util/concurrent/LinkedBlockingQueue");
        m.put(REWIND_LBD, "java/util/concurrent/LinkedBlockingDeque");
        m.put(REWIND_SQ, "java/util/concurrent/SynchronousQueue");
        m.put(REWIND_DELAY_QUEUE, "java/util/concurrent/DelayQueue");
        m.put(REWIND_PBQ, "java/util/concurrent/PriorityBlockingQueue");
        m.put(REWIND_TIMER, "java/util/Timer");
        m.put(REWIND_COMPLETABLE_FUTURE, "java/util/concurrent/CompletableFuture");
        m.put(REWIND_FIS, "java/io/FileInputStream");
        m.put(REWIND_FOS, "java/io/FileOutputStream");
        m.put(REWIND_FR, "java/io/FileReader");
        m.put(REWIND_FW, "java/io/FileWriter");
        m.put(REWIND_RAF, "java/io/RandomAccessFile");
        m.put(REWIND_SERVER_SOCKET, "java/net/ServerSocket");
        m.put(REWIND_SOCKET, "java/net/Socket");
        m.put(REWIND_STAMPED_LOCK, "java/util/concurrent/locks/StampedLock");
        m.put(REWIND_EXCHANGER, "java/util/concurrent/Exchanger");
        m.put(REWIND_PIPED_IS, "java/io/PipedInputStream");
        m.put(REWIND_PIPED_OS, "java/io/PipedOutputStream");
        m.put(REWIND_LTQ, "java/util/concurrent/LinkedTransferQueue");
        return Collections.unmodifiableMap(m);
    }

    private static Set<String> unmodifiableSet(String... values) {
        return Collections.unmodifiableSet(new HashSet<>(Arrays.asList(values)));
    }

    private static final Set<String> FUTURE_INTERFACE_OWNERS = unmodifiableSet(
            "java/util/concurrent/Future",
            "java/util/concurrent/ScheduledFuture",
            "java/util/concurrent/RunnableFuture",
            "java/util/concurrent/RunnableScheduledFuture"
    );

    private static final Set<String> FORK_JOIN_TASK_OWNERS = unmodifiableSet(
            "java/util/concurrent/ForkJoinTask",
            "java/util/concurrent/RecursiveTask",
            "java/util/concurrent/RecursiveAction",
            "java/util/concurrent/CountedCompleter"
    );

    private static final Set<String> FUTURE_CONCRETE_OWNERS = unmodifiableSet(
            "java/util/concurrent/FutureTask",
            "java/util/concurrent/ForkJoinTask",
            "java/util/concurrent/RecursiveTask",
            "java/util/concurrent/RecursiveAction",
            "java/util/concurrent/CountedCompleter"
    );

    private static final Set<String> ATOMIC_OWNERS = unmodifiableSet(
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
            "java/util/concurrent/atomic/AtomicMarkableReference",
            "java/util/concurrent/atomic/LongAdder",
            "java/util/concurrent/atomic/DoubleAdder",
            "java/util/concurrent/atomic/LongAccumulator",
            "java/util/concurrent/atomic/DoubleAccumulator"
    );

    private static final Set<String> ATOMIC_ARRAY_OWNERS = unmodifiableSet(
            "java/util/concurrent/atomic/AtomicIntegerArray",
            "java/util/concurrent/atomic/AtomicLongArray",
            "java/util/concurrent/atomic/AtomicReferenceArray"
    );

    private static final Set<String> ATOMIC_FIELD_UPDATER_OWNERS = unmodifiableSet(
            "java/util/concurrent/atomic/AtomicIntegerFieldUpdater",
            "java/util/concurrent/atomic/AtomicLongFieldUpdater",
            "java/util/concurrent/atomic/AtomicReferenceFieldUpdater"
    );

    private static final Set<String> ATOMIC_METHODS = unmodifiableSet(
            "get", "getAcquire", "getOpaque", "getPlain",
            "getReference", "getStamp", "isMarked",
            "set", "lazySet", "setRelease", "setOpaque", "setPlain",
            "getAndSet",
            "compareAndSet", "weakCompareAndSet",
            "weakCompareAndSetPlain", "weakCompareAndSetAcquire",
            "weakCompareAndSetRelease", "weakCompareAndSetVolatile",
            "attemptStamp", "attemptMark",
            "compareAndExchange", "compareAndExchangeAcquire", "compareAndExchangeRelease",
            "getAndIncrement", "incrementAndGet",
            "getAndDecrement", "decrementAndGet",
            "getAndAdd", "addAndGet",
            "updateAndGet", "getAndUpdate",
            "accumulateAndGet", "getAndAccumulate",
            "add", "increment", "decrement", "sum", "reset", "sumThenReset",
            "accumulate", "getThenReset",
            "byteValue", "shortValue", "longValue", "intValue", "doubleValue", "floatValue"
    );

    private static final Map<String, Set<String>> ATOMIC_API_METHODS = buildAtomicApiMethods();

    private static Map<String, Set<String>> buildAtomicApiMethods() {
        Map<String, Set<String>> m = new HashMap<>();
        m.put("java/util/concurrent/atomic/AtomicInteger", buildStandardAtomicMethods(
                "", "I", "Ljava/util/function/IntUnaryOperator;",
                "Ljava/util/function/IntBinaryOperator;", true, true, true));
        m.put("java/util/concurrent/atomic/AtomicLong", buildStandardAtomicMethods(
                "", "J", "Ljava/util/function/LongUnaryOperator;",
                "Ljava/util/function/LongBinaryOperator;", true, true, true));
        m.put("java/util/concurrent/atomic/AtomicBoolean", buildStandardAtomicMethods(
                "", "Z", null, null, true, false, false));
        m.put("java/util/concurrent/atomic/AtomicReference", buildStandardAtomicMethods(
                "", "Ljava/lang/Object;", "Ljava/util/function/UnaryOperator;",
                "Ljava/util/function/BinaryOperator;", true, false, false));
        m.put("java/util/concurrent/atomic/AtomicIntegerArray", buildStandardAtomicMethods(
                "I", "I", "Ljava/util/function/IntUnaryOperator;",
                "Ljava/util/function/IntBinaryOperator;", true, true, false));
        m.put("java/util/concurrent/atomic/AtomicLongArray", buildStandardAtomicMethods(
                "I", "J", "Ljava/util/function/LongUnaryOperator;",
                "Ljava/util/function/LongBinaryOperator;", true, true, false));
        m.put("java/util/concurrent/atomic/AtomicReferenceArray", buildStandardAtomicMethods(
                "I", "Ljava/lang/Object;", "Ljava/util/function/UnaryOperator;",
                "Ljava/util/function/BinaryOperator;", true, false, false));
        m.put("java/util/concurrent/atomic/AtomicIntegerFieldUpdater", buildStandardAtomicMethods(
                "Ljava/lang/Object;", "I", "Ljava/util/function/IntUnaryOperator;",
                "Ljava/util/function/IntBinaryOperator;", false, true, false));
        m.put("java/util/concurrent/atomic/AtomicLongFieldUpdater", buildStandardAtomicMethods(
                "Ljava/lang/Object;", "J", "Ljava/util/function/LongUnaryOperator;",
                "Ljava/util/function/LongBinaryOperator;", false, true, false));
        m.put("java/util/concurrent/atomic/AtomicReferenceFieldUpdater", buildStandardAtomicMethods(
                "Ljava/lang/Object;", "Ljava/lang/Object;", "Ljava/util/function/UnaryOperator;",
                "Ljava/util/function/BinaryOperator;", false, false, false));
        m.put("java/util/concurrent/atomic/AtomicStampedReference", unmodifiableSet(
                "getReference()Ljava/lang/Object;",
                "getStamp()I",
                "get([I)Ljava/lang/Object;",
                "set(Ljava/lang/Object;I)V",
                "compareAndSet(Ljava/lang/Object;Ljava/lang/Object;II)Z",
                "weakCompareAndSet(Ljava/lang/Object;Ljava/lang/Object;II)Z",
                "attemptStamp(Ljava/lang/Object;I)Z"
        ));
        m.put("java/util/concurrent/atomic/AtomicMarkableReference", unmodifiableSet(
                "getReference()Ljava/lang/Object;",
                "isMarked()Z",
                "get([Z)Ljava/lang/Object;",
                "set(Ljava/lang/Object;Z)V",
                "compareAndSet(Ljava/lang/Object;Ljava/lang/Object;ZZ)Z",
                "weakCompareAndSet(Ljava/lang/Object;Ljava/lang/Object;ZZ)Z",
                "attemptMark(Ljava/lang/Object;Z)Z"
        ));
        m.put("java/util/concurrent/atomic/LongAdder", unmodifiableSet(
                "add(J)V", "increment()V", "decrement()V",
                "sum()J", "reset()V", "sumThenReset()J",
                "byteValue()B", "shortValue()S",
                "intValue()I", "longValue()J", "floatValue()F", "doubleValue()D"
        ));
        m.put("java/util/concurrent/atomic/DoubleAdder", unmodifiableSet(
                "add(D)V", "sum()D", "reset()V", "sumThenReset()D",
                "byteValue()B", "shortValue()S",
                "intValue()I", "longValue()J", "floatValue()F", "doubleValue()D"
        ));
        m.put("java/util/concurrent/atomic/LongAccumulator", unmodifiableSet(
                "accumulate(J)V", "get()J", "reset()V", "getThenReset()J",
                "byteValue()B", "shortValue()S",
                "intValue()I", "longValue()J", "floatValue()F", "doubleValue()D"
        ));
        m.put("java/util/concurrent/atomic/DoubleAccumulator", unmodifiableSet(
                "accumulate(D)V", "get()D", "reset()V", "getThenReset()D",
                "byteValue()B", "shortValue()S",
                "intValue()I", "longValue()J", "floatValue()F", "doubleValue()D"
        ));
        return Collections.unmodifiableMap(m);
    }

    private static Set<String> buildStandardAtomicMethods(
            String prefix,
            String val,
            String unaryOp,
            String binaryOp,
            boolean includeVarHandleModes,
            boolean includeMathOps,
            boolean includeNumberOps
    ) {
        Set<String> s = new HashSet<>();
        s.add("get(" + prefix + ")" + val);
        s.add("set(" + prefix + val + ")V");
        s.add("lazySet(" + prefix + val + ")V");
        s.add("getAndSet(" + prefix + val + ")" + val);
        s.add("compareAndSet(" + prefix + val + val + ")Z");
        s.add("weakCompareAndSet(" + prefix + val + val + ")Z");
        if (includeVarHandleModes) {
            s.add("getAcquire(" + prefix + ")" + val);
            s.add("getOpaque(" + prefix + ")" + val);
            s.add("getPlain(" + prefix + ")" + val);
            s.add("setRelease(" + prefix + val + ")V");
            s.add("setOpaque(" + prefix + val + ")V");
            s.add("setPlain(" + prefix + val + ")V");
            s.add("weakCompareAndSetPlain(" + prefix + val + val + ")Z");
            s.add("weakCompareAndSetAcquire(" + prefix + val + val + ")Z");
            s.add("weakCompareAndSetRelease(" + prefix + val + val + ")Z");
            s.add("weakCompareAndSetVolatile(" + prefix + val + val + ")Z");
            s.add("compareAndExchange(" + prefix + val + val + ")" + val);
            s.add("compareAndExchangeAcquire(" + prefix + val + val + ")" + val);
            s.add("compareAndExchangeRelease(" + prefix + val + val + ")" + val);
        }
        if (includeMathOps) {
            s.add("getAndIncrement(" + prefix + ")" + val);
            s.add("incrementAndGet(" + prefix + ")" + val);
            s.add("getAndDecrement(" + prefix + ")" + val);
            s.add("decrementAndGet(" + prefix + ")" + val);
            s.add("getAndAdd(" + prefix + val + ")" + val);
            s.add("addAndGet(" + prefix + val + ")" + val);
        }
        if (unaryOp != null) {
            s.add("getAndUpdate(" + prefix + unaryOp + ")" + val);
            s.add("updateAndGet(" + prefix + unaryOp + ")" + val);
        }
        if (binaryOp != null) {
            s.add("getAndAccumulate(" + prefix + val + binaryOp + ")" + val);
            s.add("accumulateAndGet(" + prefix + val + binaryOp + ")" + val);
        }
        if (includeNumberOps) {
            s.add("byteValue()B");
            s.add("shortValue()S");
            s.add("intValue()I");
            s.add("longValue()J");
            s.add("floatValue()F");
            s.add("doubleValue()D");
        }
        return Collections.unmodifiableSet(s);
    }

    private static boolean isAtomicApiMethod(String atomicFamily, String name, String descriptor) {
        if (atomicFamily == null || name == null || descriptor == null) {
            return false;
        }
        Set<String> signatures = ATOMIC_API_METHODS.get(atomicFamily);
        return signatures != null && signatures.contains(name + descriptor);
    }

    private static final String VARHANDLE_OWNER = "java/lang/invoke/VarHandle";
    private static final String VARHANDLES = "dev/rewind/rt/RewindVarHandles";

    private static final Set<String> VARHANDLE_METHODS = unmodifiableSet(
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

    private static final Set<String> VARHANDLE_FENCE_METHODS = unmodifiableSet(
            "acquireFence", "releaseFence", "fullFence", "loadLoadFence", "storeStoreFence"
    );

    private static final class HookSpec {
        final String owner;
        final String method;
        final String descriptor;
        final String checkcast;
        final String requiredReceiverType;

        HookSpec(String owner, String method, String descriptor) {
            this(owner, method, descriptor, null, null);
        }

        HookSpec(String owner, String method, String descriptor, String checkcast) {
            this(owner, method, descriptor, checkcast, null);
        }

        HookSpec(
                String owner,
                String method,
                String descriptor,
                String checkcast,
                String requiredReceiverType
        ) {
            this.owner = owner;
            this.method = method;
            this.descriptor = descriptor;
            this.checkcast = checkcast;
            this.requiredReceiverType = requiredReceiverType;
        }
    }

    private static final Set<String> COLLECTION_SHADOW_OWNERS = unmodifiableSet(
            "java/lang/Iterable",
            "java/util/Collection",
            "java/util/List",
            "java/util/Set",
            "java/util/SortedSet",
            "java/util/NavigableSet",
            "java/util/Queue",
            "java/util/Deque",
            "java/util/Vector",
            "java/util/Stack",
            "java/util/Map",
            "java/util/SortedMap",
            "java/util/NavigableMap",
            "java/util/concurrent/ConcurrentMap",
            "java/util/concurrent/ConcurrentNavigableMap",
            "java/util/concurrent/ConcurrentHashMap",
            "java/util/Hashtable",
            "java/util/Properties",
            "java/util/Dictionary",
            "java/util/concurrent/CopyOnWriteArrayList",
            "java/util/concurrent/CopyOnWriteArraySet",
            "java/util/AbstractCollection",
            "java/util/AbstractList",
            "java/util/AbstractSet",
            "java/util/AbstractMap",
            "java/lang/StringBuffer"
    );

    private static final Set<String> COLLECTION_ITERABLE_OWNERS = unmodifiableSet(
            "java/lang/Iterable",
            "java/util/Collection",
            "java/util/List",
            "java/util/Set",
            "java/util/SortedSet",
            "java/util/NavigableSet",
            "java/util/Queue",
            "java/util/Deque",
            "java/util/Vector",
            "java/util/Stack",
            "java/util/concurrent/CopyOnWriteArrayList",
            "java/util/concurrent/CopyOnWriteArraySet",
            "java/util/AbstractCollection",
            "java/util/AbstractList",
            "java/util/AbstractSet"
    );

    private static final Set<String> MAP_SHADOW_OWNERS = unmodifiableSet(
            "java/util/Map",
            "java/util/SortedMap",
            "java/util/NavigableMap",
            "java/util/concurrent/ConcurrentMap",
            "java/util/concurrent/ConcurrentNavigableMap",
            "java/util/concurrent/ConcurrentHashMap",
            "java/util/Hashtable",
            "java/util/Properties",
            "java/util/AbstractMap"
    );

    private static final Set<String> CONCRETE_UNSAFE_COLLECTION_OWNERS = unmodifiableSet(
            "java/util/ArrayList",
            "java/util/LinkedList",
            "java/util/HashSet",
            "java/util/LinkedHashSet",
            "java/util/TreeSet",
            "java/util/ArrayDeque",
            "java/util/PriorityQueue"
    );

    private static final Set<String> CONCRETE_UNSAFE_MAP_OWNERS = unmodifiableSet(
            "java/util/HashMap",
            "java/util/LinkedHashMap",
            "java/util/TreeMap",
            "java/util/IdentityHashMap",
            "java/util/WeakHashMap"
    );

    private static final Map<String, HookSpec> COLLECTION_METHOD_HOOKS = buildCollectionMethodHooks();
    private static final Map<String, HookSpec> MAP_METHOD_HOOKS = buildMapMethodHooks();
    private static final Map<String, HookSpec> STRING_BUFFER_HOOKS = buildStringBufferHooks();

    private static void putHook(Map<String, HookSpec> m, String name, String origDesc, String hookMethod, String receiverInternal) {
        putHook(m, name, origDesc, hookMethod, receiverInternal, null);
    }

    private static void putRewindHook(
            Map<String, HookSpec> m, String name, String origDesc, String hookMethod, String receiverInternal) {
        int rp = origDesc.indexOf(')');
        String hookDesc = "(L" + receiverInternal + ";" + origDesc.substring(1, rp)
                + "Ljava/lang/String;I)" + origDesc.substring(rp + 1);
        m.put(name + origDesc, new HookSpec(HOOKS, hookMethod, hookDesc, null, receiverInternal));
    }

    private static void putHook(
            Map<String, HookSpec> m, String name, String origDesc,
            String hookMethod, String receiverInternal, String checkcast) {
        int rp = origDesc.indexOf(')');
        String hookDesc = "(L" + receiverInternal + ";" + origDesc.substring(1, rp)
                + "Ljava/lang/String;I)" + origDesc.substring(rp + 1);
        if (checkcast != null) {
            // Adjust return type in hookDesc if checkcast is used on covariant return
            // Caller passes explicit hookReturnDesc overload when needed
        }
        m.put(name + origDesc, new HookSpec(COLLECTION_HOOKS, hookMethod, hookDesc, checkcast, receiverInternal));
    }

    private static void putHookCustom(
            Map<String, HookSpec> m, String name, String origDesc,
            String hookMethod, String hookDesc, String checkcast) {
        String receiverInternal = extractFirstParamInternalType(hookDesc);
        m.put(name + origDesc, new HookSpec(COLLECTION_HOOKS, hookMethod, hookDesc, checkcast, receiverInternal));
    }

    private static String extractFirstParamInternalType(String hookDesc) {
        if (hookDesc != null && hookDesc.startsWith("(L")) {
            int semi = hookDesc.indexOf(';');
            if (semi > 2) {
                return hookDesc.substring(2, semi);
            }
        }
        return null;
    }

    private static Map<String, HookSpec> buildCollectionMethodHooks() {
        Map<String, HookSpec> m = new HashMap<>();
        String IT = "java/lang/Iterable";
        String COL = "java/util/Collection";
        String LIST = "java/util/List";
        String SSET = "java/util/SortedSet";
        String NSET = "java/util/NavigableSet";
        String Q = "java/util/Queue";
        String DQ = "java/util/Deque";

        putHook(m, "iterator", "()Ljava/util/Iterator;", "iterableIterator", IT);
        putHook(m, "forEach", "(Ljava/util/function/Consumer;)V", "iterableForEach", IT);
        putHook(m, "spliterator", "()Ljava/util/Spliterator;", "iterableSpliterator", IT);

        putHook(m, "size", "()I", "collectionSize", COL);
        putHook(m, "isEmpty", "()Z", "collectionIsEmpty", COL);
        putHook(m, "contains", "(Ljava/lang/Object;)Z", "collectionContains", COL);
        putHook(m, "toArray", "()[Ljava/lang/Object;", "collectionToArray", COL);
        putHook(m, "toArray", "([Ljava/lang/Object;)[Ljava/lang/Object;", "collectionToArray", COL);
        putHook(m, "toArray", "(Ljava/util/function/IntFunction;)[Ljava/lang/Object;", "collectionToArray", COL);
        putHook(m, "add", "(Ljava/lang/Object;)Z", "collectionAdd", COL);
        putHook(m, "remove", "(Ljava/lang/Object;)Z", "collectionRemove", COL);
        putHook(m, "containsAll", "(Ljava/util/Collection;)Z", "collectionContainsAll", COL);
        putHook(m, "addAll", "(Ljava/util/Collection;)Z", "collectionAddAll", COL);
        putHook(m, "removeAll", "(Ljava/util/Collection;)Z", "collectionRemoveAll", COL);
        putHook(m, "retainAll", "(Ljava/util/Collection;)Z", "collectionRetainAll", COL);
        putHook(m, "removeIf", "(Ljava/util/function/Predicate;)Z", "collectionRemoveIf", COL);
        putHook(m, "clear", "()V", "collectionClear", COL);
        putHook(m, "equals", "(Ljava/lang/Object;)Z", "collectionEquals", COL);
        putHook(m, "hashCode", "()I", "collectionHashCode", COL);
        putHook(m, "stream", "()Ljava/util/stream/Stream;", "collectionStream", COL);
        putHook(m, "parallelStream", "()Ljava/util/stream/Stream;", "collectionParallelStream", COL);
        putHook(m, "toString", "()Ljava/lang/String;", "objectToString", "java/lang/Object");

        putHook(m, "addAll", "(ILjava/util/Collection;)Z", "listAddAll", LIST);
        putHook(m, "replaceAll", "(Ljava/util/function/UnaryOperator;)V", "listReplaceAll", LIST);
        putHook(m, "sort", "(Ljava/util/Comparator;)V", "listSort", LIST);
        putHook(m, "get", "(I)Ljava/lang/Object;", "listGet", LIST);
        putHook(m, "set", "(ILjava/lang/Object;)Ljava/lang/Object;", "listSet", LIST);
        putHook(m, "add", "(ILjava/lang/Object;)V", "listAdd", LIST);
        putHook(m, "remove", "(I)Ljava/lang/Object;", "listRemove", LIST);
        putHook(m, "indexOf", "(Ljava/lang/Object;)I", "listIndexOf", LIST);
        putHook(m, "lastIndexOf", "(Ljava/lang/Object;)I", "listLastIndexOf", LIST);
        putHook(m, "listIterator", "()Ljava/util/ListIterator;", "listListIterator", LIST);
        putHook(m, "listIterator", "(I)Ljava/util/ListIterator;", "listListIterator", LIST);
        putHook(m, "subList", "(II)Ljava/util/List;", "listSubList", LIST);

        putHook(m, "comparator", "()Ljava/util/Comparator;", "sortedSetComparator", SSET);
        putHook(m, "subSet", "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/util/SortedSet;", "sortedSetSubSet", SSET);
        putHook(m, "headSet", "(Ljava/lang/Object;)Ljava/util/SortedSet;", "sortedSetHeadSet", SSET);
        putHook(m, "tailSet", "(Ljava/lang/Object;)Ljava/util/SortedSet;", "sortedSetTailSet", SSET);
        putHook(m, "first", "()Ljava/lang/Object;", "sortedSetFirst", SSET);
        putHook(m, "last", "()Ljava/lang/Object;", "sortedSetLast", SSET);

        putHook(m, "lower", "(Ljava/lang/Object;)Ljava/lang/Object;", "navigableSetLower", NSET);
        putHook(m, "floor", "(Ljava/lang/Object;)Ljava/lang/Object;", "navigableSetFloor", NSET);
        putHook(m, "ceiling", "(Ljava/lang/Object;)Ljava/lang/Object;", "navigableSetCeiling", NSET);
        putHook(m, "higher", "(Ljava/lang/Object;)Ljava/lang/Object;", "navigableSetHigher", NSET);
        putHook(m, "pollFirst", "()Ljava/lang/Object;", "navigableSetPollFirst", NSET);
        putHook(m, "pollLast", "()Ljava/lang/Object;", "navigableSetPollLast", NSET);
        putHook(m, "descendingSet", "()Ljava/util/NavigableSet;", "navigableSetDescendingSet", NSET);
        putHook(m, "descendingIterator", "()Ljava/util/Iterator;", "navigableSetDescendingIterator", NSET);
        putHook(m, "subSet", "(Ljava/lang/Object;ZLjava/lang/Object;Z)Ljava/util/NavigableSet;", "navigableSetSubSet", NSET);
        putHook(m, "headSet", "(Ljava/lang/Object;Z)Ljava/util/NavigableSet;", "navigableSetHeadSet", NSET);
        putHook(m, "tailSet", "(Ljava/lang/Object;Z)Ljava/util/NavigableSet;", "navigableSetTailSet", NSET);

        putHook(m, "offer", "(Ljava/lang/Object;)Z", "queueOffer", Q);
        putHook(m, "remove", "()Ljava/lang/Object;", "queueRemove", Q);
        putHook(m, "poll", "()Ljava/lang/Object;", "queuePoll", Q);
        putHook(m, "element", "()Ljava/lang/Object;", "queueElement", Q);
        putHook(m, "peek", "()Ljava/lang/Object;", "queuePeek", Q);

        putHook(m, "addFirst", "(Ljava/lang/Object;)V", "dequeAddFirst", DQ);
        putHook(m, "addLast", "(Ljava/lang/Object;)V", "dequeAddLast", DQ);
        putHook(m, "offerFirst", "(Ljava/lang/Object;)Z", "dequeOfferFirst", DQ);
        putHook(m, "offerLast", "(Ljava/lang/Object;)Z", "dequeOfferLast", DQ);
        putHook(m, "removeFirst", "()Ljava/lang/Object;", "dequeRemoveFirst", DQ);
        putHook(m, "removeLast", "()Ljava/lang/Object;", "dequeRemoveLast", DQ);
        putHook(m, "pollFirst", "()Ljava/lang/Object;", "dequePollFirst", DQ);
        putHook(m, "pollLast", "()Ljava/lang/Object;", "dequePollLast", DQ);
        putHook(m, "getFirst", "()Ljava/lang/Object;", "dequeGetFirst", DQ);
        putHook(m, "getLast", "()Ljava/lang/Object;", "dequeGetLast", DQ);
        putHook(m, "peekFirst", "()Ljava/lang/Object;", "dequePeekFirst", DQ);
        putHook(m, "peekLast", "()Ljava/lang/Object;", "dequePeekLast", DQ);
        putHook(m, "removeFirstOccurrence", "(Ljava/lang/Object;)Z", "dequeRemoveFirstOccurrence", DQ);
        putHook(m, "removeLastOccurrence", "(Ljava/lang/Object;)Z", "dequeRemoveLastOccurrence", DQ);
        putHook(m, "push", "(Ljava/lang/Object;)V", "dequePush", DQ);
        putHook(m, "pop", "()Ljava/lang/Object;", "dequePop", DQ);
        return Collections.unmodifiableMap(m);
    }

    private static Map<String, HookSpec> buildMapMethodHooks() {
        Map<String, HookSpec> m = new HashMap<>();
        String MAP = "java/util/Map";
        String SMAP = "java/util/SortedMap";
        String NMAP = "java/util/NavigableMap";
        String CNMAP = "java/util/concurrent/ConcurrentNavigableMap";

        putHook(m, "size", "()I", "mapSize", MAP);
        putHook(m, "isEmpty", "()Z", "mapIsEmpty", MAP);
        putHook(m, "containsKey", "(Ljava/lang/Object;)Z", "mapContainsKey", MAP);
        putHook(m, "containsValue", "(Ljava/lang/Object;)Z", "mapContainsValue", MAP);
        putHook(m, "get", "(Ljava/lang/Object;)Ljava/lang/Object;", "mapGet", MAP);
        putRewindHook(m, "put", "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;", "mapPut", MAP);
        putRewindHook(m, "remove", "(Ljava/lang/Object;)Ljava/lang/Object;", "mapRemove", MAP);
        putHook(m, "putAll", "(Ljava/util/Map;)V", "mapPutAll", MAP);
        putHook(m, "clear", "()V", "mapClear", MAP);
        putHook(m, "keySet", "()Ljava/util/Set;", "mapKeySet", MAP);
        putHookCustom(m, "keySet", "()Ljava/util/NavigableSet;", "mapKeySet",
                "(Ljava/util/Map;Ljava/lang/String;I)Ljava/util/Set;", "java/util/NavigableSet");
        putHook(m, "values", "()Ljava/util/Collection;", "mapValues", MAP);
        putHook(m, "entrySet", "()Ljava/util/Set;", "mapEntrySet", MAP);
        putHook(m, "equals", "(Ljava/lang/Object;)Z", "mapEquals", MAP);
        putHook(m, "hashCode", "()I", "mapHashCode", MAP);
        putHook(m, "toString", "()Ljava/lang/String;", "objectToString", "java/lang/Object");
        putHook(m, "getOrDefault", "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;", "mapGetOrDefault", MAP);
        putHook(m, "forEach", "(Ljava/util/function/BiConsumer;)V", "mapForEach", MAP);
        putHook(m, "replaceAll", "(Ljava/util/function/BiFunction;)V", "mapReplaceAll", MAP);
        putHook(m, "putIfAbsent", "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;", "mapPutIfAbsent", MAP);
        putRewindHook(m, "remove", "(Ljava/lang/Object;Ljava/lang/Object;)Z", "mapRemove", MAP);
        putRewindHook(m, "replace", "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;)Z", "mapReplace", MAP);
        putRewindHook(m, "replace", "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;", "mapReplace", MAP);
        putHook(m, "computeIfAbsent", "(Ljava/lang/Object;Ljava/util/function/Function;)Ljava/lang/Object;", "mapComputeIfAbsent", MAP);
        putHook(m, "computeIfPresent", "(Ljava/lang/Object;Ljava/util/function/BiFunction;)Ljava/lang/Object;", "mapComputeIfPresent", MAP);
        putHook(m, "compute", "(Ljava/lang/Object;Ljava/util/function/BiFunction;)Ljava/lang/Object;", "mapCompute", MAP);
        putHook(m, "merge", "(Ljava/lang/Object;Ljava/lang/Object;Ljava/util/function/BiFunction;)Ljava/lang/Object;", "mapMerge", MAP);

        putHook(m, "comparator", "()Ljava/util/Comparator;", "sortedMapComparator", SMAP);
        putHook(m, "subMap", "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/util/SortedMap;", "sortedMapSubMap", SMAP);
        putHook(m, "headMap", "(Ljava/lang/Object;)Ljava/util/SortedMap;", "sortedMapHeadMap", SMAP);
        putHook(m, "tailMap", "(Ljava/lang/Object;)Ljava/util/SortedMap;", "sortedMapTailMap", SMAP);
        putHookCustom(m, "subMap", "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/util/concurrent/ConcurrentNavigableMap;",
                "sortedMapSubMap", "(Ljava/util/SortedMap;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;I)Ljava/util/SortedMap;", CNMAP);
        putHookCustom(m, "headMap", "(Ljava/lang/Object;)Ljava/util/concurrent/ConcurrentNavigableMap;",
                "sortedMapHeadMap", "(Ljava/util/SortedMap;Ljava/lang/Object;Ljava/lang/String;I)Ljava/util/SortedMap;", CNMAP);
        putHookCustom(m, "tailMap", "(Ljava/lang/Object;)Ljava/util/concurrent/ConcurrentNavigableMap;",
                "sortedMapTailMap", "(Ljava/util/SortedMap;Ljava/lang/Object;Ljava/lang/String;I)Ljava/util/SortedMap;", CNMAP);
        putHook(m, "firstKey", "()Ljava/lang/Object;", "sortedMapFirstKey", SMAP);
        putHook(m, "lastKey", "()Ljava/lang/Object;", "sortedMapLastKey", SMAP);

        putHook(m, "lowerEntry", "(Ljava/lang/Object;)Ljava/util/Map$Entry;", "navigableMapLowerEntry", NMAP);
        putHook(m, "lowerKey", "(Ljava/lang/Object;)Ljava/lang/Object;", "navigableMapLowerKey", NMAP);
        putHook(m, "floorEntry", "(Ljava/lang/Object;)Ljava/util/Map$Entry;", "navigableMapFloorEntry", NMAP);
        putHook(m, "floorKey", "(Ljava/lang/Object;)Ljava/lang/Object;", "navigableMapFloorKey", NMAP);
        putHook(m, "ceilingEntry", "(Ljava/lang/Object;)Ljava/util/Map$Entry;", "navigableMapCeilingEntry", NMAP);
        putHook(m, "ceilingKey", "(Ljava/lang/Object;)Ljava/lang/Object;", "navigableMapCeilingKey", NMAP);
        putHook(m, "higherEntry", "(Ljava/lang/Object;)Ljava/util/Map$Entry;", "navigableMapHigherEntry", NMAP);
        putHook(m, "higherKey", "(Ljava/lang/Object;)Ljava/lang/Object;", "navigableMapHigherKey", NMAP);
        putHook(m, "firstEntry", "()Ljava/util/Map$Entry;", "navigableMapFirstEntry", NMAP);
        putHook(m, "lastEntry", "()Ljava/util/Map$Entry;", "navigableMapLastEntry", NMAP);
        putHook(m, "pollFirstEntry", "()Ljava/util/Map$Entry;", "navigableMapPollFirstEntry", NMAP);
        putHook(m, "pollLastEntry", "()Ljava/util/Map$Entry;", "navigableMapPollLastEntry", NMAP);
        putHook(m, "descendingMap", "()Ljava/util/NavigableMap;", "navigableMapDescendingMap", NMAP);
        putHookCustom(m, "descendingMap", "()Ljava/util/concurrent/ConcurrentNavigableMap;",
                "navigableMapDescendingMap", "(Ljava/util/NavigableMap;Ljava/lang/String;I)Ljava/util/NavigableMap;", CNMAP);
        putHook(m, "navigableKeySet", "()Ljava/util/NavigableSet;", "navigableMapNavigableKeySet", NMAP);
        putHook(m, "descendingKeySet", "()Ljava/util/NavigableSet;", "navigableMapDescendingKeySet", NMAP);
        putHook(m, "subMap", "(Ljava/lang/Object;ZLjava/lang/Object;Z)Ljava/util/NavigableMap;", "navigableMapSubMap", NMAP);
        putHook(m, "headMap", "(Ljava/lang/Object;Z)Ljava/util/NavigableMap;", "navigableMapHeadMap", NMAP);
        putHook(m, "tailMap", "(Ljava/lang/Object;Z)Ljava/util/NavigableMap;", "navigableMapTailMap", NMAP);
        putHookCustom(m, "subMap", "(Ljava/lang/Object;ZLjava/lang/Object;Z)Ljava/util/concurrent/ConcurrentNavigableMap;",
                "navigableMapSubMap", "(Ljava/util/NavigableMap;Ljava/lang/Object;ZLjava/lang/Object;ZLjava/lang/String;I)Ljava/util/NavigableMap;", CNMAP);
        putHookCustom(m, "headMap", "(Ljava/lang/Object;Z)Ljava/util/concurrent/ConcurrentNavigableMap;",
                "navigableMapHeadMap", "(Ljava/util/NavigableMap;Ljava/lang/Object;ZLjava/lang/String;I)Ljava/util/NavigableMap;", CNMAP);
        putHookCustom(m, "tailMap", "(Ljava/lang/Object;Z)Ljava/util/concurrent/ConcurrentNavigableMap;",
                "navigableMapTailMap", "(Ljava/util/NavigableMap;Ljava/lang/Object;ZLjava/lang/String;I)Ljava/util/NavigableMap;", CNMAP);
        return Collections.unmodifiableMap(m);
    }

    private static Map<String, HookSpec> buildStringBufferHooks() {
        Map<String, HookSpec> m = new HashMap<>();
        String SB = "java/lang/StringBuffer";
        putHook(m, "length", "()I", "sbLength", SB);
        putHook(m, "charAt", "(I)C", "sbCharAt", SB);
        putHook(m, "setLength", "(I)V", "sbSetLength", SB);
        putHook(m, "setCharAt", "(IC)V", "sbSetCharAt", SB);
        putHook(m, "append", "(Ljava/lang/Object;)Ljava/lang/StringBuffer;", "sbAppend", SB);
        putHook(m, "append", "(Ljava/lang/String;)Ljava/lang/StringBuffer;", "sbAppend", SB);
        putHook(m, "append", "(Ljava/lang/StringBuffer;)Ljava/lang/StringBuffer;", "sbAppend", SB);
        putHook(m, "append", "(Ljava/lang/CharSequence;)Ljava/lang/StringBuffer;", "sbAppend", SB);
        putHook(m, "append", "(Ljava/lang/CharSequence;II)Ljava/lang/StringBuffer;", "sbAppend", SB);
        putHook(m, "append", "([C)Ljava/lang/StringBuffer;", "sbAppend", SB);
        putHook(m, "append", "([CII)Ljava/lang/StringBuffer;", "sbAppend", SB);
        putHook(m, "append", "(Z)Ljava/lang/StringBuffer;", "sbAppend", SB);
        putHook(m, "append", "(C)Ljava/lang/StringBuffer;", "sbAppend", SB);
        putHook(m, "append", "(I)Ljava/lang/StringBuffer;", "sbAppend", SB);
        putHook(m, "append", "(J)Ljava/lang/StringBuffer;", "sbAppend", SB);
        putHook(m, "append", "(F)Ljava/lang/StringBuffer;", "sbAppend", SB);
        putHook(m, "append", "(D)Ljava/lang/StringBuffer;", "sbAppend", SB);
        putHook(m, "delete", "(II)Ljava/lang/StringBuffer;", "sbDelete", SB);
        putHook(m, "deleteCharAt", "(I)Ljava/lang/StringBuffer;", "sbDeleteCharAt", SB);
        putHook(m, "replace", "(IILjava/lang/String;)Ljava/lang/StringBuffer;", "sbReplace", SB);
        putHook(m, "reverse", "()Ljava/lang/StringBuffer;", "sbReverse", SB);
        putHook(m, "substring", "(I)Ljava/lang/String;", "sbSubstring", SB);
        putHook(m, "substring", "(II)Ljava/lang/String;", "sbSubstring", SB);
        putHook(m, "toString", "()Ljava/lang/String;", "objectToString", "java/lang/Object");
        return Collections.unmodifiableMap(m);
    }

    private static final Map<String, HookSpec> DICTIONARY_HOOKS = buildDictionaryHooks();
    private static final Map<String, HookSpec> VECTOR_HOOKS = buildVectorHooks();
    private static final Map<String, HookSpec> STACK_HOOKS = buildStackHooks();
    private static final Map<String, HookSpec> COW_HOOKS = buildCowHooks();
    private static final Map<String, HookSpec> HASHTABLE_HOOKS = buildHashtableHooks();
    private static final Map<String, HookSpec> PROPERTIES_HOOKS = buildPropertiesHooks();
    private static final Map<String, HookSpec> CHM_HOOKS = buildChmHooks();

    private static Map<String, HookSpec> buildDictionaryHooks() {
        Map<String, HookSpec> m = new HashMap<>();
        String D = "java/util/Dictionary";
        putHook(m, "size", "()I", "dictionarySize", D);
        putHook(m, "isEmpty", "()Z", "dictionaryIsEmpty", D);
        putHook(m, "keys", "()Ljava/util/Enumeration;", "dictionaryKeys", D);
        putHook(m, "elements", "()Ljava/util/Enumeration;", "dictionaryElements", D);
        putHook(m, "get", "(Ljava/lang/Object;)Ljava/lang/Object;", "dictionaryGet", D);
        putHook(m, "put", "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;", "dictionaryPut", D);
        putHook(m, "remove", "(Ljava/lang/Object;)Ljava/lang/Object;", "dictionaryRemove", D);
        putHook(m, "toString", "()Ljava/lang/String;", "objectToString", "java/lang/Object");
        return Collections.unmodifiableMap(m);
    }

    private static Map<String, HookSpec> buildVectorHooks() {
        Map<String, HookSpec> m = new HashMap<>();
        String V = "java/util/Vector";
        putHook(m, "copyInto", "([Ljava/lang/Object;)V", "vectorCopyInto", V);
        putHook(m, "trimToSize", "()V", "vectorTrimToSize", V);
        putHook(m, "ensureCapacity", "(I)V", "vectorEnsureCapacity", V);
        putHook(m, "setSize", "(I)V", "vectorSetSize", V);
        putHook(m, "capacity", "()I", "vectorCapacity", V);
        putHook(m, "elements", "()Ljava/util/Enumeration;", "vectorElements", V);
        putHook(m, "indexOf", "(Ljava/lang/Object;I)I", "vectorIndexOf", V);
        putHook(m, "lastIndexOf", "(Ljava/lang/Object;I)I", "vectorLastIndexOf", V);
        putHook(m, "elementAt", "(I)Ljava/lang/Object;", "vectorElementAt", V);
        putHook(m, "firstElement", "()Ljava/lang/Object;", "vectorFirstElement", V);
        putHook(m, "lastElement", "()Ljava/lang/Object;", "vectorLastElement", V);
        putHook(m, "setElementAt", "(Ljava/lang/Object;I)V", "vectorSetElementAt", V);
        putHook(m, "removeElementAt", "(I)V", "vectorRemoveElementAt", V);
        putHook(m, "insertElementAt", "(Ljava/lang/Object;I)V", "vectorInsertElementAt", V);
        putHook(m, "addElement", "(Ljava/lang/Object;)V", "vectorAddElement", V);
        putHook(m, "removeElement", "(Ljava/lang/Object;)Z", "vectorRemoveElement", V);
        putHook(m, "removeAllElements", "()V", "vectorRemoveAllElements", V);
        putHook(m, "clone", "()Ljava/lang/Object;", "vectorClone", V);
        return Collections.unmodifiableMap(m);
    }

    private static Map<String, HookSpec> buildStackHooks() {
        Map<String, HookSpec> m = new HashMap<>();
        String S = "java/util/Stack";
        putHook(m, "push", "(Ljava/lang/Object;)Ljava/lang/Object;", "stackPush", S);
        putHook(m, "pop", "()Ljava/lang/Object;", "stackPop", S);
        putHook(m, "peek", "()Ljava/lang/Object;", "stackPeek", S);
        putHook(m, "empty", "()Z", "stackEmpty", S);
        putHook(m, "search", "(Ljava/lang/Object;)I", "stackSearch", S);
        return Collections.unmodifiableMap(m);
    }

    private static Map<String, HookSpec> buildCowHooks() {
        Map<String, HookSpec> m = new HashMap<>();
        String C = "java/util/concurrent/CopyOnWriteArrayList";
        putHook(m, "addIfAbsent", "(Ljava/lang/Object;)Z", "cowAddIfAbsent", C);
        putHook(m, "addAllAbsent", "(Ljava/util/Collection;)I", "cowAddAllAbsent", C);
        putHook(m, "indexOf", "(Ljava/lang/Object;I)I", "cowIndexOf", C);
        putHook(m, "lastIndexOf", "(Ljava/lang/Object;I)I", "cowLastIndexOf", C);
        putHook(m, "clone", "()Ljava/lang/Object;", "cowClone", C);
        return Collections.unmodifiableMap(m);
    }

    private static Map<String, HookSpec> buildHashtableHooks() {
        Map<String, HookSpec> m = new HashMap<>();
        String H = "java/util/Hashtable";
        putHook(m, "contains", "(Ljava/lang/Object;)Z", "hashtableContains", H);
        putHook(m, "keys", "()Ljava/util/Enumeration;", "hashtableKeys", H);
        putHook(m, "elements", "()Ljava/util/Enumeration;", "hashtableElements", H);
        putHook(m, "clone", "()Ljava/lang/Object;", "hashtableClone", H);
        return Collections.unmodifiableMap(m);
    }

    private static Map<String, HookSpec> buildPropertiesHooks() {
        Map<String, HookSpec> m = new HashMap<>();
        String P = "java/util/Properties";
        putHook(m, "setProperty", "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/Object;", "propertiesSetProperty", P);
        putHook(m, "getProperty", "(Ljava/lang/String;)Ljava/lang/String;", "propertiesGetProperty", P);
        putHook(m, "getProperty", "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;", "propertiesGetProperty", P);
        putHook(m, "propertyNames", "()Ljava/util/Enumeration;", "propertiesPropertyNames", P);
        putHook(m, "stringPropertyNames", "()Ljava/util/Set;", "propertiesStringPropertyNames", P);
        putHook(m, "list", "(Ljava/io/PrintStream;)V", "propertiesList", P);
        putHook(m, "list", "(Ljava/io/PrintWriter;)V", "propertiesList", P);
        putHook(m, "load", "(Ljava/io/Reader;)V", "propertiesLoad", P);
        putHook(m, "load", "(Ljava/io/InputStream;)V", "propertiesLoad", P);
        putHook(m, "store", "(Ljava/io/Writer;Ljava/lang/String;)V", "propertiesStore", P);
        putHook(m, "store", "(Ljava/io/OutputStream;Ljava/lang/String;)V", "propertiesStore", P);
        return Collections.unmodifiableMap(m);
    }

    private static Map<String, HookSpec> buildChmHooks() {
        Map<String, HookSpec> m = new HashMap<>();
        String C = "java/util/concurrent/ConcurrentHashMap";
        putHook(m, "contains", "(Ljava/lang/Object;)Z", "chmContains", C);
        putHook(m, "mappingCount", "()J", "chmMappingCount", C);
        putHook(m, "keys", "()Ljava/util/Enumeration;", "chmKeys", C);
        putHook(m, "elements", "()Ljava/util/Enumeration;", "chmElements", C);
        putHook(m, "keySet", "()Ljava/util/concurrent/ConcurrentHashMap$KeySetView;", "chmKeySetView", C);
        putHook(m, "keySet", "(Ljava/lang/Object;)Ljava/util/concurrent/ConcurrentHashMap$KeySetView;", "chmKeySetView", C);
        putHook(m, "forEach", "(JLjava/util/function/BiConsumer;)V", "chmForEach", C);
        putHook(m, "forEach", "(JLjava/util/function/BiFunction;Ljava/util/function/Consumer;)V", "chmForEach", C);
        putHook(m, "search", "(JLjava/util/function/BiFunction;)Ljava/lang/Object;", "chmSearch", C);
        putHook(m, "reduce", "(JLjava/util/function/BiFunction;Ljava/util/function/BiFunction;)Ljava/lang/Object;", "chmReduce", C);
        putHook(m, "reduceToDouble", "(JLjava/util/function/ToDoubleBiFunction;DLjava/util/function/DoubleBinaryOperator;)D", "chmReduceToDouble", C);
        putHook(m, "reduceToLong", "(JLjava/util/function/ToLongBiFunction;JLjava/util/function/LongBinaryOperator;)J", "chmReduceToLong", C);
        putHook(m, "reduceToInt", "(JLjava/util/function/ToIntBiFunction;ILjava/util/function/IntBinaryOperator;)I", "chmReduceToInt", C);
        putHook(m, "forEachKey", "(JLjava/util/function/Consumer;)V", "chmForEachKey", C);
        putHook(m, "forEachKey", "(JLjava/util/function/Function;Ljava/util/function/Consumer;)V", "chmForEachKey", C);
        putHook(m, "searchKeys", "(JLjava/util/function/Function;)Ljava/lang/Object;", "chmSearchKeys", C);
        putHook(m, "reduceKeys", "(JLjava/util/function/BiFunction;)Ljava/lang/Object;", "chmReduceKeys", C);
        putHook(m, "reduceKeys", "(JLjava/util/function/Function;Ljava/util/function/BiFunction;)Ljava/lang/Object;", "chmReduceKeys", C);
        putHook(m, "reduceKeysToDouble", "(JLjava/util/function/ToDoubleFunction;DLjava/util/function/DoubleBinaryOperator;)D", "chmReduceKeysToDouble", C);
        putHook(m, "reduceKeysToLong", "(JLjava/util/function/ToLongFunction;JLjava/util/function/LongBinaryOperator;)J", "chmReduceKeysToLong", C);
        putHook(m, "reduceKeysToInt", "(JLjava/util/function/ToIntFunction;ILjava/util/function/IntBinaryOperator;)I", "chmReduceKeysToInt", C);
        putHook(m, "forEachValue", "(JLjava/util/function/Consumer;)V", "chmForEachValue", C);
        putHook(m, "forEachValue", "(JLjava/util/function/Function;Ljava/util/function/Consumer;)V", "chmForEachValue", C);
        putHook(m, "searchValues", "(JLjava/util/function/Function;)Ljava/lang/Object;", "chmSearchValues", C);
        putHook(m, "reduceValues", "(JLjava/util/function/BiFunction;)Ljava/lang/Object;", "chmReduceValues", C);
        putHook(m, "reduceValues", "(JLjava/util/function/Function;Ljava/util/function/BiFunction;)Ljava/lang/Object;", "chmReduceValues", C);
        putHook(m, "reduceValuesToDouble", "(JLjava/util/function/ToDoubleFunction;DLjava/util/function/DoubleBinaryOperator;)D", "chmReduceValuesToDouble", C);
        putHook(m, "reduceValuesToLong", "(JLjava/util/function/ToLongFunction;JLjava/util/function/LongBinaryOperator;)J", "chmReduceValuesToLong", C);
        putHook(m, "reduceValuesToInt", "(JLjava/util/function/ToIntFunction;ILjava/util/function/IntBinaryOperator;)I", "chmReduceValuesToInt", C);
        putHook(m, "forEachEntry", "(JLjava/util/function/Consumer;)V", "chmForEachEntry", C);
        putHook(m, "forEachEntry", "(JLjava/util/function/Function;Ljava/util/function/Consumer;)V", "chmForEachEntry", C);
        putHook(m, "searchEntries", "(JLjava/util/function/Function;)Ljava/lang/Object;", "chmSearchEntries", C);
        putHook(m, "reduceEntries", "(JLjava/util/function/BiFunction;)Ljava/util/Map$Entry;", "chmReduceEntries", C);
        putHook(m, "reduceEntries", "(JLjava/util/function/Function;Ljava/util/function/BiFunction;)Ljava/lang/Object;", "chmReduceEntries", C);
        putHook(m, "reduceEntriesToDouble", "(JLjava/util/function/ToDoubleFunction;DLjava/util/function/DoubleBinaryOperator;)D", "chmReduceEntriesToDouble", C);
        putHook(m, "reduceEntriesToLong", "(JLjava/util/function/ToLongFunction;JLjava/util/function/LongBinaryOperator;)J", "chmReduceEntriesToLong", C);
        putHook(m, "reduceEntriesToInt", "(JLjava/util/function/ToIntFunction;ILjava/util/function/IntBinaryOperator;)I", "chmReduceEntriesToInt", C);
        return Collections.unmodifiableMap(m);
    }

    private static final Set<String> MAP_SHUFFLE_OWNERS = unmodifiableSet(
            "java/util/HashMap",
            "java/util/concurrent/ConcurrentHashMap",
            "java/util/concurrent/ConcurrentMap",
            "java/util/WeakHashMap",
            "java/util/IdentityHashMap",
            "java/util/Hashtable",
            "java/util/AbstractMap"
    );

    private static final Set<String> MAP_CTA_OWNERS = unmodifiableSet(
            "java/util/Map",
            "java/util/concurrent/ConcurrentMap",
            "java/util/concurrent/ConcurrentHashMap",
            "java/util/HashMap"
    );

    private static final Set<String> COLLECTION_ITERATOR_SHUFFLE_OWNERS = unmodifiableSet(
            "java/lang/Iterable",
            "java/util/Collection",
            "java/util/Set",
            "java/util/HashSet",
            "java/util/concurrent/ConcurrentHashMap$KeySetView"
    );

    private static final Set<String> COLLECTION_STREAM_SHUFFLE_OWNERS = unmodifiableSet(
            "java/util/Collection",
            "java/util/Set",
            "java/util/HashSet"
    );

    private static final Set<String> PARALLEL_STREAM_COLLECTION_OWNERS = unmodifiableSet(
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

    private static final Set<String> LOCK_LOC_OWNERS = unmodifiableSet(
            "java/util/concurrent/locks/Lock",
            "java/util/concurrent/locks/ReentrantLock",
            REWIND_LOCK,
            "java/util/concurrent/locks/Condition"
    );

    private static final Set<String> LOCK_LOC_METHODS = unmodifiableSet(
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

    /** NET D-01: {@code Socket.close/shutdownOutput/shutdownInput()V} call sites route through RewindIoReactor. */
    static String socketLifecycleHook(String name, String desc) {
        if (!"()V".equals(desc)) {
            return null;
        }
        if ("close".equals(name)) {
            return "socketClose";
        }
        if ("shutdownOutput".equals(name)) {
            return "socketShutdownOutput";
        }
        if ("shutdownInput".equals(name)) {
            return "socketShutdownInput";
        }
        return null;
    }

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
                    || REWIND_SERVER_SOCKET.equals(owner)
                    || "java/net/Socket".equals(owner)
                    || REWIND_SOCKET.equals(owner);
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

    private static final Set<String> PURE_VALUE_HASHCODE_OWNERS = unmodifiableSet(
            "java/lang/String",
            "java/lang/Integer",
            "java/lang/Long",
            "java/lang/Double",
            "java/lang/Float",
            "java/lang/Boolean",
            "java/lang/Byte",
            "java/lang/Short",
            "java/lang/Character",
            "java/math/BigInteger",
            "java/math/BigDecimal",
            "java/util/UUID"
    );

    public static final AtomicLong COMPUTE_MAXS_COUNT = new AtomicLong(0L);
    public static final AtomicLong COMPUTE_FRAMES_COUNT = new AtomicLong(0L);
    public static final AtomicLong PURE_METHOD_RAW_COPY_COUNT = new AtomicLong(0L);
    public static volatile String LAST_WRITER_MODE = "";

    private static final String PROCESS_UNDO_SALT =
            Long.toHexString(System.nanoTime()) + "-" + System.identityHashCode(RewindClassTransformer.class);

    private static final String[] TRANSFORMER_FINGERPRINT_CLASSES = {
            "AqsCallSiteRewriter",
            "BytecodeCache",
            "ClassSummaryIndex",
            "ExecutorDescriptorRegistry",
            "FieldMetaCache",
            "MonitorPairingAnalyzer",
            "PreTransformedJarCache",
            "RewindClassTransformer",
            "RewindClassTransformer$FrameworkLifecycleClassVisitor",
            "RewindClassTransformer$FrameworkLifecycleMethodVisitor",
            "RewindClassTransformer$HookSpec",
            "RewindClassTransformer$LoaderAwareClassWriter",
            "RewindClassTransformer$OrdinalTrackingMethodVisitor",
            "RewindClassTransformer$RewindClassVisitor",
            "RewindClassTransformer$RewindMethodVisitor",
            "RewindTypeFilter",
            "ShuffleSinkRewrites",
            "TransformDependencies",
            "TwoPassMethodAnalyzer"
    };

    private static volatile String cachedEffectiveAgentFp;
    private static final AtomicBoolean SURGICAL_STRATEGY_MISMATCH_WARNED = new AtomicBoolean();
    private static final ConcurrentHashMap<String, Boolean> SURGICAL_RESOLUTION_MANIFEST =
            new ConcurrentHashMap<String, Boolean>();

    public static Map<String, Boolean> getSurgicalResolutionSnapshot() {
        return Collections.unmodifiableMap(new HashMap<String, Boolean>(SURGICAL_RESOLUTION_MANIFEST));
    }

    static void resetSurgicalResolutionForTest() {
        SURGICAL_RESOLUTION_MANIFEST.clear();
    }

    static void resetAgentFingerprintCacheForTest() {
        cachedEffectiveAgentFp = null;
    }

    static String resolveExplicitStrategy() {
        String prop = System.getProperty("rewind.strategy");
        if (prop != null && !prop.trim().isEmpty()) {
            return prop.trim();
        }
        String env = System.getenv("REWIND_STRATEGY");
        if (env != null && !env.trim().isEmpty()) {
            return env.trim();
        }
        String cmd = System.getProperty("sun.java.command");
        if (cmd != null && !cmd.trim().isEmpty()) {
            String[] tokens = cmd.trim().split("\\s+");
            for (int i = 0; i < tokens.length; i++) {
                String tok = tokens[i];
                if (tok.startsWith("--strategy=")) {
                    String val = tok.substring("--strategy=".length()).trim();
                    if (!val.isEmpty()) {
                        return val;
                    }
                } else if ("--strategy".equals(tok) && i + 1 < tokens.length) {
                    String val = tokens[i + 1].trim();
                    if (!val.isEmpty()) {
                        return val;
                    }
                }
            }
        }
        return null;
    }

    static boolean isSurgicalModeActive(RewindSurgicalStrategy.TargetSpec surgicalSpec) {
        if (surgicalSpec == null || surgicalSpec.isEmpty()) {
            return false;
        }
        String explicitStrategy = resolveExplicitStrategy();
        if (explicitStrategy != null) {
            return "surgical".equalsIgnoreCase(explicitStrategy);
        }
        return true;
    }

    private static RewindSurgicalStrategy.TargetSpec resolveActiveSurgicalSpec(
            RewindSurgicalStrategy.TargetSpec surgicalSpec
    ) {
        if (surgicalSpec == null || surgicalSpec.isEmpty()) {
            return RewindSurgicalStrategy.TargetSpec.EMPTY;
        }
        if (isSurgicalModeActive(surgicalSpec)) {
            return surgicalSpec;
        }
        if (SURGICAL_STRATEGY_MISMATCH_WARNED.compareAndSet(false, true)) {
            System.err.println("[rewind-agent] Warning: rewind.targetBciSet is set but strategy is '"
                    + resolveExplicitStrategy()
                    + "' (not 'surgical'); ignoring surgical targets and keeping normal instrumentation");
        }
        return RewindSurgicalStrategy.TargetSpec.EMPTY;
    }

    public static String currentAgentFingerprint() {
        return effectiveAgentFingerprint();
    }

    public static String currentJarTransformFlags() {
        String granProp = System.getProperty("rewind.granularity");
        boolean syncGranularity = "sync".equalsIgnoreCase(granProp);
        String lineStepsProp = System.getProperty("rewind.lineSteps");
        boolean lineStepsEnabled = (lineStepsProp != null && !lineStepsProp.trim().isEmpty())
                ? Boolean.parseBoolean(lineStepsProp.trim())
                : "full".equalsIgnoreCase(granProp);
        boolean staleReadsProp = Boolean.getBoolean("rewind.staleReads");
        boolean staticUndoLogEnabled = Boolean.getBoolean("rewind.staticUndoLog");
        ExecutorDescriptorRegistry descriptorRegistry = ExecutorDescriptorRegistry.getCurrent();
        boolean jniObserve = dev.rewind.rt.RewindJniObserver.isEnabled();
        ClassSummaryIndex summaryIndex = ClassSummaryIndex.loadCurrent();
        RewindSurgicalStrategy.TargetSpec surgicalSpec =
                resolveActiveSurgicalSpec(RewindSurgicalStrategy.currentFromSystemProperty());
        return buildJarTransformFlags(
                granProp, syncGranularity, lineStepsEnabled, staleReadsProp, staticUndoLogEnabled,
                descriptorRegistry, jniObserve, summaryIndex, surgicalSpec);
    }

    private static String buildJarTransformFlags(
            String granProp,
            boolean syncGranularity,
            boolean lineStepsEnabled,
            boolean staleReadsProp,
            boolean staticUndoLogEnabled,
            ExecutorDescriptorRegistry descriptorRegistry,
            boolean jniObserve,
            ClassSummaryIndex summaryIndex,
            RewindSurgicalStrategy.TargetSpec surgicalSpec
    ) {
        boolean surgicalMode = isSurgicalModeActive(surgicalSpec);
        return "v12|gran=" + (granProp != null ? granProp : "field")
                + "|sync=" + syncGranularity
                + "|ls=" + lineStepsEnabled
                + "|sr=" + staleReadsProp
                + "|undo=" + staticUndoLogEnabled
                + "|edr=" + descriptorRegistry.getFingerprint()
                + "|jniObs=" + jniObserve
                + "|csum=" + (summaryIndex != null ? summaryIndex.getFingerprint() : "empty")
                + "|surg=" + (surgicalMode ? surgicalSpec.fingerprint() : "none")
                + "|inv=" + dev.rewind.rt.RewindHooks.invalidatedFieldsFingerprint();
    }

    static String computeEffectiveAgentFingerprint(String agentFp, ClassLoader resourceLoader) {
        String base = agentFp != null ? agentFp : "dev-v1";
        try {
            MessageDigest md = MessageDigest.getInstance("SHA-256");
            byte[] buf = new byte[8192];
            for (String name : TRANSFORMER_FINGERPRINT_CLASSES) {
                md.update(name.getBytes(StandardCharsets.UTF_8));
                md.update((byte) 0);
                String resPath = "dev/rewind/agent/" + name + ".class";
                try (InputStream in = resourceLoader != null
                        ? resourceLoader.getResourceAsStream(resPath)
                        : RewindClassTransformer.class.getResourceAsStream(name + ".class")) {
                    if (in != null) {
                        long total = 0L;
                        int n;
                        while ((n = in.read(buf)) >= 0) {
                            if (n > 0) {
                                md.update(buf, 0, n);
                                total += n;
                            }
                        }
                        md.update((byte) 1);
                        md.update(Long.toString(total).getBytes(StandardCharsets.UTF_8));
                    } else {
                        md.update((byte) 0);
                    }
                } catch (IOException ignored) {
                    md.update((byte) 0);
                }
            }
            byte[] digest = md.digest();
            int hexBytes = Math.min(16, digest.length);
            StringBuilder hex = new StringBuilder(hexBytes * 2);
            for (int i = 0; i < hexBytes; i++) {
                int b = digest[i] & 0xFF;
                hex.append(Character.forDigit(b >>> 4, 16));
                hex.append(Character.forDigit(b & 0xF, 16));
            }
            return base + ":tx=" + hex.toString();
        } catch (Throwable ignored) {
            return base + ":tx=unavailable";
        }
    }

    private static String effectiveAgentFingerprint() {
        String cached = cachedEffectiveAgentFp;
        if (cached != null) {
            return cached;
        }
        String fp = computeEffectiveAgentFingerprint(
                RewindAgent.getAgentFingerprint(),
                RewindClassTransformer.class.getClassLoader());
        cachedEffectiveAgentFp = fp;
        return fp;
    }

    private static final ThreadLocal<Boolean> IN_TRANSFORM = new ThreadLocal<Boolean>() {
        @Override
        protected Boolean initialValue() {
            return Boolean.FALSE;
        }
    };

    private final FieldMetaCache fieldMetaCache = new FieldMetaCache();
    private final Set<String> foreignAgentLocations;
    private final String agentExcludeArg;
    private final String agentIncludeArg;
    private final List<String> agentExcludePrefixes;
    private final List<String> agentIncludePrefixes;
    private final ConcurrentHashMap<String, Boolean> foreignLocationCache = new ConcurrentHashMap<>();
    private static final Path NO_JAR_PATH_SENTINEL = Paths.get("");
    private final ConcurrentHashMap<String, Path> resolvedJarPathCache = new ConcurrentHashMap<>();

    private Path resolveJarPathCached(URL loc) {
        if (loc == null || !"file".equalsIgnoreCase(loc.getProtocol())) {
            return null;
        }
        String key = loc.toExternalForm();
        Path cached = resolvedJarPathCache.get(key);
        if (cached != null) {
            return cached == NO_JAR_PATH_SENTINEL ? null : cached;
        }
        Path resolved = NO_JAR_PATH_SENTINEL;
        try {
            Path jarPath = Paths.get(loc.toURI());
            String fileName = jarPath.getFileName() != null ? jarPath.getFileName().toString() : "";
            if (fileName.endsWith(".jar") && Files.isRegularFile(jarPath)) {
                resolved = jarPath;
            }
        } catch (Throwable ignored) {
            resolved = NO_JAR_PATH_SENTINEL;
        }
        Path existing = resolvedJarPathCache.putIfAbsent(key, resolved);
        if (existing != null) {
            resolved = existing;
        }
        return resolved == NO_JAR_PATH_SENTINEL ? null : resolved;
    }

    public RewindClassTransformer() {
        this(
                RewindAgent.getForeignAgentLocations(),
                RewindAgent.getAgentExcludeArg(),
                RewindAgent.getAgentIncludeArg()
        );
    }

    public RewindClassTransformer(
            Set<String> foreignAgentLocations,
            String agentExcludeArg,
            String agentIncludeArg
    ) {
        this.foreignAgentLocations = (foreignAgentLocations == null || foreignAgentLocations.isEmpty())
                ? Collections.<String>emptySet()
                : Collections.unmodifiableSet(new HashSet<>(foreignAgentLocations));
        this.agentExcludeArg = agentExcludeArg != null ? agentExcludeArg : "";
        this.agentIncludeArg = agentIncludeArg != null ? agentIncludeArg : "";
        this.agentExcludePrefixes = RewindTypeFilter.parsePrefixList(this.agentExcludeArg);
        this.agentIncludePrefixes = RewindTypeFilter.parsePrefixList(this.agentIncludeArg);
    }

    void warmUp() {
        IN_TRANSFORM.get();
        effectiveAgentFingerprint();
        BytecodeCache.isEnabled();
        ExecutorDescriptorRegistry.getCurrent();
        Class<?> preloadAsyncBoundary = dev.rewind.rt.RewindAsyncBoundary.class;
        if (preloadAsyncBoundary == null) {
            throw new AssertionError("RewindAsyncBoundary missing");
        }
        Class<?>[] preloadAqs = {
                java.util.concurrent.locks.AbstractOwnableSynchronizer.class,
                java.util.concurrent.locks.AbstractQueuedSynchronizer.class,
                java.util.concurrent.locks.AbstractQueuedLongSynchronizer.class,
                java.util.concurrent.locks.LockSupport.class,
                java.util.concurrent.locks.ReentrantLock.class
        };
        if (preloadAqs.length == 0) {
            throw new AssertionError("AQS classes missing");
        }
    }

    private static boolean isAqsSubclass(ClassLoader loader, String className, String superName) {
        if (superName == null || "java/lang/Object".equals(superName)) {
            return false;
        }
        return RewindTypeFilter.isAssignableType(
                loader, superName, "java/util/concurrent/locks/AbstractOwnableSynchronizer");
    }

    private static void registerDeclaredNativesFromReader(ClassReader cr, final String className) {
        if (className == null) {
            return;
        }
        cr.accept(new ClassVisitor(Opcodes.ASM9) {
            @Override
            public MethodVisitor visitMethod(
                    int access, String name, String descriptor, String signature, String[] exceptions) {
                if ((access & Opcodes.ACC_NATIVE) != 0) {
                    dev.rewind.rt.RewindJniObserver.registerDeclaredNative(className, name, descriptor);
                }
                return null;
            }
        }, ClassReader.SKIP_CODE | ClassReader.SKIP_DEBUG | ClassReader.SKIP_FRAMES);
    }

    @Override
    public byte[] transform(
            ClassLoader loader,
            String className,
            Class<?> classBeingRedefined,
            ProtectionDomain protectionDomain,
            byte[] classfileBuffer
    ) {
        if (className == null
                || RewindTypeFilter.isRewindInternal(className)
                || RewindTypeFilter.isJdkCore(className)) {
            return null;
        }
        if (Boolean.TRUE.equals(IN_TRANSFORM.get())) {
            // A class defined while another transform runs on this thread stays uninstrumented for good.
            if (!isExcluded(className, protectionDomain)) {
                dev.rewind.rt.RewindInstrumentationCoverage.record(
                        className, dev.rewind.rt.RewindInstrumentationCoverage.KIND_UNINSTRUMENTED,
                        "reentrant_load: defined while another class was being transformed",
                        codeSourceText(protectionDomain));
            }
            return null;
        }
        IN_TRANSFORM.set(Boolean.TRUE);
        try {
            String unsupportedVersion =
                    dev.rewind.rt.RewindInstrumentationCoverage.unsupportedClassVersionReason(classfileBuffer);
            if (unsupportedVersion != null) {
                boolean recordUninstrumented = !isExcluded(className, protectionDomain)
                        || (isExcludedTestFrameworkPrefix(className)
                        && isTestEngineImplementation(loader, className, classfileBuffer));
                if (recordUninstrumented) {
                    // Newer than the shaded ASM can read: left as is, recorded, and named once per JVM.
                    dev.rewind.rt.RewindInstrumentationCoverage.record(
                            className, dev.rewind.rt.RewindInstrumentationCoverage.KIND_UNINSTRUMENTED,
                            unsupportedVersion, codeSourceText(protectionDomain));
                    if (UNSUPPORTED_CLASS_VERSION_WARNED.compareAndSet(false, true)) {
                        System.err.println("[rewind-agent] Warning: " + className.replace('/', '.') + ": "
                                + unsupportedVersion + "; such classes are not instrumented");
                    }
                }
                return null;
            }
            boolean isParentRunner = "org/junit/runners/ParentRunner".equals(className);
            if (isExcluded(className, protectionDomain)) {
                boolean excludedTestEngine = !isParentRunner
                        && isExcludedTestFrameworkPrefix(className)
                        && isTestEngineImplementation(loader, className, classfileBuffer);
                if (isParentRunner || excludedTestEngine) {
                    return applyFrameworkLifecycleHooks(
                            loader, classfileBuffer, isParentRunner, excludedTestEngine, true);
                }
                if (FrameworkLifecycleClassVisitor.isAutoSessionEntryClass(className)) {
                    return applyFrameworkLifecycleHooks(loader, classfileBuffer, false, false, true);
                }
                return null;
            }
            ClassReader cr = new ClassReader(classfileBuffer);
            boolean isTestEngineImpl = !isParentRunner
                    && isTestEngineImplementation(loader, className, cr);
            dev.rewind.rt.RewindScheduler.touchHeartbeat();
            if (isAqsSubclass(loader, className, cr.getSuperName())) {
                // F-JVMSEM-09 (A1:BC-09): synchronizer subclasses are instrumented like any class (their
                // acquire/release call sites, threads and fields must reach the scheduler); the AQS classes are
                // preloaded in warmUp and the type lookups read class bytes, so defining one does not recurse.
                AqsCallSiteRewriter.recordConditionGap(cr, codeSourceText(protectionDomain));
            }
            boolean jniObserve = dev.rewind.rt.RewindJniObserver.isEnabled();
            if (jniObserve) {
                registerDeclaredNativesFromReader(cr, className);
            }
            FieldMetaCache.ClassFieldInfo metaInfo =
                    fieldMetaCache.registerClassFromBytes(loader, className, classfileBuffer);
            String granProp = System.getProperty("rewind.granularity");
            boolean syncGranularity = "sync".equalsIgnoreCase(granProp);
            String lineStepsProp = System.getProperty("rewind.lineSteps");
            boolean lineStepsEnabled = (lineStepsProp != null && !lineStepsProp.trim().isEmpty())
                    ? Boolean.parseBoolean(lineStepsProp.trim())
                    : "full".equalsIgnoreCase(granProp);
            boolean baseSyncGranularity = syncGranularity;
            boolean baseLineStepsEnabled = lineStepsEnabled;
            String codeSource = codeSourceText(protectionDomain);
            boolean explicitlyIncluded = isExplicitlyIncluded(className);
            boolean highVolumeDowngraded = !explicitlyIncluded
                    && isHighVolumeUtilityLibrary(className)
                    && (!syncGranularity || lineStepsEnabled);
            if (highVolumeDowngraded) {
                lineStepsEnabled = false;
                syncGranularity = true;
                dev.rewind.rt.RewindInstrumentationCoverage.record(
                        className,
                        dev.rewind.rt.RewindInstrumentationCoverage.KIND_DEGRADED,
                        "high_volume_utility_library: downgraded to sync granularity (use rewind.include to override)",
                        codeSource);
            }
            boolean staleReadsProp = Boolean.getBoolean("rewind.staleReads");
            boolean staticUndoLogEnabled = Boolean.getBoolean("rewind.staticUndoLog");
            ClassSummaryIndex summaryIndex = ClassSummaryIndex.loadCurrent();
            RewindSurgicalStrategy.TargetSpec surgicalSpec =
                    resolveActiveSurgicalSpec(RewindSurgicalStrategy.currentFromSystemProperty());
            boolean surgicalMode = !surgicalSpec.isEmpty();
            ExecutorDescriptorRegistry descriptorRegistry = ExecutorDescriptorRegistry.getCurrent();
            String baseJarTransformFlags = buildJarTransformFlags(
                    granProp, baseSyncGranularity, baseLineStepsEnabled, staleReadsProp, staticUndoLogEnabled,
                    descriptorRegistry, jniObserve, summaryIndex, surgicalSpec);
            String effectiveTransformFlags = highVolumeDowngraded
                    ? buildJarTransformFlags(
                            granProp, syncGranularity, lineStepsEnabled, staleReadsProp, staticUndoLogEnabled,
                            descriptorRegistry, jniObserve, summaryIndex, surgicalSpec)
                    : baseJarTransformFlags;

            if (!staticUndoLogEnabled
                    && PreTransformedJarCache.isEnabled()
                    && protectionDomain != null
                    && protectionDomain.getCodeSource() != null) {
                Path jarPath = resolveJarPathCached(protectionDomain.getCodeSource().getLocation());
                if (jarPath != null) {
                    try {
                        byte[] jarCached = PreTransformedJarCache.lookupClass(
                                jarPath, className, effectiveAgentFingerprint(), baseJarTransformFlags,
                                classfileBuffer);
                        if (jarCached != null) {
                            registerTransformedUserClass(className, loader, metaInfo);
                            dev.rewind.rt.RewindScheduler.recordClassTransformEvent(className, null);
                            return jarCached;
                        }
                    } catch (Throwable ignored) {
                    }
                }
            }

            boolean cacheEnabled = BytecodeCache.isEnabled();
            String cacheKey = null;
            if (cacheEnabled) {
                String hierarchyFp = fieldMetaCache.computeHierarchyFingerprint(loader, className);
                String transformFlags = effectiveTransformFlags
                        + "|hier=" + hierarchyFp
                        + "|te=" + isTestEngineImpl
                        + (staticUndoLogEnabled ? "|undoSalt=" + PROCESS_UNDO_SALT : "");
                cacheKey = BytecodeCache.computeKey(classfileBuffer, effectiveAgentFingerprint(), transformFlags);
                byte[] cached = TransformDependencies.lookup(cacheKey, loader, fieldMetaCache);
                if (cached != null) {
                    registerTransformedUserClass(className, loader, metaInfo);
                    dev.rewind.rt.RewindScheduler.recordClassTransformEvent(className, null);
                    return cached;
                }
                TransformDependencies.begin();
            }

            boolean surgicalTargetsClass = surgicalMode && surgicalSpec.targetsClass(className);
            TwoPassMethodAnalyzer.ClassAnalysis classAnalysis = TwoPassMethodAnalyzer.analyze(
                    cr,
                    classfileBuffer,
                    summaryIndex,
                    syncGranularity || surgicalMode,
                    staleReadsProp,
                    lineStepsEnabled && !surgicalMode,
                    jniObserve,
                    staticUndoLogEnabled,
                    surgicalSpec,
                    surgicalTargetsClass);
            Set<String> skippedCtorSubstitutions = skippedSubstitutions(cr, classAnalysis, codeSource);
            boolean degradedDuringTransform = !skippedCtorSubstitutions.isEmpty();
            boolean[] degradedOut = new boolean[1];

            int preferredWriterFlags = (classAnalysis.canUseComputeMaxs && !surgicalTargetsClass)
                    ? ClassWriter.COMPUTE_MAXS
                    : ClassWriter.COMPUTE_FRAMES;
            byte[] transformed;
            try {
                if (preferredWriterFlags == ClassWriter.COMPUTE_MAXS) {
                    try {
                        transformed = transformWithFlags(
                                cr, loader, ClassWriter.COMPUTE_MAXS, syncGranularity, staleReadsProp,
                                metaInfo, descriptorRegistry, lineStepsEnabled, staticUndoLogEnabled,
                                summaryIndex, surgicalSpec, classAnalysis, codeSource, degradedOut);
                        COMPUTE_MAXS_COUNT.incrementAndGet();
                        LAST_WRITER_MODE = "COMPUTE_MAXS";
                    } catch (org.objectweb.asm.MethodTooLargeException oversized) {
                        throw oversized;
                    } catch (UnresolvableHierarchyException unresolved) {
                        throw unresolved;
                    } catch (RuntimeException computeMaxsErr) {
                        degradedOut[0] = false;
                        transformed = transformWithFlags(
                                cr, loader, ClassWriter.COMPUTE_FRAMES, syncGranularity, staleReadsProp,
                                metaInfo, descriptorRegistry, lineStepsEnabled, staticUndoLogEnabled,
                                summaryIndex, surgicalSpec, classAnalysis, codeSource, degradedOut);
                        COMPUTE_FRAMES_COUNT.incrementAndGet();
                        LAST_WRITER_MODE = "COMPUTE_FRAMES";
                    }
                } else {
                    transformed = transformWithFlags(
                            cr, loader, ClassWriter.COMPUTE_FRAMES, syncGranularity, staleReadsProp,
                            metaInfo, descriptorRegistry, lineStepsEnabled, staticUndoLogEnabled,
                            summaryIndex, surgicalSpec, classAnalysis, codeSource, degradedOut);
                    COMPUTE_FRAMES_COUNT.incrementAndGet();
                    LAST_WRITER_MODE = "COMPUTE_FRAMES";
                }
            } catch (org.objectweb.asm.MethodTooLargeException oversized) {
                if (syncGranularity && !staleReadsProp) throw oversized;
                degradedDuringTransform = true;
                dev.rewind.rt.RewindInstrumentationCoverage.record(
                        className, dev.rewind.rt.RewindInstrumentationCoverage.KIND_DEGRADED,
                        "method_too_large: fell back to sync granularity (" + oversized.getMethodName() + ")",
                        codeSource);
                degradedOut[0] = false;
                transformed = transformWithFlags(
                        cr, loader, ClassWriter.COMPUTE_FRAMES, true, false,
                        metaInfo, descriptorRegistry, false, staticUndoLogEnabled,
                        summaryIndex, surgicalSpec, classAnalysis, codeSource, degradedOut);
                COMPUTE_FRAMES_COUNT.incrementAndGet();
                LAST_WRITER_MODE = "COMPUTE_FRAMES";
            }
            degradedDuringTransform |= degradedOut[0];
            if (transformed != null) {
                if (isTestEngineImpl) {
                    transformed = applyFrameworkLifecycleHooks(
                            loader, transformed, false, true, false);
                }
                if (cacheEnabled && cacheKey != null && !degradedDuringTransform) {
                    TransformDependencies.store(cacheKey, transformed);
                }
                registerTransformedUserClass(className, loader, metaInfo);
                dev.rewind.rt.RewindScheduler.recordClassTransformEvent(className, null);
            }
            return transformed;
        } catch (UnresolvableHierarchyException unresolved) {
            // Expected for loaders that cannot describe their types: the class is defined exactly as supplied
            // (never with a guessed stack map frame) and the coverage ledger is the record; no warning line.
            dev.rewind.rt.RewindInstrumentationCoverage.record(
                    className, dev.rewind.rt.RewindInstrumentationCoverage.KIND_UNINSTRUMENTED,
                    "unresolvable_hierarchy: " + unresolved.type1 + "," + unresolved.type2,
                    codeSourceText(protectionDomain));
            return null;
        } catch (Throwable t) {
            dev.rewind.rt.RewindInstrumentationCoverage.record(
                    className, dev.rewind.rt.RewindInstrumentationCoverage.KIND_UNINSTRUMENTED,
                    "transform_error: " + t, codeSourceText(protectionDomain));
            dev.rewind.rt.RewindScheduler.recordClassTransformEvent(className, t);
            System.err.println("[rewind-agent] Warning: failed to transform " + className + ": " + t);
            return null;
        } finally {
            dev.rewind.rt.RewindScheduler.touchHeartbeat();
            TransformDependencies.clear();
            IN_TRANSFORM.set(Boolean.FALSE);
        }
    }

    private static final java.util.concurrent.atomic.AtomicBoolean UNSUPPORTED_CLASS_VERSION_WARNED =
            new java.util.concurrent.atomic.AtomicBoolean();

    private static String codeSourceText(ProtectionDomain pd) {
        try {
            if (pd != null && pd.getCodeSource() != null && pd.getCodeSource().getLocation() != null) {
                return pd.getCodeSource().getLocation().toExternalForm();
            }
        } catch (Throwable ignored) {
        }
        return null;
    }

    private static boolean isExcludedTestFrameworkPrefix(String className) {
        return className.startsWith("org/junit/")
                || className.startsWith("io/kotest/")
                || className.startsWith("net/jqwik/")
                || className.startsWith("org/spockframework/")
                || className.startsWith("org/spekframework/");
    }

    private static boolean isHighVolumeUtilityLibrary(String internalName) {
        if (internalName == null) {
            return false;
        }
        return internalName.startsWith("com/google/common/base/")
                || internalName.startsWith("com/google/common/collect/")
                || internalName.startsWith("com/google/common/primitives/")
                || internalName.startsWith("com/google/common/jimfs/")
                || internalName.startsWith("com/google/protobuf/")
                || internalName.startsWith("com/google/truth/")
                || internalName.startsWith("com/fasterxml/jackson/")
                || internalName.startsWith("com/google/gson/");
    }

    private static boolean isTestEngineImplementation(
            ClassLoader loader, String className, byte[] classfileBuffer) {
        if (classfileBuffer == null || className == null) {
            return false;
        }
        if (dev.rewind.rt.RewindInstrumentationCoverage.unsupportedClassVersionReason(classfileBuffer) != null) {
            RewindTypeFilter.TypeInfo info = RewindTypeFilter.parseRawClassHeader(classfileBuffer);
            if (info == null || info.isInterface) {
                return false;
            }
            RewindTypeFilter.cacheTypeInfo(loader, className, info.superName, info.interfaces, false);
            if ("java/lang/Object".equals(info.superName)
                    && (info.interfaces == null || info.interfaces.length == 0)) {
                return false;
            }
            return isAssignableType(loader, className, "org/junit/platform/engine/TestEngine");
        }
        return isTestEngineImplementation(loader, className, new ClassReader(classfileBuffer));
    }

    private static boolean isTestEngineImplementation(
            ClassLoader loader, String className, ClassReader cr) {
        if (cr == null || className == null) {
            return false;
        }
        if ((cr.getAccess() & Opcodes.ACC_INTERFACE) != 0) {
            return false;
        }
        String superName = cr.getSuperName();
        String[] interfaces = cr.getInterfaces();
        RewindTypeFilter.cacheTypeInfo(loader, className, superName, interfaces, false);
        if ("java/lang/Object".equals(superName) && (interfaces == null || interfaces.length == 0)) {
            return false;
        }
        return isAssignableType(loader, className, "org/junit/platform/engine/TestEngine");
    }

    private static byte[] applyFrameworkLifecycleHooks(
            ClassLoader loader,
            byte[] classBytes,
            boolean isParentRunner,
            boolean isTestEngineImpl,
            boolean onlyIfModified
    ) {
        ClassReader cr = new ClassReader(classBytes);
        ClassWriter cw = new LoaderAwareClassWriter(cr, ClassWriter.COMPUTE_FRAMES, loader);
        FrameworkLifecycleClassVisitor cv =
                new FrameworkLifecycleClassVisitor(cw, isParentRunner, isTestEngineImpl);
        cr.accept(cv, ClassReader.EXPAND_FRAMES);
        if (onlyIfModified && !cv.isModified()) {
            return null;
        }
        return cv.isModified() ? cw.toByteArray() : classBytes;
    }

    private static final class FrameworkLifecycleClassVisitor extends ClassVisitor {
        private static final String TEST_ENGINE_EXECUTE_DESC =
                "(Lorg/junit/platform/engine/ExecutionRequest;)V";
        private static final String PARENT_RUNNER_RUN_LEAF_DESC =
                "(Lorg/junit/runners/model/Statement;Lorg/junit/runner/Description;Lorg/junit/runner/notification/RunNotifier;)V";

        // Agent-only auto-session entry points (rewind bazel-wrap / -Drewind.active=true without RewindRunner).
        private static final String JUPITER_REGISTRY = "org/junit/jupiter/engine/extension/MutableExtensionRegistry";
        private static final String TESTNG_MAIN = "org/testng/TestNG";
        private static final String JUNIT4_RUN_NOTIFIER = "org/junit/runner/notification/RunNotifier";
        private static final String AUTO_SESSION = "dev/rewind/rt/RewindAutoSession";

        private final boolean isParentRunner;
        private final boolean isTestEngineImpl;
        private String internalName = "";
        private boolean modified;

        FrameworkLifecycleClassVisitor(
                ClassVisitor cv, boolean isParentRunner, boolean isTestEngineImpl) {
            super(Opcodes.ASM9, cv);
            this.isParentRunner = isParentRunner;
            this.isTestEngineImpl = isTestEngineImpl;
        }

        static boolean isAutoSessionEntryClass(String className) {
            return JUPITER_REGISTRY.equals(className)
                    || TESTNG_MAIN.equals(className)
                    || JUNIT4_RUN_NOTIFIER.equals(className);
        }

        boolean isModified() {
            return modified;
        }

        @Override
        public void visit(int version, int access, String name, String signature, String superName,
                          String[] interfaces) {
            internalName = name != null ? name : "";
            super.visit(version, access, name, signature, superName, interfaces);
        }

        @Override
        public MethodVisitor visitMethod(
                int access, String name, String descriptor, String signature, String[] exceptions) {
            MethodVisitor mv = super.visitMethod(access, name, descriptor, signature, exceptions);
            if (mv == null || (access & (Opcodes.ACC_ABSTRACT | Opcodes.ACC_NATIVE)) != 0) {
                return mv;
            }
            final boolean isStatic = (access & Opcodes.ACC_STATIC) != 0;
            if (isStatic
                    && JUPITER_REGISTRY.equals(internalName)
                    && "createRegistryWithDefaultExtensions".equals(name)
                    && descriptor.endsWith(")L" + JUPITER_REGISTRY + ";")) {
                modified = true;
                return new AdviceAdapter(Opcodes.ASM9, mv, access, name, descriptor) {
                    @Override
                    protected void onMethodExit(int opcode) {
                        if (opcode == Opcodes.ARETURN) {
                            mv.visitInsn(Opcodes.DUP);
                            mv.visitMethodInsn(Opcodes.INVOKESTATIC, AUTO_SESSION,
                                    "onJupiterRegistryCreated", "(Ljava/lang/Object;)V", false);
                        }
                    }
                };
            }
            final boolean testNgRun = !isStatic && TESTNG_MAIN.equals(internalName)
                    && "run".equals(name) && "()V".equals(descriptor);
            final boolean notifierStarted = !isStatic && JUNIT4_RUN_NOTIFIER.equals(internalName)
                    && "fireTestStarted".equals(name) && "(Lorg/junit/runner/Description;)V".equals(descriptor);
            if (testNgRun || notifierStarted) {
                modified = true;
                return new AdviceAdapter(Opcodes.ASM9, mv, access, name, descriptor) {
                    @Override
                    protected void onMethodEnter() {
                        mv.visitVarInsn(Opcodes.ALOAD, testNgRun ? 0 : 1);
                        mv.visitMethodInsn(Opcodes.INVOKESTATIC, AUTO_SESSION,
                                testNgRun ? "onTestNGRunEnter" : "onJUnit4TestStarted",
                                "(Ljava/lang/Object;)V", false);
                    }
                };
            }
            if (isStatic) {
                return mv;
            }
            if (isTestEngineImpl
                    && "execute".equals(name)
                    && TEST_ENGINE_EXECUTE_DESC.equals(descriptor)) {
                modified = true;
                return new FrameworkLifecycleMethodVisitor(mv, access, name, descriptor, true);
            }
            if (isParentRunner
                    && "runLeaf".equals(name)
                    && PARENT_RUNNER_RUN_LEAF_DESC.equals(descriptor)) {
                modified = true;
                return new FrameworkLifecycleMethodVisitor(mv, access, name, descriptor, false);
            }
            return mv;
        }
    }

    private static final class FrameworkLifecycleMethodVisitor extends AdviceAdapter {
        private final boolean isTestEngineExecute;
        private Label tryStart;
        private Label tryEnd;
        private Label catchHandler;
        private int trackedArgLocal = -1;
        private int errorLocal = -1;

        FrameworkLifecycleMethodVisitor(
                MethodVisitor mv,
                int access,
                String name,
                String descriptor,
                boolean isTestEngineExecute
        ) {
            super(Opcodes.ASM9, mv, access, name, descriptor);
            this.isTestEngineExecute = isTestEngineExecute;
        }

        @Override
        protected void onMethodEnter() {
            if (isTestEngineExecute) {
                mv.visitVarInsn(Opcodes.ALOAD, 0);
                mv.visitVarInsn(Opcodes.ALOAD, 1);
                mv.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        HOOKS,
                        "onTestEngineExecuteEnter",
                        "(Ljava/lang/Object;Ljava/lang/Object;)V",
                        false
                );
                trackedArgLocal = newLocal(Type.getType(Object.class));
                mv.visitVarInsn(Opcodes.ALOAD, 1);
                mv.visitVarInsn(Opcodes.ASTORE, trackedArgLocal);
            } else {
                mv.visitVarInsn(Opcodes.ALOAD, 0);
                mv.visitVarInsn(Opcodes.ALOAD, 1);
                mv.visitVarInsn(Opcodes.ALOAD, 2);
                mv.visitVarInsn(Opcodes.ALOAD, 3);
                mv.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        HOOKS,
                        "onParentRunnerRunLeafEnter",
                        "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;)V",
                        false
                );
                mv.visitVarInsn(Opcodes.ALOAD, 1);
                mv.visitVarInsn(Opcodes.ALOAD, 2);
                mv.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        HOOKS,
                        "wrapJUnit4StatementIfActive",
                        "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
                        false
                );
                mv.visitTypeInsn(Opcodes.CHECKCAST, "org/junit/runners/model/Statement");
                mv.visitVarInsn(Opcodes.ASTORE, 1);
                trackedArgLocal = newLocal(Type.getType(Object.class));
                mv.visitVarInsn(Opcodes.ALOAD, 2);
                mv.visitVarInsn(Opcodes.ASTORE, trackedArgLocal);
            }
            errorLocal = newLocal(Type.getType(Throwable.class));
            tryStart = new Label();
            tryEnd = new Label();
            catchHandler = new Label();
            mv.visitLabel(tryStart);
        }

        @Override
        protected void onMethodExit(int opcode) {
            if (opcode == Opcodes.ATHROW || trackedArgLocal < 0) {
                return;
            }
            emitExitHook(false);
        }

        @Override
        public void visitMaxs(int maxStack, int maxLocals) {
            if (tryStart != null && trackedArgLocal >= 0 && errorLocal >= 0) {
                mv.visitLabel(tryEnd);
                mv.visitLabel(catchHandler);
                mv.visitVarInsn(Opcodes.ASTORE, errorLocal);
                emitExitHook(true);
                mv.visitVarInsn(Opcodes.ALOAD, errorLocal);
                mv.visitInsn(Opcodes.ATHROW);
                mv.visitTryCatchBlock(tryStart, tryEnd, catchHandler, null);
            }
            super.visitMaxs(maxStack, maxLocals);
        }

        private void emitExitHook(boolean withErrorLocal) {
            mv.visitVarInsn(Opcodes.ALOAD, 0);
            mv.visitVarInsn(Opcodes.ALOAD, trackedArgLocal);
            if (withErrorLocal) {
                mv.visitVarInsn(Opcodes.ALOAD, errorLocal);
            } else {
                mv.visitInsn(Opcodes.ACONST_NULL);
            }
            String exitMethod = isTestEngineExecute
                    ? "onTestEngineExecuteExit"
                    : "onParentRunnerRunLeafExit";
            mv.visitMethodInsn(
                    Opcodes.INVOKESTATIC,
                    HOOKS,
                    exitMethod,
                    "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Throwable;)V",
                    false
            );
        }
    }

    private static final class RequiresComputeFramesException extends RuntimeException {
        private static final long serialVersionUID = 1L;
    }

    private byte[] transformWithFlags(
            ClassReader cr,
            ClassLoader loader,
            int writerFlags,
            boolean syncGranularity,
            boolean staleReadsEnabled,
            FieldMetaCache.ClassFieldInfo metaInfo,
            ExecutorDescriptorRegistry descriptorRegistry,
            boolean lineStepsEnabled,
            boolean staticUndoLogEnabled,
            ClassSummaryIndex summaryIndex,
            RewindSurgicalStrategy.TargetSpec surgicalSpec,
            TwoPassMethodAnalyzer.ClassAnalysis classAnalysis,
            String codeSource,
            boolean[] degradedOut
    ) {
        ClassWriter cw = new LoaderAwareClassWriter(cr, writerFlags, loader);
        boolean hasMutableStaticFields = metaInfo != null && metaInfo.hasMutableStaticFields();
        RewindClassVisitor cv = new RewindClassVisitor(
                cw, loader, fieldMetaCache, syncGranularity, staleReadsEnabled, hasMutableStaticFields,
                descriptorRegistry, lineStepsEnabled, staticUndoLogEnabled, summaryIndex, surgicalSpec,
                classAnalysis, writerFlags == ClassWriter.COMPUTE_MAXS, codeSource);
        cv.skippedSubstitutions = skippedSubstitutions(cr, classAnalysis, null);
        cv.sourceReader = cr;
        cr.accept(cv, ClassReader.EXPAND_FRAMES);
        if (degradedOut != null && degradedOut.length > 0 && cv.degradedRecorded) {
            degradedOut[0] = true;
        }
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
        return RewindTypeFilter.isRewindInternal(internalName);
    }

    static boolean isExcludedInternalName(String internalName) {
        return RewindTypeFilter.isExcluded(internalName);
    }

    static boolean isExcluded(String internalName) {
        return RewindTypeFilter.isExcluded(internalName);
    }

    boolean isExcluded(String internalName, ProtectionDomain pd) {
        return RewindTypeFilter.isExcludedWithRules(
                internalName,
                pd,
                foreignAgentLocations,
                foreignLocationCache,
                agentIncludePrefixes,
                agentExcludePrefixes
        );
    }

    boolean isExplicitlyIncluded(String internalName) {
        return RewindTypeFilter.isExplicitlyIncluded(
                internalName,
                agentIncludePrefixes,
                agentExcludePrefixes
        );
    }

    static boolean isExcludedWithRules(
            String internalName,
            ProtectionDomain pd,
            Set<String> foreignLocations,
            ConcurrentHashMap<String, Boolean> foreignCache,
            List<String> agentIncludes,
            List<String> agentExcludes
    ) {
        return RewindTypeFilter.isExcludedWithRules(
                internalName, pd, foreignLocations, foreignCache, agentIncludes, agentExcludes);
    }

    static List<String> parsePrefixList(String raw) {
        return RewindTypeFilter.parsePrefixList(raw);
    }

    static final class TypeInfo extends RewindTypeFilter.TypeInfo {
        TypeInfo(String superName, String[] interfaces, boolean isInterface) {
            super(superName, interfaces, isInterface);
        }
    }

    static void cacheTypeInfo(String name, String superName, String[] interfaces, boolean isInterface) {
        RewindTypeFilter.cacheTypeInfo(name, superName, interfaces, isInterface);
    }

    /** The JDK type -> Rewind replacement table used for superclass, NEW, constructor and handle substitution. */
    static Map<String, String> constructorSubstitutions() {
        Map<String, String> m = new HashMap<>(TYPE_REWRITES);
        m.put("java/util/Random", REWIND_RANDOM);
        return Collections.unmodifiableMap(m);
    }

    static String substitutionFor(String owner) {
        if (owner == null) {
            return null;
        }
        String r = TYPE_REWRITES.get(owner);
        return r != null ? r : ("java/util/Random".equals(owner) ? REWIND_RANDOM : null);
    }

    private static final Set<String> UNRESOLVED_REPLACEMENT = Collections.unmodifiableSet(new HashSet<String>());
    private static final ConcurrentHashMap<String, Set<String>> REPLACEMENT_CTORS =
            new ConcurrentHashMap<String, Set<String>>();

    /**
     * Public/protected constructor descriptors the replacement class declares on the running JDK (multi-release
     * variant included), or null when it cannot be resolved. The class is not initialised.
     */
    static Set<String> replacementConstructors(String replacementInternalName) {
        Set<String> cached = REPLACEMENT_CTORS.get(replacementInternalName);
        if (cached == null) {
            Set<String> descs = new HashSet<String>();
            try {
                Class<?> c = Class.forName(replacementInternalName.replace('/', '.'), false,
                        RewindClassTransformer.class.getClassLoader());
                for (java.lang.reflect.Constructor<?> ctor : c.getDeclaredConstructors()) {
                    if ((ctor.getModifiers() & (java.lang.reflect.Modifier.PUBLIC
                            | java.lang.reflect.Modifier.PROTECTED)) != 0) {
                        descs.add(Type.getConstructorDescriptor(ctor));
                    }
                }
                cached = Collections.unmodifiableSet(descs);
            } catch (Throwable unresolved) {
                cached = UNRESOLVED_REPLACEMENT;
            }
            Set<String> raced = REPLACEMENT_CTORS.putIfAbsent(replacementInternalName, cached);
            if (raced != null) {
                cached = raced;
            }
        }
        return cached == UNRESOLVED_REPLACEMENT ? null : cached;
    }

    /**
     * Owners whose substitution must be skipped in this class because the replacement lacks a constructor the class
     * uses (A1:BC-01). Decided once per class, before any instruction is emitted, so an owner is substituted either
     * everywhere in the class (superclass, NEW, {@code <init>}, constructor handles) or nowhere. Each skip is
     * recorded as a degraded coverage gap.
     */
    static Set<String> skippedSubstitutions(
            ClassReader cr, TwoPassMethodAnalyzer.ClassAnalysis analysis, String codeSource) {
        if (analysis != null && analysis.skippedSubstitutions != null) {
            return analysis.skippedSubstitutions;
        }
        Map<String, Set<String>> uses;
        if (analysis != null) {
            uses = analysis.jdkConstructorUses;
        } else {
            org.objectweb.asm.tree.ClassNode node = new org.objectweb.asm.tree.ClassNode(Opcodes.ASM9);
            cr.accept(node, ClassReader.SKIP_FRAMES | ClassReader.SKIP_DEBUG);
            uses = TwoPassMethodAnalyzer.collectJdkConstructorUses(node);
        }
        Set<String> skipped = Collections.emptySet();
        for (Map.Entry<String, Set<String>> e : uses.entrySet()) {
            String replacement = substitutionFor(e.getKey());
            if (replacement == null) {
                continue;
            }
            Set<String> available = replacementConstructors(replacement);
            for (String desc : e.getValue()) {
                if (available == null || !available.contains(desc)) {
                    if (skipped.isEmpty()) {
                        skipped = new HashSet<String>();
                    }
                    skipped.add(e.getKey());
                    dev.rewind.rt.RewindInstrumentationCoverage.record(
                            cr.getClassName(), dev.rewind.rt.RewindInstrumentationCoverage.KIND_DEGRADED,
                            "ctor_substitution_skipped: " + e.getKey() + ".<init>" + desc, codeSource);
                }
            }
        }
        if (analysis != null) {
            analysis.skippedSubstitutions = skipped;
        }
        return skipped;
    }

    /**
     * Frame computation met a type whose hierarchy the defining loader cannot describe without loading classes.
     * The transform of the class is abandoned: it is defined exactly as supplied and recorded as uninstrumented.
     */
    static final class UnresolvableHierarchyException extends RuntimeException {
        private static final long serialVersionUID = 1L;
        final String type1;
        final String type2;

        UnresolvableHierarchyException(String type1, String type2) {
            super("unresolvable_hierarchy: " + type1 + "," + type2, null, false, false);
            this.type1 = type1;
            this.type2 = type2;
        }
    }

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
                return t1;
            }
            if (isAssignable(t2, t1)) {
                return t2;
            }
            // isAssignable only proves assignability; "false" may mean "unknown". Never guess from here on:
            // a wrong common superclass in a stack map frame makes the class fail verification (A1:BC-04).
            TypeInfo info1 = readTypeInfo(t1);
            TypeInfo info2 = readTypeInfo(t2);
            if ((info1 != null && info1.isInterface) || (info2 != null && info2.isInterface)) {
                // The verifier treats interface types as Object.
                return "java/lang/Object";
            }
            if (info1 == null || info2 == null) {
                throw new UnresolvableHierarchyException(type1, type2);
            }
            java.util.HashSet<String> ancestors1 = new java.util.HashSet<>();
            String cur = t1;
            for (int depth = 0; ; depth++) {
                ancestors1.add(cur);
                if ("java/lang/Object".equals(cur)) {
                    break;
                }
                TypeInfo info = readTypeInfo(cur);
                if (info == null || info.superName == null || depth > 256) {
                    throw new UnresolvableHierarchyException(type1, type2);
                }
                cur = mapInternal(info.superName);
            }
            cur = t2;
            for (int depth = 0; ; depth++) {
                if (ancestors1.contains(cur)) {
                    return cur;
                }
                TypeInfo info = readTypeInfo(cur);
                if (info == null || info.superName == null || depth > 256) {
                    throw new UnresolvableHierarchyException(type1, type2);
                }
                cur = mapInternal(info.superName);
            }
        }

        private boolean isAssignable(String target, String candidate) {
            return RewindTypeFilter.isAssignableType(loader, candidate, target, REVERSE_TYPE_REWRITES);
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
        RewindTypeFilter.TypeInfo info = RewindTypeFilter.readTypeInfo(loader, internalName);
        return info != null ? new TypeInfo(info.superName, info.interfaces, info.isInterface) : null;
    }

    static TypeInfo readBootstrapTypeInfo(String internalName) {
        RewindTypeFilter.TypeInfo info = RewindTypeFilter.readBootstrapTypeInfo(internalName);
        return info != null ? new TypeInfo(info.superName, info.interfaces, info.isInterface) : null;
    }

    static boolean isThreadSubclass(ClassLoader loader, String superName) {
        return RewindTypeFilter.isThreadSubclass(loader, superName);
    }

    static boolean isAssignableType(ClassLoader loader, String candidateInternalName, String targetInternalName) {
        return RewindTypeFilter.isAssignableType(loader, candidateInternalName, targetInternalName, REVERSE_TYPE_REWRITES);
    }

    private static final class RewindClassVisitor extends ClassVisitor {
        private final ClassLoader loader;
        private final FieldMetaCache fieldMetaCache;
        private final boolean syncGranularity;
        private final boolean staleReadsEnabled;
        private boolean hasMutableStaticFields;
        private final ExecutorDescriptorRegistry descriptorRegistry;
        private final ExecutorDescriptorRegistry.HierarchyLookup hierarchyLookup;
        private final boolean lineStepsEnabled;
        private final boolean staticUndoLogEnabled;
        private final ClassSummaryIndex summaryIndex;
        private final RewindSurgicalStrategy.TargetSpec surgicalSpec;
        private final TwoPassMethodAnalyzer.ClassAnalysis classAnalysis;
        private final boolean computeMaxsMode;
        final String codeSource;
        boolean degradedRecorded;
        private final Set<String> emittedSurgicalTargetKeys = new HashSet<String>();
        private int classVersion = Opcodes.V1_5;
        private String className = "";
        private String sourceFile = "";
        private boolean isThreadSubclass = false;
        private boolean isDirectRewindThreadSubclass = false;
        private boolean isLockSubclass = false;
        private boolean isInterface = false;
        private boolean classIsEnum = false;
        private int bridgeIndex;
        /** The input class, scanned on the first bridge for the method names it already declares (A1:BC-15). */
        ClassReader sourceReader;
        private Set<String> declaredMethodNames;
        private Set<String> dollarFieldPureMethods;
        /** While set, {@link #locationBridge} emits nothing (serializable-lambda probe, A1:BC-02). */
        boolean probeOnlyBridges;
        /** JDK owners not substituted anywhere in this class (see {@link #skippedSubstitutions}). */
        Set<String> skippedSubstitutions = Collections.emptySet();

        /** The one per-class substitution predicate: replacement for {@code owner}, or null to keep it. */
        String substitution(String owner) {
            String replacement = substitutionFor(owner);
            return replacement != null && !skippedSubstitutions.contains(owner) ? replacement : null;
        }

        RewindClassVisitor(
                ClassVisitor cv,
                ClassLoader loader,
                FieldMetaCache fieldMetaCache,
                boolean syncGranularity,
                boolean staleReadsEnabled,
                boolean hasMutableStaticFields,
                ExecutorDescriptorRegistry descriptorRegistry,
                boolean lineStepsEnabled,
                boolean staticUndoLogEnabled,
                ClassSummaryIndex summaryIndex,
                RewindSurgicalStrategy.TargetSpec surgicalSpec,
                TwoPassMethodAnalyzer.ClassAnalysis classAnalysis,
                boolean computeMaxsMode,
                String codeSource
        ) {
            super(Opcodes.ASM9, cv);
            this.loader = loader;
            this.fieldMetaCache = fieldMetaCache;
            this.syncGranularity = syncGranularity;
            this.staleReadsEnabled = staleReadsEnabled;
            this.hasMutableStaticFields = hasMutableStaticFields;
            this.descriptorRegistry = descriptorRegistry != null
                    ? descriptorRegistry
                    : ExecutorDescriptorRegistry.getCurrent();
            this.lineStepsEnabled = lineStepsEnabled;
            this.staticUndoLogEnabled = staticUndoLogEnabled;
            this.summaryIndex = summaryIndex != null ? summaryIndex : ClassSummaryIndex.empty();
            this.surgicalSpec = surgicalSpec != null ? surgicalSpec : RewindSurgicalStrategy.TargetSpec.EMPTY;
            this.classAnalysis = classAnalysis;
            this.computeMaxsMode = computeMaxsMode;
            this.codeSource = codeSource;
            this.hierarchyLookup = new ExecutorDescriptorRegistry.HierarchyLookup() {
                @Override
                public boolean isAssignable(String candidateInternalName, String targetInternalName) {
                    return isAssignableType(RewindClassVisitor.this.loader, candidateInternalName, targetInternalName);
                }
            };
        }

        @Override
        public void visit(int version, int access, String name, String signature, String superName, String[] interfaces) {
            this.classVersion = version;
            this.className = name;
            this.isInterface = (access & Opcodes.ACC_INTERFACE) != 0;
            this.classIsEnum = (access & Opcodes.ACC_ENUM) != 0;
            if (name != null) {
                RewindTypeFilter.cacheTypeInfo(loader, name, superName, interfaces, this.isInterface);
            }
            String rewrittenSuper = substitution(superName);
            String actualSuper = rewrittenSuper != null ? rewrittenSuper : superName;
            this.isDirectRewindThreadSubclass = REWIND_THREAD.equals(actualSuper);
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
        public org.objectweb.asm.FieldVisitor visitField(
                int access, String name, String descriptor, String signature, Object value) {
            // F-RTSOUND-06: the undo barrier only sees PUTSTATIC outside <clinit>. A static set up in <clinit>
            // (static final Map, array, singleton) keeps its contents across runs, so classify every static here.
            if (staticUndoLogEnabled && (access & Opcodes.ACC_STATIC) != 0 && className != null
                    && !className.isEmpty()) {
                dev.rewind.rt.RewindStaticUndoLog.classifyStaticField(
                        className, name, descriptor, access, classIsEnum);
            }
            return super.visitField(access, name, descriptor, signature, value);
        }

        private static Set<String> declaredMethodNames(ClassReader cr) {
            final Set<String> names = new HashSet<>();
            if (cr != null) {
                cr.accept(new ClassVisitor(Opcodes.ASM9) {
                    @Override
                    public MethodVisitor visitMethod(int access, String name, String desc, String sig, String[] ex) {
                        names.add(name);
                        return null;
                    }
                }, ClassReader.SKIP_CODE | ClassReader.SKIP_DEBUG | ClassReader.SKIP_FRAMES);
            }
            return names;
        }

        private String nextBridgeName(String hook) {
            if (declaredMethodNames == null) {
                declaredMethodNames = declaredMethodNames(sourceReader);
            }
            String name;
            do {
                // A1:BC-15: never reuse a name the class already declares (user code, or an earlier Rewind pass).
                name = "$rewind$" + hook + "$" + bridgeIndex++;
            } while (declaredMethodNames.contains(name));
            return name;
        }

        // LambdaMetafactory needs the original arity. Supply the two location arguments here.
        Handle locationBridge(String hook, String descriptor, int line) {
            return locationBridge(HOOKS, hook, descriptor, line);
        }

        Handle locationBridge(String hookOwner, String hook, String descriptor, int line) {
            if (probeOnlyBridges) {
                // "Would this handle be rewritten?" probe: answer without emitting an orphan bridge method.
                return new Handle(Opcodes.H_INVOKESTATIC, className, "$rewind$" + hook + "$probe", descriptor,
                        isInterface);
            }
            String name = nextBridgeName(hook);
            int access = Opcodes.ACC_STATIC | Opcodes.ACC_SYNTHETIC
                    | (isInterface ? Opcodes.ACC_PUBLIC : Opcodes.ACC_PRIVATE);
            MethodVisitor bridge = super.visitMethod(access, name, descriptor, null, null);
            bridge.visitCode();
            int slot = 0;
            for (Type arg : Type.getArgumentTypes(descriptor)) {
                bridge.visitVarInsn(arg.getOpcode(Opcodes.ILOAD), slot);
                slot += arg.getSize();
            }
            bridge.visitLdcInsn(sourceFile);
            bridge.visitLdcInsn(line);
            bridge.visitMethodInsn(Opcodes.INVOKESTATIC, hookOwner, hook,
                    descriptor.replace(")V", "Ljava/lang/String;I)V"), false);
            bridge.visitInsn(Opcodes.RETURN);
            bridge.visitMaxs(0, 0);
            bridge.visitEnd();
            return new Handle(Opcodes.H_INVOKESTATIC, className, name, descriptor, isInterface);
        }

        Handle hookReturnBridge(String hookName, String bridgeDesc, String hookDesc, int line) {
            return hookReturnBridge(HOOKS, hookName, bridgeDesc, hookDesc, line);
        }

        Handle hookReturnBridge(String hookOwner, String hookName, String bridgeDesc, String hookDesc, int line) {
            if (probeOnlyBridges) {
                return new Handle(Opcodes.H_INVOKESTATIC, className, "$rewind$" + hookName + "$probe", bridgeDesc,
                        isInterface);
            }
            String name = nextBridgeName(hookName);
            int access = Opcodes.ACC_STATIC | Opcodes.ACC_SYNTHETIC
                    | (isInterface ? Opcodes.ACC_PUBLIC : Opcodes.ACC_PRIVATE);
            MethodVisitor bridge = super.visitMethod(access, name, bridgeDesc, null, null);
            bridge.visitCode();
            int slot = 0;
            for (Type arg : Type.getArgumentTypes(bridgeDesc)) {
                bridge.visitVarInsn(arg.getOpcode(Opcodes.ILOAD), slot);
                slot += arg.getSize();
            }
            bridge.visitLdcInsn(sourceFile);
            bridge.visitLdcInsn(line);
            bridge.visitMethodInsn(Opcodes.INVOKESTATIC, hookOwner, hookName, hookDesc, false);
            bridge.visitInsn(Type.getReturnType(bridgeDesc).getOpcode(Opcodes.IRETURN));
            bridge.visitMaxs(0, 0);
            bridge.visitEnd();
            return new Handle(Opcodes.H_INVOKESTATIC, className, name, bridgeDesc, isInterface);
        }

        Handle collectionAddDispatchBridge(String receiverOwner, int line) {
            String bridgeDesc = "(L" + receiverOwner + ";Ljava/lang/Object;)Z";
            if (probeOnlyBridges) {
                return new Handle(Opcodes.H_INVOKESTATIC, className, "$rewind$collectionAdd$probe", bridgeDesc,
                        isInterface);
            }
            if (computeMaxsMode) {
                throw new RequiresComputeFramesException();
            }
            String name = nextBridgeName("collectionAdd");
            int access = Opcodes.ACC_STATIC | Opcodes.ACC_SYNTHETIC
                    | (isInterface ? Opcodes.ACC_PUBLIC : Opcodes.ACC_PRIVATE);
            MethodVisitor bridge = super.visitMethod(access, name, bridgeDesc, null, null);
            bridge.visitCode();
            Label unsafe = new Label();
            Label done = new Label();
            bridge.visitVarInsn(Opcodes.ALOAD, 0);
            bridge.visitTypeInsn(Opcodes.INSTANCEOF, "java/util/ArrayList");
            bridge.visitJumpInsn(Opcodes.IFNE, unsafe);
            bridge.visitVarInsn(Opcodes.ALOAD, 0);
            bridge.visitTypeInsn(Opcodes.INSTANCEOF, "java/util/HashSet");
            bridge.visitJumpInsn(Opcodes.IFNE, unsafe);
            bridge.visitVarInsn(Opcodes.ALOAD, 0);
            bridge.visitTypeInsn(Opcodes.INSTANCEOF, "java/util/LinkedList");
            bridge.visitJumpInsn(Opcodes.IFNE, unsafe);
            bridge.visitVarInsn(Opcodes.ALOAD, 0);
            bridge.visitTypeInsn(Opcodes.INSTANCEOF, "java/util/TreeSet");
            bridge.visitJumpInsn(Opcodes.IFNE, unsafe);
            bridge.visitVarInsn(Opcodes.ALOAD, 0);
            bridge.visitTypeInsn(Opcodes.INSTANCEOF, "java/util/ArrayDeque");
            bridge.visitJumpInsn(Opcodes.IFNE, unsafe);
            bridge.visitVarInsn(Opcodes.ALOAD, 0);
            bridge.visitTypeInsn(Opcodes.INSTANCEOF, "java/util/PriorityQueue");
            bridge.visitJumpInsn(Opcodes.IFNE, unsafe);
            bridge.visitVarInsn(Opcodes.ALOAD, 0);
            bridge.visitVarInsn(Opcodes.ALOAD, 1);
            bridge.visitLdcInsn(sourceFile);
            bridge.visitLdcInsn(line);
            bridge.visitMethodInsn(Opcodes.INVOKESTATIC, COLLECTION_HOOKS, "collectionAdd",
                    "(Ljava/util/Collection;Ljava/lang/Object;Ljava/lang/String;I)Z", false);
            bridge.visitJumpInsn(Opcodes.GOTO, done);
            bridge.visitLabel(unsafe);
            bridge.visitVarInsn(Opcodes.ALOAD, 0);
            bridge.visitVarInsn(Opcodes.ALOAD, 1);
            bridge.visitLdcInsn(sourceFile);
            bridge.visitLdcInsn(line);
            bridge.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "unsafeCollectionAdd",
                    "(Ljava/util/Collection;Ljava/lang/Object;Ljava/lang/String;I)Z", false);
            bridge.visitLabel(done);
            bridge.visitInsn(Opcodes.IRETURN);
            bridge.visitMaxs(0, 0);
            bridge.visitEnd();
            return new Handle(Opcodes.H_INVOKESTATIC, className, name, bridgeDesc, isInterface);
        }

        Handle reflectiveFieldSetBridge(String methodName, String methodDesc, int line) {
            String bridgeDesc = "(Ljava/lang/reflect/Field;" + methodDesc.substring(1);
            if (probeOnlyBridges) {
                return new Handle(Opcodes.H_INVOKESTATIC, className, "$rewind$reflective_" + methodName + "$probe",
                        bridgeDesc, isInterface);
            }
            String name = nextBridgeName("reflective_" + methodName);
            int access = Opcodes.ACC_STATIC | Opcodes.ACC_SYNTHETIC
                    | (isInterface ? Opcodes.ACC_PUBLIC : Opcodes.ACC_PRIVATE);
            MethodVisitor bridge = super.visitMethod(access, name, bridgeDesc, null, null);
            bridge.visitCode();
            Type[] argTypes = Type.getArgumentTypes(bridgeDesc);
            Type valueType = argTypes[2];
            int deferSlot = 2 + valueType.getSize();
            bridge.visitVarInsn(Opcodes.ALOAD, 0);
            bridge.visitVarInsn(Opcodes.ALOAD, 1);
            bridge.visitLdcInsn(sourceFile);
            bridge.visitLdcInsn(line);
            bridge.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onReflectiveFieldWriteBefore",
                    "(Ljava/lang/reflect/Field;Ljava/lang/Object;Ljava/lang/String;I)Z", false);
            bridge.visitVarInsn(Opcodes.ISTORE, deferSlot);
            bridge.visitVarInsn(Opcodes.ALOAD, 0);
            bridge.visitVarInsn(Opcodes.ALOAD, 1);
            bridge.visitVarInsn(valueType.getOpcode(Opcodes.ILOAD), 2);
            bridge.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/reflect/Field", methodName, methodDesc, false);
            bridge.visitVarInsn(Opcodes.ILOAD, deferSlot);
            bridge.visitVarInsn(Opcodes.ALOAD, 0);
            bridge.visitVarInsn(Opcodes.ALOAD, 1);
            bridge.visitLdcInsn(sourceFile);
            bridge.visitLdcInsn(Integer.valueOf(line));
            bridge.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onReflectiveFieldWriteAfter",
                    "(ZLjava/lang/reflect/Field;Ljava/lang/Object;Ljava/lang/String;I)V", false);
            bridge.visitInsn(Opcodes.RETURN);
            bridge.visitMaxs(0, 0);
            bridge.visitEnd();
            return new Handle(Opcodes.H_INVOKESTATIC, className, name, bridgeDesc, isInterface);
        }

        Handle reflectiveMethodInvokeBridge(int line) {
            String bridgeDesc = "(Ljava/lang/reflect/Method;Ljava/lang/Object;[Ljava/lang/Object;)Ljava/lang/Object;";
            if (probeOnlyBridges) {
                return new Handle(Opcodes.H_INVOKESTATIC, className, "$rewind$reflective_method_invoke$probe",
                        bridgeDesc, isInterface);
            }
            if (computeMaxsMode) {
                throw new RequiresComputeFramesException();
            }
            String name = nextBridgeName("reflective_method_invoke");
            int access = Opcodes.ACC_STATIC | Opcodes.ACC_SYNTHETIC
                    | (isInterface ? Opcodes.ACC_PUBLIC : Opcodes.ACC_PRIVATE);
            MethodVisitor bridge = super.visitMethod(access, name, bridgeDesc, null, null);
            bridge.visitCode();
            Label directLabel = new Label();
            bridge.visitVarInsn(Opcodes.ALOAD, 0);
            bridge.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "shouldInterceptMethodInvoke",
                    "(Ljava/lang/reflect/Method;)Z", false);
            bridge.visitJumpInsn(Opcodes.IFEQ, directLabel);
            bridge.visitVarInsn(Opcodes.ALOAD, 0);
            bridge.visitVarInsn(Opcodes.ALOAD, 1);
            bridge.visitVarInsn(Opcodes.ALOAD, 2);
            bridge.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "methodInvoke", bridgeDesc, false);
            bridge.visitInsn(Opcodes.ARETURN);
            bridge.visitLabel(directLabel);
            bridge.visitVarInsn(Opcodes.ALOAD, 0);
            bridge.visitVarInsn(Opcodes.ALOAD, 1);
            bridge.visitVarInsn(Opcodes.ALOAD, 2);
            bridge.visitLdcInsn(sourceFile);
            bridge.visitLdcInsn(Integer.valueOf(line));
            bridge.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onMethodInvokeBefore",
                    "(Ljava/lang/reflect/Method;Ljava/lang/Object;[Ljava/lang/Object;Ljava/lang/String;I)Z", false);
            bridge.visitVarInsn(Opcodes.ISTORE, 3);
            bridge.visitVarInsn(Opcodes.ALOAD, 0);
            bridge.visitVarInsn(Opcodes.ALOAD, 1);
            bridge.visitVarInsn(Opcodes.ALOAD, 2);
            bridge.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/reflect/Method", "invoke",
                    "(Ljava/lang/Object;[Ljava/lang/Object;)Ljava/lang/Object;", false);
            bridge.visitVarInsn(Opcodes.ASTORE, 4);
            bridge.visitVarInsn(Opcodes.ILOAD, 3);
            bridge.visitVarInsn(Opcodes.ALOAD, 4);
            bridge.visitVarInsn(Opcodes.ALOAD, 0);
            bridge.visitVarInsn(Opcodes.ALOAD, 1);
            bridge.visitVarInsn(Opcodes.ALOAD, 2);
            bridge.visitLdcInsn(sourceFile);
            bridge.visitLdcInsn(Integer.valueOf(line));
            bridge.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onMethodInvokeAfter",
                    "(ZLjava/lang/Object;Ljava/lang/reflect/Method;Ljava/lang/Object;[Ljava/lang/Object;Ljava/lang/String;I)Ljava/lang/Object;",
                    false);
            bridge.visitInsn(Opcodes.ARETURN);
            bridge.visitMaxs(0, 0);
            bridge.visitEnd();
            return new Handle(Opcodes.H_INVOKESTATIC, className, name, bridgeDesc, isInterface);
        }

        Handle atomicBridge(
                String owner,
                String atomicFamily,
                String name,
                String descriptor,
                int line
        ) {
            String bridgeDesc = "(L" + owner + ";" + descriptor.substring(1);
            if (probeOnlyBridges) {
                return new Handle(Opcodes.H_INVOKESTATIC, className, "$rewind$atomic_" + name + "$probe",
                        bridgeDesc, isInterface);
            }
            Type[] argTypes = Type.getArgumentTypes(descriptor);
            Type retType = Type.getReturnType(descriptor);
            boolean isWeakCas = name.startsWith("weakCompareAndSet")
                    && retType.getSort() == Type.BOOLEAN;
            boolean isExchange = name.startsWith("compareAndExchange") && argTypes.length >= 2
                    && retType.equals(argTypes[argTypes.length - 2]);
            if (computeMaxsMode && (isWeakCas || isExchange)) {
                throw new RequiresComputeFramesException();
            }
            String bridgeName = nextBridgeName("atomic_" + name);
            int access = Opcodes.ACC_STATIC | Opcodes.ACC_SYNTHETIC
                    | (isInterface ? Opcodes.ACC_PUBLIC : Opcodes.ACC_PRIVATE);
            MethodVisitor rawBridge = super.visitMethod(access, bridgeName, bridgeDesc, null, null);
            org.objectweb.asm.commons.GeneratorAdapter ga = new org.objectweb.asm.commons.GeneratorAdapter(
                    rawBridge, access, bridgeName, bridgeDesc);
            ga.visitCode();
            int targetLocal = ga.newLocal(Type.getObjectType(owner));
            ga.loadArg(0);
            ga.storeLocal(targetLocal);
            int[] argLocals = new int[argTypes.length];
            for (int i = 0; i < argTypes.length; i++) {
                argLocals[i] = ga.newLocal(argTypes[i]);
                ga.loadArg(i + 1);
                ga.storeLocal(argLocals[i]);
            }
            RewindMethodVisitor.emitInstrumentedAtomicCall(
                    ga, rawBridge, Opcodes.INVOKEVIRTUAL, owner, atomicFamily, name, descriptor, false,
                    sourceFile, line, computeMaxsMode, targetLocal, argLocals, argTypes);
            ga.returnValue();
            ga.visitMaxs(0, 0);
            ga.visitEnd();
            return new Handle(Opcodes.H_INVOKESTATIC, className, bridgeName, bridgeDesc, isInterface);
        }

        Handle byteBufferAliasBridge(String owner, String methodName, String methodDesc) {
            String bridgeDesc = "(L" + owner + ";" + methodDesc.substring(1);
            if (probeOnlyBridges) {
                return new Handle(Opcodes.H_INVOKESTATIC, className, "$rewind$bb_" + methodName + "$probe",
                        bridgeDesc, isInterface);
            }
            String name = nextBridgeName("bb_" + methodName);
            int access = Opcodes.ACC_STATIC | Opcodes.ACC_SYNTHETIC
                    | (isInterface ? Opcodes.ACC_PUBLIC : Opcodes.ACC_PRIVATE);
            MethodVisitor bridge = super.visitMethod(access, name, bridgeDesc, null, null);
            bridge.visitCode();
            Type[] argTypes = Type.getArgumentTypes(bridgeDesc);
            int posSlot = 0;
            for (Type t : argTypes) {
                posSlot += t.getSize();
            }
            boolean isDupOrRo = "duplicate".equals(methodName) || "asReadOnlyBuffer".equals(methodName);
            boolean isSlice0 = "slice".equals(methodName) && argTypes.length == 1;
            boolean isSlice2 = "slice".equals(methodName) && argTypes.length == 3;
            boolean isAligned = "alignedSlice".equals(methodName) && argTypes.length == 2;
            if (isSlice0 || isAligned) {
                bridge.visitVarInsn(Opcodes.ALOAD, 0);
                bridge.visitMethodInsn(Opcodes.INVOKESTATIC, VARHANDLES, "captureByteBufferPosition",
                        "(Ljava/nio/ByteBuffer;)I", false);
                bridge.visitVarInsn(Opcodes.ISTORE, posSlot);
            }
            int slot = 0;
            for (Type arg : argTypes) {
                bridge.visitVarInsn(arg.getOpcode(Opcodes.ILOAD), slot);
                slot += arg.getSize();
            }
            bridge.visitMethodInsn(Opcodes.INVOKEVIRTUAL, owner, methodName, methodDesc, false);
            bridge.visitInsn(Opcodes.DUP);
            bridge.visitVarInsn(Opcodes.ALOAD, 0);
            bridge.visitInsn(Opcodes.SWAP);
            if (isDupOrRo) {
                bridge.visitMethodInsn(Opcodes.INVOKESTATIC, VARHANDLES,
                        "registerByteBufferDuplicateOrReadOnly",
                        "(Ljava/nio/ByteBuffer;Ljava/nio/ByteBuffer;)V", false);
            } else if (isSlice0) {
                bridge.visitVarInsn(Opcodes.ILOAD, posSlot);
                bridge.visitMethodInsn(Opcodes.INVOKESTATIC, VARHANDLES,
                        "registerByteBufferSlice",
                        "(Ljava/nio/ByteBuffer;Ljava/nio/ByteBuffer;I)V", false);
            } else if (isSlice2) {
                bridge.visitVarInsn(Opcodes.ILOAD, 1);
                bridge.visitMethodInsn(Opcodes.INVOKESTATIC, VARHANDLES,
                        "registerByteBufferSlice",
                        "(Ljava/nio/ByteBuffer;Ljava/nio/ByteBuffer;I)V", false);
            } else if (isAligned) {
                bridge.visitVarInsn(Opcodes.ILOAD, posSlot);
                bridge.visitVarInsn(Opcodes.ILOAD, 1);
                bridge.visitMethodInsn(Opcodes.INVOKESTATIC, VARHANDLES,
                        "registerByteBufferAlignedSlice",
                        "(Ljava/nio/ByteBuffer;Ljava/nio/ByteBuffer;II)V", false);
            }
            bridge.visitInsn(Opcodes.ARETURN);
            bridge.visitMaxs(0, 0);
            bridge.visitEnd();
            return new Handle(Opcodes.H_INVOKESTATIC, className, name, bridgeDesc, isInterface);
        }

        @Override
        public MethodVisitor visitMethod(int access, String name, String descriptor, String signature, String[] exceptions) {
            if ((access & Opcodes.ACC_NATIVE) != 0 && className != null) {
                if (dev.rewind.rt.RewindJniObserver.isEnabled()) {
                    dev.rewind.rt.RewindJniObserver.registerDeclaredNative(className, name, descriptor);
                }
                if (staticUndoLogEnabled) {
                    dev.rewind.rt.RewindStaticUndoLog.markUnsafeClass(className);
                }
            }
            if ("$jacocoInit".equals(name) || name.startsWith("$jacoco")) {
                return super.visitMethod(access, name, descriptor, signature, exceptions);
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
            ExecutorDescriptorRegistry.MatchedCall descriptorRunCall = null;
            if (!isInit && !isClinit && !isThreadRun) {
                descriptorRunCall = descriptorRegistry.matchMethodEntry(className, name, descriptor, hierarchyLookup);
            }
            if (computeMaxsMode && (wrapSynchronized || isThreadRun || isClinit || descriptorRunCall != null
                    || isThreadSubclass || isLockSubclass)) {
                throw new RequiresComputeFramesException();
            }

            TwoPassMethodAnalyzer.MethodAnalysis methodAnalysis =
                    classAnalysis != null ? classAnalysis.getMethod(name, descriptor) : null;
            if (methodAnalysis != null
                    && methodAnalysis.pureCopyEligible
                    && !wrapSynchronized
                    && !isThreadRun
                    && !isClinit
                    && descriptorRunCall == null
                    && !isThreadSubclass
                    && !isLockSubclass
                    && !hasUserDollarFieldAccess(name, descriptor)) {
                PURE_METHOD_RAW_COPY_COUNT.incrementAndGet();
                return mv;
            }

            RewindMethodVisitor rewindMv = new RewindMethodVisitor(
                    this, mv, outAccess, name, descriptor,
                    classVersion, className, sourceFile, isStatic, isClinit, isInit,
                    isThreadSubclass, isLockSubclass, wrapSynchronized, isThreadRun,
                    syncGranularity, staleReadsEnabled, hasMutableStaticFields, loader, fieldMetaCache,
                    descriptorRegistry, hierarchyLookup, descriptorRunCall,
                    lineStepsEnabled, staticUndoLogEnabled, summaryIndex, surgicalSpec,
                    classAnalysis, methodAnalysis
            );
            MethodVisitor trackingMv = new OrdinalTrackingMethodVisitor(
                    this, rewindMv, className, name, descriptor, methodAnalysis, surgicalSpec);
            if ((classVersion & 0xffff) <= Opcodes.V1_6) {
                return new org.objectweb.asm.commons.JSRInlinerAdapter(
                        trackingMv, outAccess, name, descriptor, signature, exceptions);
            }
            return trackingMv;
        }

        private boolean hasUserDollarFieldAccess(String methodName, String methodDescriptor) {
            if (sourceReader == null || classAnalysis == null || methodName == null || methodDescriptor == null) {
                return false;
            }
            if (dollarFieldPureMethods == null) {
                final Set<String> found = new HashSet<String>();
                sourceReader.accept(new ClassVisitor(Opcodes.ASM9) {
                    @Override
                    public MethodVisitor visitMethod(
                            int access, final String mName, final String mDesc, String signature, String[] exceptions) {
                        TwoPassMethodAnalyzer.MethodAnalysis ma = classAnalysis.getMethod(mName, mDesc);
                        if (ma == null || !ma.pureCopyEligible) {
                            return null;
                        }
                        final String key = mName + mDesc;
                        return new MethodVisitor(Opcodes.ASM9) {
                            @Override
                            public void visitFieldInsn(int opcode, String owner, String fieldName, String desc) {
                                if (fieldName != null
                                        && fieldName.startsWith("$")
                                        && owner != null
                                        && !owner.startsWith("java/")
                                        && !owner.startsWith("javax/")
                                        && !owner.startsWith("org/jacoco/")
                                        && !isRewindInternal(owner)
                                        && !fieldMetaCache.shouldSkipField(loader, owner, fieldName, desc)) {
                                    found.add(key);
                                }
                            }
                        };
                    }
                }, ClassReader.SKIP_DEBUG | ClassReader.SKIP_FRAMES);
                dollarFieldPureMethods = found;
            }
            return dollarFieldPureMethods.contains(methodName + methodDescriptor);
        }

        void recordEmittedSurgicalTarget(String targetKey) {
            if (targetKey != null) {
                emittedSurgicalTargetKeys.add(targetKey);
            }
        }

        @Override
        public void visitEnd() {
            if (surgicalSpec != null && !surgicalSpec.isEmpty() && surgicalSpec.targetsClass(className)) {
                for (RewindSurgicalStrategy.TargetBci entry : surgicalSpec.entries()) {
                    if (className.equals(entry.className)) {
                        boolean resolved = emittedSurgicalTargetKeys.contains(entry.key);
                        if (resolved) {
                            SURGICAL_RESOLUTION_MANIFEST.put(entry.key, Boolean.TRUE);
                        } else {
                            SURGICAL_RESOLUTION_MANIFEST.putIfAbsent(entry.key, Boolean.FALSE);
                            degradedRecorded = true;
                            dev.rewind.rt.RewindInstrumentationCoverage.record(
                                    className,
                                    dev.rewind.rt.RewindInstrumentationCoverage.KIND_DEGRADED,
                                    "surgical_target_unmatched: " + entry.key,
                                    codeSource);
                        }
                    }
                }
            }
            super.visitEnd();
        }
    }

    private static final class OrdinalTrackingMethodVisitor extends MethodVisitor {
        private final RewindClassVisitor enclosing;
        private final RewindMethodVisitor target;
        private final String className;
        private final String methodName;
        private final String methodDesc;
        private final TwoPassMethodAnalyzer.MethodAnalysis methodAnalysis;
        private final RewindSurgicalStrategy.TargetSpec surgicalSpec;
        private final boolean surgicalTargetMethod;
        private int realInsnOrdinal = 0;

        OrdinalTrackingMethodVisitor(
                RewindClassVisitor enclosing,
                RewindMethodVisitor target,
                String className,
                String methodName,
                String methodDesc,
                TwoPassMethodAnalyzer.MethodAnalysis methodAnalysis,
                RewindSurgicalStrategy.TargetSpec surgicalSpec
        ) {
            super(Opcodes.ASM9, target);
            this.enclosing = enclosing;
            this.target = target;
            this.className = className;
            this.methodName = methodName;
            this.methodDesc = methodDesc;
            this.methodAnalysis = methodAnalysis;
            this.surgicalSpec = surgicalSpec;
            this.surgicalTargetMethod = surgicalSpec != null
                    && !surgicalSpec.isEmpty()
                    && surgicalSpec.targetsMethod(className, methodName, methodDesc);
        }

        private int nextOrdinal() {
            int ord = this.realInsnOrdinal++;
            target.setCurrentRealInsnOrdinal(ord);
            return ord;
        }

        private List<RewindSurgicalStrategy.TargetBci> rolesForOrdinal(int ord) {
            if (!surgicalTargetMethod) {
                return Collections.emptyList();
            }
            int origBci = methodAnalysis != null ? methodAnalysis.getBciForRealInsn(ord) : -1;
            if (origBci < 0) {
                return Collections.emptyList();
            }
            return surgicalSpec.getRolesForBci(className, methodName, methodDesc, origBci);
        }

        private void emitSurgicalBefore(List<RewindSurgicalStrategy.TargetBci> roles) {
            for (int i = 0; i < roles.size(); i++) {
                RewindSurgicalStrategy.TargetBci tb = roles.get(i);
                if (tb.roleCode == RewindSurgicalStrategy.ROLE_WINDOW_CLOSE_BEFORE
                        || tb.roleCode == RewindSurgicalStrategy.ROLE_CONFLICT_WRITE) {
                    target.emitSurgicalPoint(tb.key, tb.roleCode);
                    enclosing.recordEmittedSurgicalTarget(tb.key);
                }
            }
        }

        private void emitSurgicalAfter(List<RewindSurgicalStrategy.TargetBci> roles) {
            for (int i = 0; i < roles.size(); i++) {
                RewindSurgicalStrategy.TargetBci tb = roles.get(i);
                if (tb.roleCode == RewindSurgicalStrategy.ROLE_WINDOW_OPEN_AFTER) {
                    target.emitSurgicalPoint(tb.key, tb.roleCode);
                    enclosing.recordEmittedSurgicalTarget(tb.key);
                }
            }
        }

        @Override
        public void visitInsn(int opcode) {
            List<RewindSurgicalStrategy.TargetBci> roles = rolesForOrdinal(nextOrdinal());
            if (!roles.isEmpty()) emitSurgicalBefore(roles);
            super.visitInsn(opcode);
            if (!roles.isEmpty()) emitSurgicalAfter(roles);
        }

        @Override
        public void visitIntInsn(int opcode, int operand) {
            List<RewindSurgicalStrategy.TargetBci> roles = rolesForOrdinal(nextOrdinal());
            if (!roles.isEmpty()) emitSurgicalBefore(roles);
            super.visitIntInsn(opcode, operand);
            if (!roles.isEmpty()) emitSurgicalAfter(roles);
        }

        @Override
        public void visitVarInsn(int opcode, int varIndex) {
            List<RewindSurgicalStrategy.TargetBci> roles = rolesForOrdinal(nextOrdinal());
            if (!roles.isEmpty()) emitSurgicalBefore(roles);
            super.visitVarInsn(opcode, varIndex);
            if (!roles.isEmpty()) emitSurgicalAfter(roles);
        }

        @Override
        public void visitTypeInsn(int opcode, String type) {
            List<RewindSurgicalStrategy.TargetBci> roles = rolesForOrdinal(nextOrdinal());
            if (!roles.isEmpty()) emitSurgicalBefore(roles);
            super.visitTypeInsn(opcode, type);
            if (!roles.isEmpty()) emitSurgicalAfter(roles);
        }

        @Override
        public void visitFieldInsn(int opcode, String owner, String name, String descriptor) {
            List<RewindSurgicalStrategy.TargetBci> roles = rolesForOrdinal(nextOrdinal());
            if (!roles.isEmpty()) emitSurgicalBefore(roles);
            super.visitFieldInsn(opcode, owner, name, descriptor);
            if (!roles.isEmpty()) emitSurgicalAfter(roles);
        }

        @Override
        public void visitMethodInsn(int opcode, String owner, String name, String descriptor, boolean isInterface) {
            List<RewindSurgicalStrategy.TargetBci> roles = rolesForOrdinal(nextOrdinal());
            if (!roles.isEmpty()) emitSurgicalBefore(roles);
            super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
            if (!roles.isEmpty()) emitSurgicalAfter(roles);
        }

        @Override
        public void visitInvokeDynamicInsn(String name, String descriptor, Handle bootstrapMethodHandle, Object... bootstrapMethodArguments) {
            List<RewindSurgicalStrategy.TargetBci> roles = rolesForOrdinal(nextOrdinal());
            if (!roles.isEmpty()) emitSurgicalBefore(roles);
            super.visitInvokeDynamicInsn(name, descriptor, bootstrapMethodHandle, bootstrapMethodArguments);
            if (!roles.isEmpty()) emitSurgicalAfter(roles);
        }

        @Override
        public void visitJumpInsn(int opcode, Label label) {
            List<RewindSurgicalStrategy.TargetBci> roles = rolesForOrdinal(nextOrdinal());
            if (!roles.isEmpty()) emitSurgicalBefore(roles);
            super.visitJumpInsn(opcode, label);
            if (!roles.isEmpty()) emitSurgicalAfter(roles);
        }

        @Override
        public void visitLdcInsn(Object value) {
            List<RewindSurgicalStrategy.TargetBci> roles = rolesForOrdinal(nextOrdinal());
            if (!roles.isEmpty()) emitSurgicalBefore(roles);
            super.visitLdcInsn(value);
            if (!roles.isEmpty()) emitSurgicalAfter(roles);
        }

        @Override
        public void visitIincInsn(int varIndex, int increment) {
            List<RewindSurgicalStrategy.TargetBci> roles = rolesForOrdinal(nextOrdinal());
            if (!roles.isEmpty()) emitSurgicalBefore(roles);
            super.visitIincInsn(varIndex, increment);
            if (!roles.isEmpty()) emitSurgicalAfter(roles);
        }

        @Override
        public void visitTableSwitchInsn(int min, int max, Label dflt, Label... labels) {
            List<RewindSurgicalStrategy.TargetBci> roles = rolesForOrdinal(nextOrdinal());
            if (!roles.isEmpty()) emitSurgicalBefore(roles);
            super.visitTableSwitchInsn(min, max, dflt, labels);
            if (!roles.isEmpty()) emitSurgicalAfter(roles);
        }

        @Override
        public void visitLookupSwitchInsn(Label dflt, int[] keys, Label[] labels) {
            List<RewindSurgicalStrategy.TargetBci> roles = rolesForOrdinal(nextOrdinal());
            if (!roles.isEmpty()) emitSurgicalBefore(roles);
            super.visitLookupSwitchInsn(dflt, keys, labels);
            if (!roles.isEmpty()) emitSurgicalAfter(roles);
        }

        @Override
        public void visitMultiANewArrayInsn(String descriptor, int numDimensions) {
            List<RewindSurgicalStrategy.TargetBci> roles = rolesForOrdinal(nextOrdinal());
            if (!roles.isEmpty()) emitSurgicalBefore(roles);
            super.visitMultiANewArrayInsn(descriptor, numDimensions);
            if (!roles.isEmpty()) emitSurgicalAfter(roles);
        }
    }

    private static final class RewindMethodVisitor extends AdviceAdapter {
        private final int classVersion;
        private final String className;
        private final String methodDescriptor;
        private final String sourceFile;
        private final boolean isStatic;
        private final boolean isClinit;
        private final boolean isInit;
        private final boolean isThreadSubclass;
        private final boolean isLockSubclass;
        private final boolean wrapSynchronized;
        private final boolean isThreadRun;
        private final boolean syncGranularity;
        private final boolean staleReadsEnabled;
        private final boolean hasMutableStaticFields;
        private final ClassLoader loader;
        private final FieldMetaCache fieldMetaCache;
        private final ExecutorDescriptorRegistry descriptorRegistry;
        private final ExecutorDescriptorRegistry.HierarchyLookup hierarchyLookup;
        private final ExecutorDescriptorRegistry.MatchedCall descriptorRunCall;
        private final int descriptorRunPayloadSlot;
        private final boolean lineStepsEnabled;
        private final boolean staticUndoLogEnabled;
        private final ClassSummaryIndex summaryIndex;
        private final boolean surgicalMode;
        private final TwoPassMethodAnalyzer.ClassAnalysis classAnalysis;
        private final TwoPassMethodAnalyzer.MethodAnalysis methodAnalysis;

        private int currentLine = 0;
        private int currentRealInsnOrdinal = 0;
        private boolean methodEntered = false;
        private boolean instructionsEmittedAfterLabel = false;
        private boolean allocatedLocal = false;
        private Label tryStart;
        private Label tryEnd;
        private Label catchHandler;
        // synchronized-method wrapper: local holding the locked reference, and the in-range normal exit.
        private int syncMethodLockLocal = -1;
        private Label syncNormalExit;
        // MONITORENTER site index -> local holding the reference locked there (paired methods).
        private int[] monitorLockLocals;

        private final RewindClassVisitor enclosing;
        private int normalReturn = -1;

        RewindMethodVisitor(
                RewindClassVisitor enclosing,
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
                boolean isThreadSubclass,
                boolean isLockSubclass,
                boolean wrapSynchronized,
                boolean isThreadRun,
                boolean syncGranularity,
                boolean staleReadsEnabled,
                boolean hasMutableStaticFields,
                ClassLoader loader,
                FieldMetaCache fieldMetaCache,
                ExecutorDescriptorRegistry descriptorRegistry,
                ExecutorDescriptorRegistry.HierarchyLookup hierarchyLookup,
                ExecutorDescriptorRegistry.MatchedCall descriptorRunCall,
                boolean lineStepsEnabled,
                boolean staticUndoLogEnabled,
                ClassSummaryIndex summaryIndex,
                RewindSurgicalStrategy.TargetSpec surgicalSpec,
                TwoPassMethodAnalyzer.ClassAnalysis classAnalysis,
                TwoPassMethodAnalyzer.MethodAnalysis methodAnalysis
        ) {
            super(Opcodes.ASM9, mv, access, name, descriptor);
            this.enclosing = enclosing;
            this.classVersion = classVersion;
            this.className = className;
            this.methodDescriptor = descriptor;
            this.sourceFile = sourceFile;
            this.isStatic = isStatic;
            this.isClinit = isClinit;
            this.isInit = isInit;
            this.isThreadSubclass = isThreadSubclass;
            this.isLockSubclass = isLockSubclass;
            this.wrapSynchronized = wrapSynchronized;
            this.isThreadRun = isThreadRun;
            this.syncGranularity = syncGranularity;
            this.staleReadsEnabled = staleReadsEnabled;
            this.hasMutableStaticFields = hasMutableStaticFields;
            this.loader = loader;
            this.fieldMetaCache = fieldMetaCache;
            this.descriptorRegistry = descriptorRegistry;
            this.hierarchyLookup = hierarchyLookup;
            this.descriptorRunCall = descriptorRunCall;
            this.lineStepsEnabled = lineStepsEnabled;
            this.staticUndoLogEnabled = staticUndoLogEnabled;
            this.summaryIndex = summaryIndex != null ? summaryIndex : ClassSummaryIndex.empty();
            this.surgicalMode = surgicalSpec != null && !surgicalSpec.isEmpty();
            this.classAnalysis = classAnalysis;
            this.methodAnalysis = methodAnalysis;
            int resolvedPayloadSlot = -1;
            if (descriptorRunCall != null) {
                Type[] argTypes = Type.getArgumentTypes(descriptor);
                if (argTypes.length > 0) {
                    int ruleParam = descriptorRunCall.rule.taskParam;
                    int idx = (ruleParam >= 0 && ruleParam < argTypes.length) ? ruleParam : 0;
                    int sort = argTypes[idx].getSort();
                    if (sort == Type.OBJECT || sort == Type.ARRAY) {
                        int slot = isStatic ? 0 : 1;
                        for (int i = 0; i < idx; i++) {
                            slot += argTypes[i].getSize();
                        }
                        resolvedPayloadSlot = slot;
                    }
                }
            }
            this.descriptorRunPayloadSlot = resolvedPayloadSlot;
        }

        @Override
        protected void onMethodEnter() {
            methodEntered = true;
            if (isClinit) {
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onClinitEnter", "()V", false);
                emitStaticUndoClinitHook("enterClinit");
                if (staticUndoLogEnabled && classAnalysis != null && classAnalysis.clinitRetireReason != null) {
                    mv.visitLdcInsn(classAnalysis.clinitRetireReason);
                    mv.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            "dev/rewind/rt/RewindStaticUndoLog",
                            "requireRetire",
                            "(Ljava/lang/String;)V",
                            false
                    );
                }
            }
            if (isThreadRun) {
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onThreadBodyEnter", "()V", false);
            }
            if (descriptorRunCall != null) {
                emitDescriptorRunHook("onTaskRunEnter");
            }
            if (wrapSynchronized) {
                // Same shape javac emits for a synchronized block, so HotSpot still sees balanced monitors:
                // ref = monitorEnterRef(target); DUP; ASTORE L; MONITORENTER (the real monitor of the target
                // unless the scheduler models it, then a private token).
                pushSynchronizedTarget();
                mv.visitLdcInsn(sourceFile);
                emitInt(mv, currentLine);
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "monitorEnterRef", MONITOR_REF_DESC, false);
                mv.visitInsn(Opcodes.DUP);
                syncMethodLockLocal = newLocal(Type.getObjectType("java/lang/Object"));
                mv.visitVarInsn(Opcodes.ASTORE, syncMethodLockLocal);
                mv.visitInsn(Opcodes.MONITORENTER);
                syncNormalExit = new Label();
            }
            if (wrapSynchronized || isThreadRun || isClinit || descriptorRunCall != null) {
                tryStart = new Label();
                tryEnd = new Label();
                catchHandler = new Label();
                mv.visitLabel(tryStart);
            }
        }

        /** Virtual release first, then the physical MONITOREXIT of the reference locked on entry. */
        private void emitSyncMethodMonitorExit() {
            pushSynchronizedTarget();
            mv.visitLdcInsn(sourceFile);
            emitInt(mv, currentLine);
            mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "monitorExit", "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
            mv.visitVarInsn(Opcodes.ALOAD, syncMethodLockLocal);
            mv.visitInsn(Opcodes.MONITOREXIT);
        }

        @Override
        protected void onMethodExit(int opcode) {
            if (opcode == Opcodes.ATHROW) {
                return;
            }
            // wrapSynchronized: the monitor was already released inside the protected range (visitMaxs).
            if (descriptorRunCall != null) {
                emitDescriptorRunHook("onTaskRunExit");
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
                emitStaticUndoClinitHook("exitClinit");
            }
        }

        @Override
        public void visitMaxs(int maxStack, int maxLocals) {
            if ((wrapSynchronized || isThreadRun || isClinit || descriptorRunCall != null) && tryStart != null) {
                if (wrapSynchronized && normalReturn != -1) {
                    // Inside the catch-all range like javac's normal-path monitorexit: if the virtual release
                    // throws (abort), the handler releases the physical monitor exactly once.
                    mv.visitLabel(syncNormalExit);
                    emitSyncMethodMonitorExit();
                }
                mv.visitLabel(tryEnd);
                if (normalReturn != -1) {
                    onMethodExit(normalReturn);
                    if (wrapSynchronized && normalReturn == Opcodes.ARETURN) {
                        Type retType = Type.getReturnType(methodDescriptor);
                        if (retType.getSort() == Type.OBJECT && !"java/lang/Object".equals(retType.getInternalName())) {
                            mv.visitTypeInsn(Opcodes.CHECKCAST, retType.getInternalName());
                        }
                    }
                    mv.visitInsn(normalReturn);
                }
                mv.visitLabel(catchHandler);
                Label syncHandlerEnd = null;
                if (wrapSynchronized) {
                    // Self-covering like javac's handler; the second virtual release is a no-op.
                    emitSyncMethodMonitorExit();
                    syncHandlerEnd = new Label();
                    mv.visitLabel(syncHandlerEnd);
                }
                if (descriptorRunCall != null) {
                    emitDescriptorRunHook("onTaskRunExit");
                }
                if (isThreadRun) {
                    // Outermost managed body: the hook dispatches the uncaught-exception handler under the turn
                    // and exits the body, then run() returns normally. Otherwise exit and rethrow as before.
                    Label rethrow = new Label();
                    mv.visitInsn(Opcodes.DUP);
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onThreadBodyExitExceptionally",
                            "(Ljava/lang/Throwable;)Z", false);
                    mv.visitJumpInsn(Opcodes.IFEQ, rethrow);
                    mv.visitInsn(Opcodes.POP);
                    mv.visitInsn(Opcodes.RETURN);
                    mv.visitLabel(rethrow);
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onThreadBodyExit", "()V", false);
                }
                if (isClinit) {
                    emitStaticUndoClinitHook("exitClinitExceptionally");
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onClinitExit", "()V", false);
                }
                mv.visitInsn(Opcodes.ATHROW);
                mv.visitTryCatchBlock(tryStart, tryEnd, catchHandler, null);
                if (syncHandlerEnd != null) {
                    mv.visitTryCatchBlock(catchHandler, syncHandlerEnd, catchHandler, null);
                }
            }
            super.visitMaxs(maxStack, maxLocals);
        }

        private void emitStaticUndoClinitHook(String methodName) {
            if (!staticUndoLogEnabled || className == null) {
                return;
            }
            if ((classVersion & 0xFFFF) < Opcodes.V1_5) {
                mv.visitLdcInsn(className);
                mv.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        "dev/rewind/rt/RewindStaticUndoLog",
                        methodName + "Name",
                        "(Ljava/lang/String;)V",
                        false
                );
                return;
            }
            mv.visitLdcInsn(Type.getObjectType(className));
            mv.visitMethodInsn(
                    Opcodes.INVOKESTATIC,
                    "dev/rewind/rt/RewindStaticUndoLog",
                    methodName,
                    "(Ljava/lang/Class;)V",
                    false
            );
        }

        private void emitDescriptorRunHook(String hookMethodName) {
            if (isStatic) {
                mv.visitInsn(Opcodes.ACONST_NULL);
            } else {
                mv.visitVarInsn(Opcodes.ALOAD, 0);
            }
            if (descriptorRunPayloadSlot >= 0) {
                mv.visitVarInsn(Opcodes.ALOAD, descriptorRunPayloadSlot);
            } else {
                mv.visitInsn(Opcodes.ACONST_NULL);
            }
            mv.visitLdcInsn("run:" + descriptorRunCall.descriptor.id);
            mv.visitLdcInsn(sourceFile);
            emitInt(mv, currentLine);
            mv.visitMethodInsn(
                    Opcodes.INVOKESTATIC,
                    ASYNC_BOUNDARY,
                    hookMethodName,
                    "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;I)V",
                    false
            );
        }

        void setCurrentRealInsnOrdinal(int ordinal) {
            this.currentRealInsnOrdinal = ordinal;
        }

        void emitSurgicalPoint(String siteKey, int roleCode) {
            super.visitLdcInsn(siteKey);
            pushInt(roleCode);
            super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onSurgicalPoint", "(Ljava/lang/String;I)V", false);
        }

        @Override
        public void visitLabel(Label label) {
            instructionsEmittedAfterLabel = false;
            super.visitLabel(label);
        }

        @Override
        public void visitFrame(int type, int numLocal, Object[] local, int numStack, Object[] stack) {
            if (enclosing.computeMaxsMode && (instructionsEmittedAfterLabel || allocatedLocal)) {
                throw new RequiresComputeFramesException();
            }
            instructionsEmittedAfterLabel = false;
            super.visitFrame(type, numLocal, local, numStack, stack);
        }

        @Override
        public int newLocal(Type type) {
            if (enclosing.computeMaxsMode && methodAnalysis != null && methodAnalysis.hasBranchesOrFrames) {
                throw new RequiresComputeFramesException();
            }
            allocatedLocal = true;
            return super.newLocal(type);
        }

        @Override
        public void visitLineNumber(int line, Label start) {
            this.currentLine = line;
            super.visitLineNumber(line, start);
            if (lineStepsEnabled && !syncGranularity && !surgicalMode && !isClinit && (!isInit || methodEntered)) {
                instructionsEmittedAfterLabel = true;
                super.visitLdcInsn(className);
                super.visitLdcInsn(sourceFile);
                pushInt(line);
                super.visitLdcInsn("line");
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onStep", "(Ljava/lang/String;Ljava/lang/String;ILjava/lang/String;)V", false);
            }
        }

        private boolean isSyncFreeLoopBackEdgeHere() {
            return !isClinit
                    && (!isInit || methodEntered)
                    && !surgicalMode
                    && methodAnalysis != null
                    && methodAnalysis.syncFreeLoopBackEdgeIndices.contains(Integer.valueOf(currentRealInsnOrdinal));
        }

        private void emitLoopBackEdgeHook() {
            String loc = dev.rewind.rt.RewindHooks.normalizeLoc(className, sourceFile, currentLine);
            super.visitLdcInsn(loc);
            super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onLoopBackEdge", "(Ljava/lang/String;)V", false);
        }

        private static int negateJumpOpcode(int opcode) {
            switch (opcode) {
                case Opcodes.IFEQ:
                    return Opcodes.IFNE;
                case Opcodes.IFNE:
                    return Opcodes.IFEQ;
                case Opcodes.IFLT:
                    return Opcodes.IFGE;
                case Opcodes.IFGE:
                    return Opcodes.IFLT;
                case Opcodes.IFGT:
                    return Opcodes.IFLE;
                case Opcodes.IFLE:
                    return Opcodes.IFGT;
                case Opcodes.IF_ICMPEQ:
                    return Opcodes.IF_ICMPNE;
                case Opcodes.IF_ICMPNE:
                    return Opcodes.IF_ICMPEQ;
                case Opcodes.IF_ICMPLT:
                    return Opcodes.IF_ICMPGE;
                case Opcodes.IF_ICMPGE:
                    return Opcodes.IF_ICMPLT;
                case Opcodes.IF_ICMPGT:
                    return Opcodes.IF_ICMPLE;
                case Opcodes.IF_ICMPLE:
                    return Opcodes.IF_ICMPGT;
                case Opcodes.IF_ACMPEQ:
                    return Opcodes.IF_ACMPNE;
                case Opcodes.IF_ACMPNE:
                    return Opcodes.IF_ACMPEQ;
                case Opcodes.IFNULL:
                    return Opcodes.IFNONNULL;
                case Opcodes.IFNONNULL:
                    return Opcodes.IFNULL;
                default:
                    return -1;
            }
        }

        @Override
        public void visitJumpInsn(int opcode, Label label) {
            if (isSyncFreeLoopBackEdgeHere()) {
                int negated = negateJumpOpcode(opcode);
                if (negated != -1) {
                    if (enclosing.computeMaxsMode) {
                        throw new RequiresComputeFramesException();
                    }
                    Label skip = new Label();
                    super.visitJumpInsn(negated, skip);
                    emitLoopBackEdgeHook();
                    super.visitJumpInsn(Opcodes.GOTO, label);
                    super.visitLabel(skip);
                    return;
                }
                emitLoopBackEdgeHook();
            }
            super.visitJumpInsn(opcode, label);
        }

        @Override
        public void visitTableSwitchInsn(int min, int max, Label dflt, Label... labels) {
            if (isSyncFreeLoopBackEdgeHere()) {
                emitLoopBackEdgeHook();
            }
            super.visitTableSwitchInsn(min, max, dflt, labels);
        }

        @Override
        public void visitLookupSwitchInsn(Label dflt, int[] keys, Label[] labels) {
            if (isSyncFreeLoopBackEdgeHere()) {
                emitLoopBackEdgeHook();
            }
            super.visitLookupSwitchInsn(dflt, keys, labels);
        }

        @Override
        public void visitFieldInsn(int opcode, String owner, String name, String descriptor) {
            if (!isClinit && (!isInit || methodEntered)
                    && !owner.startsWith("java/") && !owner.startsWith("javax/")
                    && !owner.startsWith("org/jacoco/")
                    && !isRewindInternal(owner)) {
                FieldMetaCache.ClassFieldInfo declaringMeta =
                        fieldMetaCache.findDeclaringClassInfo(loader, owner, name, descriptor);
                boolean ownerCanonical = declaringMeta != null && declaringMeta.getInternalName() != null;
                String hookOwner = ownerCanonical ? declaringMeta.getInternalName() : owner;
                boolean isVolatile = declaringMeta != null && declaringMeta.isVolatileField(name, descriptor);
                boolean shouldSkip = declaringMeta != null && declaringMeta.isSkipField(name, descriptor);
                boolean isEffectivelyFinal = (summaryIndex != null
                        && (summaryIndex.isEffectivelyFinalField(hookOwner, name)
                                || (!hookOwner.equals(owner) && summaryIndex.isEffectivelyFinalField(owner, name))))
                        || (classAnalysis != null && hookOwner.equals(className) && classAnalysis.isLocalEffectivelyFinal(name));
                boolean instrumentField;
                if (isEffectivelyFinal && !isVolatile) {
                    instrumentField = false;
                } else if (surgicalMode) {
                    instrumentField = isVolatile;
                } else {
                    instrumentField = (syncGranularity && !staleReadsEnabled)
                            ? isVolatile
                            : !shouldSkip;
                }
                if (instrumentField) {
                    if (opcode == Opcodes.GETSTATIC) {
                        pushStaticFieldTarget(owner, hookOwner);
                        emitOnFieldAccess(hookOwner, name, descriptor, ownerCanonical, false, isVolatile);
                        super.visitFieldInsn(opcode, owner, name, descriptor);
                        if (staleReadsEnabled && !isVolatile) {
                            Label skipStale = new Label();
                            super.visitFieldInsn(Opcodes.GETSTATIC, HOOKS, "STALE_READS_ACTIVE", "Z");
                            super.visitJumpInsn(Opcodes.IFEQ, skipStale);
                            Type fieldType = Type.getType(descriptor);
                            int valLocal = newLocal(fieldType);
                            storeLocal(valLocal);
                            pushStaticFieldTarget(owner, hookOwner);
                            super.visitLdcInsn(hookOwner);
                            super.visitLdcInsn(name);
                            super.visitLdcInsn(descriptor);
                            super.visitInsn(ownerCanonical ? Opcodes.ICONST_1 : Opcodes.ICONST_0);
                            loadLocal(valLocal);
                            pushFileLine();
                            emitMaybeStaleReadCall(fieldType, descriptor);
                            super.visitLabel(skipStale);
                        }
                        return;
                    } else if (opcode == Opcodes.PUTSTATIC) {
                        pushStaticFieldTarget(owner, hookOwner);
                        emitOnFieldAccess(hookOwner, name, descriptor, ownerCanonical, true, isVolatile);
                        if (staleReadsEnabled && !isVolatile) {
                            Label skipStale = new Label();
                            super.visitFieldInsn(Opcodes.GETSTATIC, HOOKS, "STALE_READS_ACTIVE", "Z");
                            super.visitJumpInsn(Opcodes.IFEQ, skipStale);
                            Type fieldType = Type.getType(descriptor);
                            int newValLocal = newLocal(fieldType);
                            storeLocal(newValLocal);
                            pushStaticFieldTarget(owner, hookOwner);
                            super.visitLdcInsn(hookOwner);
                            super.visitLdcInsn(name);
                            super.visitLdcInsn(descriptor);
                            super.visitInsn(ownerCanonical ? Opcodes.ICONST_1 : Opcodes.ICONST_0);
                            super.visitFieldInsn(Opcodes.GETSTATIC, owner, name, descriptor);
                            box(fieldType);
                            loadLocal(newValLocal);
                            box(fieldType);
                            pushFileLine();
                            super.visitMethodInsn(
                                    Opcodes.INVOKESTATIC,
                                    HOOKS,
                                    "recordNonVolatileWrite",
                                    "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;ZLjava/lang/Object;Ljava/lang/Object;Ljava/lang/String;I)V",
                                    false
                            );
                            loadLocal(newValLocal);
                            super.visitLabel(skipStale);
                        }
                    } else if (opcode == Opcodes.GETFIELD) {
                        super.visitInsn(Opcodes.DUP);
                        emitOnFieldAccess(hookOwner, name, descriptor, ownerCanonical, false, isVolatile);
                        if (staleReadsEnabled && !isVolatile) {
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
                            super.visitLdcInsn(hookOwner);
                            super.visitLdcInsn(name);
                            super.visitLdcInsn(descriptor);
                            super.visitInsn(ownerCanonical ? Opcodes.ICONST_1 : Opcodes.ICONST_0);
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
                        emitOnFieldAccess(hookOwner, name, descriptor, ownerCanonical, true, isVolatile);
                        if (staleReadsEnabled && !isVolatile) {
                            Label skipStale = new Label();
                            super.visitFieldInsn(Opcodes.GETSTATIC, HOOKS, "STALE_READS_ACTIVE", "Z");
                            super.visitJumpInsn(Opcodes.IFEQ, skipStale);
                            super.visitInsn(Opcodes.DUP);
                            super.visitJumpInsn(Opcodes.IFNULL, skipStale);
                            int objLocal = newLocal(Type.getObjectType(owner));
                            super.visitInsn(Opcodes.DUP);
                            storeLocal(objLocal);
                            loadLocal(objLocal);
                            super.visitLdcInsn(hookOwner);
                            super.visitLdcInsn(name);
                            super.visitLdcInsn(descriptor);
                            super.visitInsn(ownerCanonical ? Opcodes.ICONST_1 : Opcodes.ICONST_0);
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
                                    "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;ZLjava/lang/Object;Ljava/lang/Object;Ljava/lang/String;I)V",
                                    false
                            );
                            super.visitLabel(skipStale);
                        }
                        loadLocal(tmpVal);
                    }
                }
            }
            if (opcode == Opcodes.PUTSTATIC) {
                maybeEmitStaticUndoBarrier(owner, name, descriptor);
            }
            super.visitFieldInsn(opcode, owner, name, descriptor);
        }

        private void pushStaticFieldTarget(String symbolicOwner, String hookOwner) {
            if ((classVersion & 0xFFFF) >= Opcodes.V1_5) {
                super.visitLdcInsn(Type.getObjectType(symbolicOwner));
            } else {
                super.visitLdcInsn(hookOwner);
            }
        }

        private void maybeEmitStaticUndoBarrier(String owner, String name, String descriptor) {
            if (!staticUndoLogEnabled) {
                return;
            }
            if (owner == null
                    || owner.startsWith("java/")
                    || owner.startsWith("javax/")
                    || owner.startsWith("org/jacoco/")
                    || RewindTypeFilter.isJdkCore(owner)
                    || isRewindInternal(owner)
                    || fieldMetaCache.shouldSkipStaticUndoField(loader, owner, name, descriptor)) {
                return;
            }
            FieldMetaCache.ClassFieldInfo declaringMeta =
                    fieldMetaCache.findDeclaringClassInfo(loader, owner, name, descriptor);
            String declaringOwner = (declaringMeta != null && declaringMeta.getInternalName() != null)
                    ? declaringMeta.getInternalName()
                    : owner;
            if (isClinit && declaringMeta != null && declaringOwner.equals(className)) {
                return;
            }
            if (declaringOwner.startsWith("java/")
                    || declaringOwner.startsWith("javax/")
                    || declaringOwner.startsWith("org/jacoco/")
                    || RewindTypeFilter.isJdkCore(declaringOwner)
                    || isRewindInternal(declaringOwner)) {
                return;
            }
            int fieldAccess = declaringMeta != null ? declaringMeta.fieldAccess(name, descriptor) : 0;
            boolean ownerIsEnum = declaringMeta != null && declaringMeta.isEnum();
            int slotId = dev.rewind.rt.RewindStaticUndoLog.registerStaticField(
                    declaringOwner, name, descriptor, fieldAccess, ownerIsEnum);
            if ((classVersion & 0xFFFF) >= Opcodes.V1_5) {
                super.visitLdcInsn(Type.getObjectType(owner));
            } else {
                if (isClinit && className != null) {
                    super.visitLdcInsn("clinit_foreign_write:"
                            + className.replace('/', '.') + "->"
                            + declaringOwner.replace('/', '.') + "." + name);
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            "dev/rewind/rt/RewindStaticUndoLog",
                            "requireRetire",
                            "(Ljava/lang/String;)V",
                            false
                    );
                }
                super.visitInsn(Opcodes.ACONST_NULL);
            }
            pushInt(slotId);
            super.visitMethodInsn(
                    Opcodes.INVOKESTATIC,
                    "dev/rewind/rt/RewindStaticUndoLog",
                    "onBeforePutStatic",
                    "(Ljava/lang/Class;I)V",
                    false
            );
        }

        private void emitMaybeStaleReadCall(Type fieldType, String descriptor) {
            String methodName;
            String methodDesc;
            boolean needCheckcast = false;
            switch (fieldType.getSort()) {
                case Type.BOOLEAN:
                    methodName = "maybeStaleReadBoolean";
                    methodDesc = "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;ZZLjava/lang/String;I)Z";
                    break;
                case Type.BYTE:
                    methodName = "maybeStaleReadByte";
                    methodDesc = "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;ZBLjava/lang/String;I)B";
                    break;
                case Type.CHAR:
                    methodName = "maybeStaleReadChar";
                    methodDesc = "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;ZCLjava/lang/String;I)C";
                    break;
                case Type.SHORT:
                    methodName = "maybeStaleReadShort";
                    methodDesc = "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;ZSLjava/lang/String;I)S";
                    break;
                case Type.INT:
                    methodName = "maybeStaleReadInt";
                    methodDesc = "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;ZILjava/lang/String;I)I";
                    break;
                case Type.LONG:
                    methodName = "maybeStaleReadLong";
                    methodDesc = "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;ZJLjava/lang/String;I)J";
                    break;
                case Type.FLOAT:
                    methodName = "maybeStaleReadFloat";
                    methodDesc = "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;ZFLjava/lang/String;I)F";
                    break;
                case Type.DOUBLE:
                    methodName = "maybeStaleReadDouble";
                    methodDesc = "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;ZDLjava/lang/String;I)D";
                    break;
                default:
                    methodName = "maybeStaleReadObject";
                    methodDesc = "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;ZLjava/lang/Object;Ljava/lang/String;I)Ljava/lang/Object;";
                    needCheckcast = !"Ljava/lang/Object;".equals(descriptor);
                    break;
            }
            super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, methodName, methodDesc, false);
            if (needCheckcast) {
                super.visitTypeInsn(Opcodes.CHECKCAST, fieldType.getInternalName());
            }
        }

        private void emitOnFieldAccess(
                String owner,
                String name,
                String descriptor,
                boolean ownerCanonical,
                boolean isWrite,
                boolean isVolatile
        ) {
            super.visitLdcInsn(owner);
            super.visitLdcInsn(name);
            super.visitLdcInsn(descriptor);
            super.visitInsn(ownerCanonical ? Opcodes.ICONST_1 : Opcodes.ICONST_0);
            super.visitInsn(isWrite ? Opcodes.ICONST_1 : Opcodes.ICONST_0);
            super.visitInsn(isVolatile ? Opcodes.ICONST_1 : Opcodes.ICONST_0);
            pushFileLine();
            super.visitMethodInsn(
                    Opcodes.INVOKESTATIC,
                    HOOKS,
                    "onFieldAccess",
                    "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;ZZZLjava/lang/String;I)V",
                    false
            );
        }

        @Override
        public void visitInsn(int opcode) {
            // A throwing release must never run the exceptional release as well.
            if (wrapSynchronized && opcode >= Opcodes.IRETURN && opcode <= Opcodes.RETURN) {
                normalReturn = opcode;
                mv.visitJumpInsn(Opcodes.GOTO, syncNormalExit);
                return;
            }
            if (!isClinit && opcode == Opcodes.MONITORENTER) {
                emitMonitorEnter();
                return;
            }
            if (!isClinit && opcode == Opcodes.MONITOREXIT) {
                emitMonitorExit();
                return;
            }
            if (!isClinit && opcode == Opcodes.LCMP) {
                if (methodAnalysis == null
                        || methodAnalysis.timeTaintedLcmpIndices.contains(Integer.valueOf(currentRealInsnOrdinal))) {
                    emitRewindLocSet();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "lcmp", "(JJ)I", false);
                    return;
                }
                super.visitInsn(opcode);
                return;
            }
            if (!isClinit && (!isInit || methodEntered) && !syncGranularity && !surgicalMode
                    && methodAnalysis != null
                    && methodAnalysis.sharedArrayInsnIndices.contains(Integer.valueOf(currentRealInsnOrdinal))) {
                if (opcode >= Opcodes.IALOAD && opcode <= Opcodes.SALOAD) {
                    super.visitInsn(Opcodes.DUP2);
                    String loc = dev.rewind.rt.RewindHooks.normalizeLoc(className, sourceFile, currentLine);
                    super.visitLdcInsn(loc);
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC, HOOKS, "beforeArrayRead", "(Ljava/lang/Object;ILjava/lang/String;)V", false);
                } else if (opcode >= Opcodes.IASTORE && opcode <= Opcodes.SASTORE) {
                    Type valType = arrayStoreValueType(opcode);
                    int tmpVal = newLocal(valType);
                    storeLocal(tmpVal);
                    super.visitInsn(Opcodes.DUP2);
                    String loc = dev.rewind.rt.RewindHooks.normalizeLoc(className, sourceFile, currentLine);
                    super.visitLdcInsn(loc);
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC, HOOKS, "beforeArrayWrite", "(Ljava/lang/Object;ILjava/lang/String;)V", false);
                    loadLocal(tmpVal);
                }
            }
            super.visitInsn(opcode);
        }

        private static Type arrayStoreValueType(int opcode) {
            switch (opcode) {
                case Opcodes.LASTORE:
                    return Type.LONG_TYPE;
                case Opcodes.FASTORE:
                    return Type.FLOAT_TYPE;
                case Opcodes.DASTORE:
                    return Type.DOUBLE_TYPE;
                case Opcodes.AASTORE:
                    return Type.getType(Object.class);
                case Opcodes.IASTORE:
                case Opcodes.BASTORE:
                case Opcodes.CASTORE:
                case Opcodes.SASTORE:
                default:
                    return Type.INT_TYPE;
            }
        }

        @Override
        public void visitTypeInsn(int opcode, String type) {
            if (opcode == Opcodes.NEW) {
                String rewritten = enclosing.substitution(type);
                if (rewritten != null) {
                    super.visitTypeInsn(opcode, rewritten);
                    return;
                }
            }
            super.visitTypeInsn(opcode, type);
        }

        @Override
        public void visitInvokeDynamicInsn(String name, String descriptor, Handle bsm, Object... bsmArgs) {
            String effectiveDesc = descriptor;
            Object[] effectiveArgs = bsmArgs;
            List<Handle> putStaticHandles = staticUndoLogEnabled
                    ? collectPutStaticHandlesFromIndy(bsm, bsmArgs)
                    : Collections.<Handle>emptyList();
            if (isSerializableLambda(bsm, bsmArgs)) {
                // A1:BC-02: the serialized form names the implementation handle and javac's $deserializeLambda$
                // matches it against the original, so the handle stays as compiled (the lambda body, a synthetic
                // method of this class, is still instrumented). Probe without emitting bridges, record the gap.
                enclosing.probeOnlyBridges = true;
                try {
                    for (Object arg : bsmArgs) {
                        if (arg instanceof Handle && rewriteLambdaHandle((Handle) arg, effectiveDesc, bsmArgs) != arg) {
                            Handle h = (Handle) arg;
                            dev.rewind.rt.RewindInstrumentationCoverage.record(
                                    className, dev.rewind.rt.RewindInstrumentationCoverage.KIND_DEGRADED,
                                    "serializable_lambda_not_rewritten: " + h.getOwner() + "." + h.getName()
                                            + h.getDesc(), enclosing.codeSource);
                            enclosing.degradedRecorded = true;
                        }
                    }
                } finally {
                    enclosing.probeOnlyBridges = false;
                }
                for (Handle h : putStaticHandles) {
                    emitStaticSetterHandleRetire(h);
                }
                super.visitInvokeDynamicInsn(name, descriptor, bsm, bsmArgs);
                return;
            }
            if (bsm != null && "java/lang/invoke/LambdaMetafactory".equals(bsm.getOwner()) && bsmArgs != null) {
                Object[] cloned = null;
                for (int i = 0; i < bsmArgs.length; i++) {
                    if (bsmArgs[i] instanceof Handle) {
                        Handle h = (Handle) bsmArgs[i];
                        Handle rewritten = rewriteLambdaHandle(h, effectiveDesc, bsmArgs);
                        if (rewritten != h) {
                            if ((h.getTag() == Opcodes.H_INVOKEINTERFACE || h.getTag() == Opcodes.H_INVOKEVIRTUAL)
                                    && rewritten.getTag() == Opcodes.H_INVOKESTATIC) {
                                Type[] invArgs = Type.getArgumentTypes(effectiveDesc);
                                Type[] hookArgs = Type.getArgumentTypes(rewritten.getDesc());
                                if (invArgs.length >= 1 && hookArgs.length >= 1
                                        && ((invArgs[0].getSort() == Type.OBJECT && hookArgs[0].getSort() == Type.OBJECT)
                                                || (invArgs[0].getSort() == Type.ARRAY
                                                        && hookArgs[0].getSort() == Type.OBJECT
                                                        && "java/lang/Object".equals(hookArgs[0].getInternalName())))
                                        && !invArgs[0].equals(hookArgs[0])) {
                                    invArgs[0] = hookArgs[0];
                                    effectiveDesc = Type.getMethodDescriptor(
                                            Type.getReturnType(effectiveDesc), invArgs);
                                }
                            }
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
            for (Handle h : putStaticHandles) {
                emitStaticSetterHandleRetire(h);
            }
            super.visitInvokeDynamicInsn(name, effectiveDesc, bsm, effectiveArgs);
        }

        /** {@code LambdaMetafactory.altMetafactory} call site with {@code FLAG_SERIALIZABLE} set. */
        static boolean isSerializableLambda(Handle bsm, Object[] bsmArgs) {
            return bsm != null
                    && "java/lang/invoke/LambdaMetafactory".equals(bsm.getOwner())
                    && "altMetafactory".equals(bsm.getName())
                    && bsmArgs != null && bsmArgs.length > 3
                    && bsmArgs[3] instanceof Integer
                    && (((Integer) bsmArgs[3]).intValue() & java.lang.invoke.LambdaMetafactory.FLAG_SERIALIZABLE) != 0;
        }

        private static String javaTimeNowHook(String owner, String name, String desc) {
            if (!"now".equals(name)) {
                return null;
            }
            if ("java/time/Instant".equals(owner)
                    && ("()Ljava/time/Instant;".equals(desc)
                    || "(Ljava/time/Clock;)Ljava/time/Instant;".equals(desc))) {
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
                return name;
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
            if ("generateSeed".equals(name) && "(I)[B".equals(descriptor)) {
                return "secureRandomGenerateSeed";
            }
            if ("nextInt".equals(name) && "()I".equals(descriptor)) {
                return "secureRandomNextInt";
            }
            if ("nextInt".equals(name) && "(I)I".equals(descriptor)) {
                return "secureRandomNextIntBound";
            }
            if ("nextLong".equals(name) && "()J".equals(descriptor)) {
                return "secureRandomNextLong";
            }
            if ("nextDouble".equals(name) && "()D".equals(descriptor)) {
                return "secureRandomNextDouble";
            }
            if ("nextBoolean".equals(name) && "()Z".equals(descriptor)) {
                return "secureRandomNextBoolean";
            }
            if ("nextFloat".equals(name) && "()F".equals(descriptor)) {
                return "secureRandomNextFloat";
            }
            if ("nextGaussian".equals(name) && "()D".equals(descriptor)) {
                return "secureRandomNextGaussian";
            }
            return null;
        }

        private static String threadLocalRandomHook(String name, String descriptor) {
            if ("nextInt".equals(name)
                    && ("()I".equals(descriptor) || "(I)I".equals(descriptor) || "(II)I".equals(descriptor))) {
                return "tlrNextInt";
            }
            if ("nextLong".equals(name)
                    && ("()J".equals(descriptor) || "(J)J".equals(descriptor) || "(JJ)J".equals(descriptor))) {
                return "tlrNextLong";
            }
            if ("nextDouble".equals(name)
                    && ("()D".equals(descriptor) || "(D)D".equals(descriptor) || "(DD)D".equals(descriptor))) {
                return "tlrNextDouble";
            }
            if ("nextFloat".equals(name) && "()F".equals(descriptor)) {
                return "tlrNextFloat";
            }
            if ("nextGaussian".equals(name) && "()D".equals(descriptor)) {
                return "tlrNextGaussian";
            }
            if ("nextBoolean".equals(name) && "()Z".equals(descriptor)) {
                return "tlrNextBoolean";
            }
            if ("nextBytes".equals(name) && "([B)V".equals(descriptor)) {
                return "tlrNextBytes";
            }
            if ("ints".equals(name)
                    && ("()Ljava/util/stream/IntStream;".equals(descriptor)
                    || "(J)Ljava/util/stream/IntStream;".equals(descriptor)
                    || "(II)Ljava/util/stream/IntStream;".equals(descriptor)
                    || "(JII)Ljava/util/stream/IntStream;".equals(descriptor))) {
                return "tlrInts";
            }
            if ("longs".equals(name)
                    && ("()Ljava/util/stream/LongStream;".equals(descriptor)
                    || "(J)Ljava/util/stream/LongStream;".equals(descriptor)
                    || "(JJ)Ljava/util/stream/LongStream;".equals(descriptor)
                    || "(JJJ)Ljava/util/stream/LongStream;".equals(descriptor))) {
                return "tlrLongs";
            }
            if ("doubles".equals(name)
                    && ("()Ljava/util/stream/DoubleStream;".equals(descriptor)
                    || "(J)Ljava/util/stream/DoubleStream;".equals(descriptor)
                    || "(DD)Ljava/util/stream/DoubleStream;".equals(descriptor)
                    || "(JDD)Ljava/util/stream/DoubleStream;".equals(descriptor))) {
                return "tlrDoubles";
            }
            return null;
        }

        private static String randomHook(String name, String descriptor) {
            if ("nextInt".equals(name)
                    && ("()I".equals(descriptor) || "(I)I".equals(descriptor) || "(II)I".equals(descriptor))) {
                return "randomNextInt";
            }
            if ("nextLong".equals(name)
                    && ("()J".equals(descriptor) || "(J)J".equals(descriptor) || "(JJ)J".equals(descriptor))) {
                return "randomNextLong";
            }
            if ("nextDouble".equals(name)
                    && ("()D".equals(descriptor) || "(D)D".equals(descriptor) || "(DD)D".equals(descriptor))) {
                return "randomNextDouble";
            }
            if ("nextFloat".equals(name) && "()F".equals(descriptor)) {
                return "randomNextFloat";
            }
            if ("nextGaussian".equals(name) && "()D".equals(descriptor)) {
                return "randomNextGaussian";
            }
            if ("nextBoolean".equals(name) && "()Z".equals(descriptor)) {
                return "randomNextBoolean";
            }
            if ("nextBytes".equals(name) && "([B)V".equals(descriptor)) {
                return "randomNextBytes";
            }
            if ("ints".equals(name)
                    && ("()Ljava/util/stream/IntStream;".equals(descriptor)
                    || "(J)Ljava/util/stream/IntStream;".equals(descriptor)
                    || "(II)Ljava/util/stream/IntStream;".equals(descriptor)
                    || "(JII)Ljava/util/stream/IntStream;".equals(descriptor))) {
                return "randomInts";
            }
            if ("longs".equals(name)
                    && ("()Ljava/util/stream/LongStream;".equals(descriptor)
                    || "(J)Ljava/util/stream/LongStream;".equals(descriptor)
                    || "(JJ)Ljava/util/stream/LongStream;".equals(descriptor)
                    || "(JJJ)Ljava/util/stream/LongStream;".equals(descriptor))) {
                return "randomLongs";
            }
            if ("doubles".equals(name)
                    && ("()Ljava/util/stream/DoubleStream;".equals(descriptor)
                    || "(J)Ljava/util/stream/DoubleStream;".equals(descriptor)
                    || "(DD)Ljava/util/stream/DoubleStream;".equals(descriptor)
                    || "(JDD)Ljava/util/stream/DoubleStream;".equals(descriptor))) {
                return "randomDoubles";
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

        private boolean shouldRewriteThreadCall(int opcode, String owner, String name, String descriptor) {
            if (!shouldRewriteThreadVirtualCall(owner, name, descriptor)) {
                return false;
            }
            if (opcode == Opcodes.INVOKESPECIAL) {
                return fieldMetaCache.resolvesToThreadVirtualMethod(loader, owner, name, descriptor);
            }
            return true;
        }

        private void emitThreadSuperHook(
                int opcode,
                String owner,
                String name,
                String descriptor,
                boolean isInterface,
                String hookName,
                String hookDescriptor
        ) {
            if (enclosing.isDirectRewindThreadSubclass) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, hookName, hookDescriptor, false);
                return;
            }
            if (enclosing.computeMaxsMode) {
                throw new RequiresComputeFramesException();
            }
            super.visitInsn(Opcodes.DUP);
            super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "hasRawOrManagedThreadSuper", "(Ljava/lang/Thread;)Z", false);
            Label lblFallback = new Label();
            Label lblEnd = new Label();
            super.visitJumpInsn(Opcodes.IFEQ, lblFallback);
            super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, hookName, hookDescriptor, false);
            super.visitJumpInsn(Opcodes.GOTO, lblEnd);
            super.visitLabel(lblFallback);
            super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
            super.visitLabel(lblEnd);
        }

        private boolean shouldRewriteThreadVirtualCall(String owner, String name, String descriptor) {
            if ("java/lang/Thread".equals(owner) || REWIND_THREAD.equals(owner)) {
                return true;
            }
            if (!fieldMetaCache.isThreadClass(loader, owner)) {
                return false;
            }
            if ("threadId".equals(name) && "()J".equals(descriptor)) {
                return dev.rewind.rt.RewindHooks.hasThreadThreadId()
                        && fieldMetaCache.resolvesToThreadVirtualMethod(loader, owner, name, descriptor);
            }
            if ("isVirtual".equals(name) && "()Z".equals(descriptor)) {
                return dev.rewind.rt.RewindHooks.hasThreadIsVirtual()
                        && fieldMetaCache.resolvesToThreadVirtualMethod(loader, owner, name, descriptor);
            }
            return true;
        }

        private Handle rewriteLambdaHandle(Handle h, String indyDesc, Object[] bsmArgs) {
            int tag = h.getTag();
            String owner = h.getOwner();
            String name = h.getName();
            String desc = h.getDesc();
            if (tag == Opcodes.H_INVOKESTATIC) {
                if ("java/util/concurrent/locks/LockSupport".equals(owner)) {
                    if ("getBlocker".equals(name) && "(Ljava/lang/Thread;)Ljava/lang/Object;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "lockSupportGetBlocker", desc, false);
                    }
                    switch (name + desc) {
                        case "unpark(Ljava/lang/Thread;)V":
                        case "park()V": case "park(Ljava/lang/Object;)V":
                        case "parkNanos(J)V": case "parkNanos(Ljava/lang/Object;J)V":
                        case "parkUntil(J)V": case "parkUntil(Ljava/lang/Object;J)V":
                            return enclosing.locationBridge(name, desc, currentLine);
                    }
                }
                if (isThreadStaticHookMethod(name, desc)
                        && fieldMetaCache.resolvesToThreadStaticMethod(loader, owner, name, desc)) {
                    if ("sleep".equals(name) && ("(J)V".equals(desc) || "(JI)V".equals(desc))) {
                        return enclosing.locationBridge("threadSleep", desc, currentLine);
                    }
                    if ("sleep".equals(name) && "(Ljava/time/Duration;)V".equals(desc)) {
                        return enclosing.locationBridge(DURATION_HOOKS, "threadSleep", desc, currentLine);
                    }
                    if ("yield".equals(name) && "()V".equals(desc)) {
                        return enclosing.locationBridge("threadYield", desc, currentLine);
                    }
                }
            } else if (tag == Opcodes.H_INVOKEVIRTUAL) {
                if ("java/util/concurrent/TimeUnit".equals(owner)) {
                    if ("sleep".equals(name) && "(J)V".equals(desc)) {
                        return enclosing.locationBridge("timeUnitSleep",
                                "(Ljava/util/concurrent/TimeUnit;J)V", currentLine);
                    }
                    if ("timedJoin".equals(name) && "(Ljava/lang/Thread;J)V".equals(desc)) {
                        return enclosing.locationBridge("timeUnitTimedJoin",
                                "(Ljava/util/concurrent/TimeUnit;Ljava/lang/Thread;J)V", currentLine);
                    }
                    if ("timedWait".equals(name) && "(Ljava/lang/Object;J)V".equals(desc)) {
                        return enclosing.locationBridge("timeUnitTimedWait",
                                "(Ljava/util/concurrent/TimeUnit;Ljava/lang/Object;J)V", currentLine);
                    }
                }
                if ("java/lang/Object".equals(owner)) {
                    if ("()V".equals(desc) && ("notify".equals(name) || "notifyAll".equals(name))) {
                        return enclosing.locationBridge("notify".equals(name) ? "objectNotify" : "objectNotifyAll",
                                "(Ljava/lang/Object;)V", currentLine);
                    }
                    if ("wait".equals(name) && ("()V".equals(desc) || "(J)V".equals(desc) || "(JI)V".equals(desc))) {
                        return enclosing.locationBridge("objectWait", "(Ljava/lang/Object;" + desc.substring(1), currentLine);
                    }
                }
                if (fieldMetaCache.isThreadClass(loader, owner)) {
                    if ("interrupt".equals(name) && "()V".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "threadInterrupt", "(Ljava/lang/Thread;)V", false);
                    }
                    if ("join".equals(name) && ("()V".equals(desc) || "(J)V".equals(desc) || "(JI)V".equals(desc))) {
                        return enclosing.locationBridge("threadJoin", "(Ljava/lang/Thread;" + desc.substring(1), currentLine);
                    }
                    if ("join".equals(name) && "(Ljava/time/Duration;)Z".equals(desc)) {
                        return enclosing.hookReturnBridge(
                                DURATION_HOOKS,
                                "threadJoin",
                                "(Ljava/lang/Thread;Ljava/time/Duration;)Z",
                                "(Ljava/lang/Thread;Ljava/time/Duration;Ljava/lang/String;I)Z",
                                currentLine);
                    }
                }
                if ("isInterrupted".equals(name) && "()Z".equals(desc)
                        && fieldMetaCache.isThreadClass(loader, owner)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "threadIsInterrupted", "(Ljava/lang/Thread;)Z", false);
                }
                if ("java/time/Clock".equals(owner)) {
                    if ("instant".equals(name) && "()Ljava/time/Instant;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "clockInstant", "(Ljava/time/Clock;)Ljava/time/Instant;", false);
                    }
                    if ("millis".equals(name) && "()J".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "clockMillis", "(Ljava/time/Clock;)J", false);
                    }
                }
                if ("add".equals(name) && "(Ljava/lang/Object;)Z".equals(desc)
                        && CONCRETE_UNSAFE_COLLECTION_OWNERS.contains(owner)) {
                    return enclosing.hookReturnBridge(
                            "unsafeCollectionAdd",
                            "(L" + owner + ";Ljava/lang/Object;)Z",
                            "(Ljava/util/Collection;Ljava/lang/Object;Ljava/lang/String;I)Z",
                            currentLine);
                }
                if ("merge".equals(name)
                        && "(Ljava/lang/Object;Ljava/lang/Object;Ljava/util/function/BiFunction;)Ljava/lang/Object;".equals(desc)
                        && CONCRETE_UNSAFE_MAP_OWNERS.contains(owner)) {
                    return enclosing.hookReturnBridge(
                            "unsafeMapMerge",
                            "(L" + owner + ";Ljava/lang/Object;Ljava/lang/Object;Ljava/util/function/BiFunction;)Ljava/lang/Object;",
                            "(Ljava/util/Map;Ljava/lang/Object;Ljava/lang/Object;Ljava/util/function/BiFunction;Ljava/lang/String;I)Ljava/lang/Object;",
                            currentLine);
                }
                if ("java/lang/StringBuilder".equals(owner) && "append".equals(name)) {
                    if ("(Ljava/lang/String;)Ljava/lang/StringBuilder;".equals(desc)
                            || "(Ljava/lang/CharSequence;)Ljava/lang/StringBuilder;".equals(desc)) {
                        return enclosing.hookReturnBridge(
                                "unsafeStringBuilderAppend",
                                "(Ljava/lang/StringBuilder;" + desc.substring(1),
                                "(Ljava/lang/StringBuilder;Ljava/lang/CharSequence;Ljava/lang/String;I)Ljava/lang/StringBuilder;",
                                currentLine);
                    }
                    if ("(C)Ljava/lang/StringBuilder;".equals(desc)) {
                        return enclosing.hookReturnBridge(
                                "unsafeStringBuilderAppend",
                                "(Ljava/lang/StringBuilder;C)Ljava/lang/StringBuilder;",
                                "(Ljava/lang/StringBuilder;CLjava/lang/String;I)Ljava/lang/StringBuilder;",
                                currentLine);
                    }
                    if ("(Ljava/lang/Object;)Ljava/lang/StringBuilder;".equals(desc)) {
                        return enclosing.hookReturnBridge(
                                "unsafeStringBuilderAppend",
                                "(Ljava/lang/StringBuilder;Ljava/lang/Object;)Ljava/lang/StringBuilder;",
                                "(Ljava/lang/StringBuilder;Ljava/lang/Object;Ljava/lang/String;I)Ljava/lang/StringBuilder;",
                                currentLine);
                    }
                }
                if ("java/lang/reflect/Field".equals(owner) && isFieldReflectiveSetMethod(name, desc)) {
                    return enclosing.reflectiveFieldSetBridge(name, desc, currentLine);
                }
                if ("java/lang/reflect/Method".equals(owner)
                        && "invoke".equals(name)
                        && "(Ljava/lang/Object;[Ljava/lang/Object;)Ljava/lang/Object;".equals(desc)) {
                    return enclosing.reflectiveMethodInvokeBridge(currentLine);
                }
                if (isByteBufferAliasCall(owner, name, desc)) {
                    return enclosing.byteBufferAliasBridge(owner, name, desc);
                }
                if ("java/lang/invoke/MethodHandles$Lookup".equals(owner)) {
                    if ("findStaticSetter".equals(name)
                            && "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/MethodHandle;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "lookupFindStaticSetter",
                                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/MethodHandle;",
                                false);
                    }
                    if ("unreflectSetter".equals(name)
                            && "(Ljava/lang/reflect/Field;)Ljava/lang/invoke/MethodHandle;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "lookupUnreflectSetter",
                                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/reflect/Field;)Ljava/lang/invoke/MethodHandle;",
                                false);
                    }
                    if ("findVirtual".equals(name)
                            && "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/MethodHandle;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "lookupFindVirtual",
                                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/Class;Ljava/lang/String;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/MethodHandle;",
                                false);
                    }
                    if ("findStatic".equals(name)
                            && "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/MethodHandle;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "lookupFindStatic",
                                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/Class;Ljava/lang/String;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/MethodHandle;",
                                false);
                    }
                    if ("bind".equals(name)
                            && "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/MethodHandle;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "lookupBind",
                                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/Object;Ljava/lang/String;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/MethodHandle;",
                                false);
                    }
                    if ("unreflect".equals(name)
                            && "(Ljava/lang/reflect/Method;)Ljava/lang/invoke/MethodHandle;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "lookupUnreflect",
                                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/reflect/Method;)Ljava/lang/invoke/MethodHandle;",
                                false);
                    }
                    if ("revealDirect".equals(name)
                            && "(Ljava/lang/invoke/MethodHandle;)Ljava/lang/invoke/MethodHandleInfo;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "lookupRevealDirect",
                                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/invoke/MethodHandle;)Ljava/lang/invoke/MethodHandleInfo;",
                                false);
                    }
                    if ("findVarHandle".equals(name)
                            && "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/VarHandle;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, JAVA9_HOOKS, "lookupFindVarHandle",
                                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/VarHandle;",
                                false);
                    }
                    if ("findStaticVarHandle".equals(name)
                            && "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/VarHandle;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, JAVA9_HOOKS, "lookupFindStaticVarHandle",
                                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/VarHandle;",
                                false);
                    }
                    if ("unreflectVarHandle".equals(name)
                            && "(Ljava/lang/reflect/Field;)Ljava/lang/invoke/VarHandle;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, JAVA9_HOOKS, "lookupUnreflectVarHandle",
                                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/reflect/Field;)Ljava/lang/invoke/VarHandle;",
                                false);
                    }
                }
                if (VARHANDLE_OWNER.equals(owner)) {
                    if ("toMethodHandle".equals(name)
                            && "(Ljava/lang/invoke/VarHandle$AccessMode;)Ljava/lang/invoke/MethodHandle;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, JAVA9_HOOKS, "varHandleToMethodHandle",
                                "(Ljava/lang/invoke/VarHandle;Ljava/lang/invoke/VarHandle$AccessMode;)Ljava/lang/invoke/MethodHandle;",
                                false);
                    }
                    if ("withInvokeExactBehavior".equals(name) && "()Ljava/lang/invoke/VarHandle;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, JAVA9_HOOKS, "varHandleWithInvokeExactBehavior",
                                "(Ljava/lang/invoke/VarHandle;)Ljava/lang/invoke/VarHandle;",
                                false);
                    }
                    if ("withInvokeBehavior".equals(name) && "()Ljava/lang/invoke/VarHandle;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, JAVA9_HOOKS, "varHandleWithInvokeBehavior",
                                "(Ljava/lang/invoke/VarHandle;)Ljava/lang/invoke/VarHandle;",
                                false);
                    }
                }
            } else if (tag == Opcodes.H_INVOKEINTERFACE) {
                if ("add".equals(name) && "(Ljava/lang/Object;)Z".equals(desc)
                        && ("java/util/List".equals(owner)
                        || "java/util/Collection".equals(owner)
                        || "java/util/Set".equals(owner)
                        || "java/util/Queue".equals(owner)
                        || "java/util/Deque".equals(owner))) {
                    return enclosing.collectionAddDispatchBridge(owner, currentLine);
                }
            }
            // A skipped owner (replacement lacks a constructor this class uses) keeps every handle as well.
            if (tag == Opcodes.H_NEWINVOKESPECIAL && "<init>".equals(name)
                    && !enclosing.skippedSubstitutions.contains(owner)) {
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
                    return new Handle(Opcodes.H_INVOKESTATIC, JAVA9_HOOKS, "newSubmissionPublisher",
                            "()Ljava/util/concurrent/SubmissionPublisher;", false);
                }
                String mappedCtor = TYPE_REWRITES.get(owner);
                if (mappedCtor != null && !"java/util/concurrent/CompletableFuture".equals(owner)) {
                    return new Handle(Opcodes.H_NEWINVOKESPECIAL, mappedCtor, "<init>", desc, false);
                }
            }
            if (tag == Opcodes.H_INVOKESTATIC) {
                if (isThreadStaticHookMethod(name, desc)
                        && fieldMetaCache.resolvesToThreadStaticMethod(loader, owner, name, desc)) {
                    if ("interrupted".equals(name) && "()Z".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "threadInterrupted", "()Z", false);
                    }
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
                if ("java/lang/invoke/MethodHandles".equals(owner)) {
                    if (("varHandleInvoker".equals(name) || "varHandleExactInvoker".equals(name))
                            && "(Ljava/lang/invoke/VarHandle$AccessMode;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/MethodHandle;"
                            .equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, JAVA9_HOOKS, name, desc, false);
                    }
                    if ("arrayElementVarHandle".equals(name)
                            && "(Ljava/lang/Class;)Ljava/lang/invoke/VarHandle;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, JAVA9_HOOKS, name, desc, false);
                    }
                    if (("byteArrayViewVarHandle".equals(name) || "byteBufferViewVarHandle".equals(name))
                            && "(Ljava/lang/Class;Ljava/nio/ByteOrder;)Ljava/lang/invoke/VarHandle;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, JAVA9_HOOKS, name, desc, false);
                    }
                }
                if ("java/lang/invoke/LambdaMetafactory".equals(owner)) {
                    if ("metafactory".equals(name)
                            && "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/CallSite;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "lambdaMetafactory", desc, false);
                    }
                    if ("altMetafactory".equals(name)
                            && "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;[Ljava/lang/Object;)Ljava/lang/invoke/CallSite;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "lambdaAltMetafactory", desc, false);
                    }
                }
                if ("java/lang/Boolean".equals(owner) && "getBoolean".equals(name)
                        && "(Ljava/lang/String;)Z".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "booleanGetBoolean", desc, false);
                }
                if ("java/lang/Integer".equals(owner) && "getInteger".equals(name)
                        && ("(Ljava/lang/String;)Ljava/lang/Integer;".equals(desc)
                        || "(Ljava/lang/String;I)Ljava/lang/Integer;".equals(desc)
                        || "(Ljava/lang/String;Ljava/lang/Integer;)Ljava/lang/Integer;".equals(desc))) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "integerGetInteger", desc, false);
                }
                if ("java/lang/Long".equals(owner) && "getLong".equals(name)
                        && ("(Ljava/lang/String;)Ljava/lang/Long;".equals(desc)
                        || "(Ljava/lang/String;J)Ljava/lang/Long;".equals(desc)
                        || "(Ljava/lang/String;Ljava/lang/Long;)Ljava/lang/Long;".equals(desc))) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "longGetLong", desc, false);
                }
                if ("java/nio/charset/Charset".equals(owner) && "defaultCharset".equals(name)
                        && "()Ljava/nio/charset/Charset;".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "charsetDefaultCharset", desc, false);
                }
                if ("java/net/Authenticator".equals(owner) && "setDefault".equals(name)
                        && "(Ljava/net/Authenticator;)V".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "authenticatorSetDefault", desc, false);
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
                if ("java/util/concurrent/ThreadLocalRandom".equals(owner)
                        && "current".equals(name)
                        && "()Ljava/util/concurrent/ThreadLocalRandom;".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "threadLocalRandom", desc, false);
                }
                if ("java/util/UUID".equals(owner) && "randomUUID".equals(name) && "()Ljava/util/UUID;".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, RANDOM_HOOKS, "randomUUID", "()Ljava/util/UUID;", false);
                }
                if (fieldMetaCache.isSecureRandomClass(loader, owner)
                        && "getSeed".equals(name) && "(I)[B".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, RANDOM_HOOKS, "secureRandomGetSeed", "(I)[B", false);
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
                    if ("completedFuture".equals(name)
                            && "(Ljava/lang/Object;)Ljava/util/concurrent/CompletableFuture;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "cfCompletedFuture", desc, false);
                    }
                }
                if ("java/lang/ref/Cleaner".equals(owner)
                        && "create".equals(name)
                        && ("()Ljava/lang/ref/Cleaner;".equals(desc)
                        || "(Ljava/util/concurrent/ThreadFactory;)Ljava/lang/ref/Cleaner;".equals(desc))) {
                    return new Handle(Opcodes.H_INVOKESTATIC, JAVA9_HOOKS, "cleanerCreate", desc, false);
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
                if ("isAlive".equals(name) && "()Z".equals(desc)
                        && shouldRewriteThreadVirtualCall(owner, name, desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "threadIsAlive", "(Ljava/lang/Thread;)Z", false);
                }
                if ("isVirtual".equals(name) && "()Z".equals(desc)
                        && shouldRewriteThreadVirtualCall(owner, name, desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "threadIsVirtual", "(Ljava/lang/Thread;)Z", false);
                }
                if ("getState".equals(name) && "()Ljava/lang/Thread$State;".equals(desc)
                        && shouldRewriteThreadVirtualCall(owner, name, desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "threadGetState", "(Ljava/lang/Thread;)Ljava/lang/Thread$State;", false);
                }
                if (("getId".equals(name) || "threadId".equals(name)) && "()J".equals(desc)
                        && shouldRewriteThreadVirtualCall(owner, name, desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS,
                            "threadId".equals(name) ? "threadThreadId" : "threadGetId", "(Ljava/lang/Thread;)J", false);
                }
                if ("hashCode".equals(name) && "()I".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "receiverHashCode", "(Ljava/lang/Object;)I", false);
                }
                if (fieldMetaCache.isSecureRandomClass(loader, owner)) {
                    String srHook = secureRandomHook(name, desc);
                    if (srHook != null) {
                        return new Handle(Opcodes.H_INVOKESTATIC, RANDOM_HOOKS, srHook,
                                "(Ljava/security/SecureRandom;" + desc.substring(1), false);
                    }
                }
                String effectiveTlrOwner = owner;
                if ("java/util/Random".equals(owner)) {
                    String resolvedOwner = resolveMethodRefReceiverOwner(desc, indyDesc, bsmArgs);
                    if ("java/util/concurrent/ThreadLocalRandom".equals(resolvedOwner)) {
                        effectiveTlrOwner = resolvedOwner;
                    }
                }
                if ("java/util/concurrent/ThreadLocalRandom".equals(effectiveTlrOwner)) {
                    String tlrHook = threadLocalRandomHook(name, desc);
                    if (tlrHook != null) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, tlrHook,
                                "(Ljava/util/concurrent/ThreadLocalRandom;" + desc.substring(1), false);
                    }
                }
                if ("java/util/Random".equals(effectiveTlrOwner)) {
                    String randHook = randomHook(name, desc);
                    if (randHook != null) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, randHook,
                                "(Ljava/util/Random;" + desc.substring(1), false);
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
                if ((FUTURE_CONCRETE_OWNERS.contains(owner) || isFutureSubtypeOwner(owner))
                        && "get".equals(name)) {
                    if ("()Ljava/lang/Object;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "futureGet",
                                "(Ljava/util/concurrent/Future;)Ljava/lang/Object;", false);
                    }
                    if ("(JLjava/util/concurrent/TimeUnit;)Ljava/lang/Object;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "futureGet",
                                "(Ljava/util/concurrent/Future;JLjava/util/concurrent/TimeUnit;)Ljava/lang/Object;", false);
                    }
                }
                if (ATOMIC_METHODS.contains(name)) {
                    String effectiveOwner = owner;
                    if ("java/lang/Number".equals(owner)) {
                        String resolvedOwner = resolveMethodRefReceiverOwner(desc, indyDesc, bsmArgs);
                        if (resolvedOwner != null) {
                            effectiveOwner = resolvedOwner;
                        }
                    }
                    String atomicFamily = resolveAtomicFamily(effectiveOwner);
                    if (isAtomicApiMethod(atomicFamily, name, desc)) {
                        return enclosing.atomicBridge(effectiveOwner, atomicFamily, name, desc, currentLine);
                    }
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
                if (isSemaphoreQueryOwner(owner)) {
                    if ("hasQueuedThreads".equals(name) && "()Z".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "semaphoreHasQueuedThreads",
                                "(Ljava/util/concurrent/Semaphore;)Z", false);
                    }
                    if ("getQueueLength".equals(name) && "()I".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "semaphoreGetQueueLength",
                                "(Ljava/util/concurrent/Semaphore;)I", false);
                    }
                }
                if ("java/io/File".equals(owner)) {
                    String fileHook = fileInstanceHook(name, desc);
                    if (fileHook != null) {
                        String hookDesc = "(Ljava/io/File;" + desc.substring(1);
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, fileHook, hookDesc, false);
                    }
                }
                if ("java/net/Socket".equals(owner) || REWIND_SOCKET.equals(owner)) {
                    if ("bind".equals(name) && "(Ljava/net/SocketAddress;)V".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "socketBind",
                                "(Ljava/net/Socket;Ljava/net/SocketAddress;)V", false);
                    }
                    if ("getInputStream".equals(name) && "()Ljava/io/InputStream;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "socketGetInputStream",
                                "(Ljava/net/Socket;)Ljava/io/InputStream;", false);
                    }
                    if ("getOutputStream".equals(name) && "()Ljava/io/OutputStream;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "socketGetOutputStream",
                                "(Ljava/net/Socket;)Ljava/io/OutputStream;", false);
                    }
                    String socketLifecycleHook = socketLifecycleHook(name, desc);
                    if (socketLifecycleHook != null) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, socketLifecycleHook,
                                "(Ljava/net/Socket;)V", false);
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
                    if ("write".equals(name) && "(Ljava/nio/ByteBuffer;)I".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "socketChannelWrite",
                                "(Ljava/nio/channels/SocketChannel;Ljava/nio/ByteBuffer;)I", false);
                    }
                    if ("finishConnect".equals(name) && "()Z".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "socketChannelFinishConnect",
                                "(Ljava/nio/channels/SocketChannel;)Z", false);
                    }
                    if ("shutdownOutput".equals(name) && "()Ljava/nio/channels/SocketChannel;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "socketChannelShutdownOutput",
                                "(Ljava/nio/channels/SocketChannel;)Ljava/nio/channels/SocketChannel;", false);
                    }
                    if ("shutdownInput".equals(name) && "()Ljava/nio/channels/SocketChannel;".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "socketChannelShutdownInput",
                                "(Ljava/nio/channels/SocketChannel;)Ljava/nio/channels/SocketChannel;", false);
                    }
                    if ("close".equals(name) && "()V".equals(desc)) {
                        return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "channelClose",
                                "(Ljava/nio/channels/Channel;)V", false);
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
            if (tag == Opcodes.H_INVOKEINTERFACE
                    && (FUTURE_INTERFACE_OWNERS.contains(owner) || isFutureSubtypeOwner(owner))
                    && "get".equals(name)) {
                if ("()Ljava/lang/Object;".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "futureGet",
                            "(Ljava/util/concurrent/Future;)Ljava/lang/Object;", false);
                }
                if ("(JLjava/util/concurrent/TimeUnit;)Ljava/lang/Object;".equals(desc)) {
                    return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "futureGet",
                            "(Ljava/util/concurrent/Future;JLjava/util/concurrent/TimeUnit;)Ljava/lang/Object;", false);
                }
            }
            if (tag == Opcodes.H_INVOKEINTERFACE && "hashCode".equals(name) && "()I".equals(desc)) {
                return new Handle(Opcodes.H_INVOKESTATIC, HOOKS, "receiverHashCode", "(Ljava/lang/Object;)I", false);
            }
            return h;
        }

        private static String resolveMethodRefReceiverOwner(
                String desc,
                String indyDesc,
                Object[] bsmArgs
        ) {
            Type[] implArgs = Type.getArgumentTypes(desc);
            Type[] indyArgs = indyDesc != null ? Type.getArgumentTypes(indyDesc) : new Type[0];
            if (indyArgs.length == implArgs.length + 1 && indyArgs[0].getSort() == Type.OBJECT) {
                return indyArgs[0].getInternalName();
            }
            if (indyArgs.length == 0 && bsmArgs != null && bsmArgs.length >= 3 && bsmArgs[2] instanceof Type) {
                Type instType = (Type) bsmArgs[2];
                if (instType.getSort() == Type.METHOD) {
                    Type[] instArgs = instType.getArgumentTypes();
                    if (instArgs.length == implArgs.length + 1 && instArgs[0].getSort() == Type.OBJECT) {
                        return instArgs[0].getInternalName();
                    }
                }
            }
            return null;
        }

        private boolean isStaticSetterSkippedOwner(String owner, String name, String descriptor) {
            return owner == null
                    || owner.isEmpty()
                    || owner.startsWith("java/")
                    || owner.startsWith("javax/")
                    || owner.startsWith("org/jacoco/")
                    || RewindTypeFilter.isJdkCore(owner)
                    || isRewindInternal(owner)
                    || fieldMetaCache.shouldSkipStaticUndoField(loader, owner, name, descriptor);
        }

        private List<Handle> collectPutStaticHandlesFromIndy(Handle bsm, Object[] bsmArgs) {
            List<Handle> out = new ArrayList<>();
            Set<String> seen = new HashSet<>();
            collectPutStaticHandles(bsm, out, seen);
            if (bsmArgs != null) {
                for (Object arg : bsmArgs) {
                    collectPutStaticHandles(arg, out, seen);
                }
            }
            return out;
        }

        private void collectPutStaticHandles(Object cst, List<Handle> out, Set<String> seen) {
            if (cst instanceof Handle) {
                Handle h = (Handle) cst;
                if (h.getTag() == Opcodes.H_PUTSTATIC
                        && !isStaticSetterSkippedOwner(h.getOwner(), h.getName(), h.getDesc())) {
                    String key = h.getOwner() + "\u0000" + h.getName() + "\u0000" + h.getDesc();
                    if (seen.add(key)) {
                        out.add(h);
                    }
                }
                return;
            }
            if (cst instanceof org.objectweb.asm.ConstantDynamic) {
                org.objectweb.asm.ConstantDynamic condy = (org.objectweb.asm.ConstantDynamic) cst;
                collectPutStaticHandles(condy.getBootstrapMethod(), out, seen);
                int count = condy.getBootstrapMethodArgumentCount();
                for (int i = 0; i < count; i++) {
                    collectPutStaticHandles(condy.getBootstrapMethodArgument(i), out, seen);
                }
            }
        }

        private void emitStaticSetterHandleRetire(Handle h) {
            if ((classVersion & 0xFFFF) >= Opcodes.V1_5) {
                super.visitLdcInsn(Type.getObjectType(h.getOwner()));
                super.visitLdcInsn(h.getName());
                super.visitLdcInsn(h.getDesc());
                super.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        "dev/rewind/rt/RewindStaticUndoLog",
                        "onBeforeStaticSetterMethodHandle",
                        "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/String;)V",
                        false
                );
            } else {
                super.visitLdcInsn(h.getOwner());
                super.visitLdcInsn(h.getName());
                super.visitLdcInsn(h.getDesc());
                super.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        "dev/rewind/rt/RewindStaticUndoLog",
                        "onBeforeStaticSetterMethodHandleName",
                        "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
                        false
                );
            }
        }

        @Override
        public void visitLdcInsn(Object value) {
            if (value instanceof org.objectweb.asm.ConstantDynamic && staticUndoLogEnabled) {
                List<Handle> putStaticHandles = new ArrayList<>();
                collectPutStaticHandles(value, putStaticHandles, new HashSet<String>());
                for (Handle h : putStaticHandles) {
                    emitStaticSetterHandleRetire(h);
                }
            }
            super.visitLdcInsn(value);
            if (value instanceof Handle) {
                Handle h = (Handle) value;
                if (staticUndoLogEnabled
                        && h.getTag() == Opcodes.H_PUTSTATIC
                        && !isStaticSetterSkippedOwner(h.getOwner(), h.getName(), h.getDesc())) {
                    if ((classVersion & 0xFFFF) >= Opcodes.V1_5) {
                        super.visitLdcInsn(Type.getObjectType(h.getOwner()));
                        super.visitLdcInsn(h.getName());
                        super.visitLdcInsn(h.getDesc());
                        super.visitMethodInsn(
                                Opcodes.INVOKESTATIC,
                                "dev/rewind/rt/RewindStaticUndoLog",
                                "onLdcStaticSetterMethodHandle",
                                "(Ljava/lang/invoke/MethodHandle;Ljava/lang/Class;Ljava/lang/String;Ljava/lang/String;)Ljava/lang/invoke/MethodHandle;",
                                false
                        );
                    } else {
                        super.visitLdcInsn(h.getOwner());
                        super.visitLdcInsn(h.getName());
                        super.visitLdcInsn(h.getDesc());
                        super.visitMethodInsn(
                                Opcodes.INVOKESTATIC,
                                "dev/rewind/rt/RewindStaticUndoLog",
                                "onLdcStaticSetterMethodHandleName",
                                "(Ljava/lang/invoke/MethodHandle;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Ljava/lang/invoke/MethodHandle;",
                                false
                        );
                    }
                }
                return;
            }
            if (value instanceof org.objectweb.asm.ConstantDynamic) {
                org.objectweb.asm.ConstantDynamic condy = (org.objectweb.asm.ConstantDynamic) value;
                Handle bsm = condy.getBootstrapMethod();
                if (bsm != null && "java/lang/invoke/ConstantBootstraps".equals(bsm.getOwner())
                        && "Ljava/lang/invoke/VarHandle;".equals(condy.getDescriptor())) {
                    String bsmName = bsm.getName();
                    if (("staticFieldVarHandle".equals(bsmName) || "fieldVarHandle".equals(bsmName))
                            && condy.getBootstrapMethodArgumentCount() >= 2) {
                        Object arg0 = condy.getBootstrapMethodArgument(0);
                        Object arg1 = condy.getBootstrapMethodArgument(1);
                        if (isClassConstantOrDynamic(arg0) && isClassConstantOrDynamic(arg1)) {
                            super.visitInsn(Opcodes.DUP);
                            emitClassConstantOrDynamic(arg0);
                            super.visitLdcInsn(condy.getName());
                            emitClassConstantOrDynamic(arg1);
                            emitInt(mv, "staticFieldVarHandle".equals(bsmName) ? 1 : 0);
                            super.visitMethodInsn(
                                    Opcodes.INVOKESTATIC,
                                    VARHANDLES,
                                    "registerFieldHandle",
                                    "(Ljava/lang/Object;Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;Z)V",
                                    false
                            );
                        }
                    } else if ("arrayVarHandle".equals(bsmName)) {
                        super.visitInsn(Opcodes.DUP);
                        super.visitMethodInsn(
                                Opcodes.INVOKESTATIC,
                                VARHANDLES,
                                "registerArrayElementHandle",
                                "(Ljava/lang/Object;)V",
                                false
                        );
                    }
                }
            }
        }

        private static boolean isClassConstantOrDynamic(Object c) {
            return c instanceof Type
                    || (c instanceof org.objectweb.asm.ConstantDynamic
                    && "Ljava/lang/Class;".equals(((org.objectweb.asm.ConstantDynamic) c).getDescriptor()));
        }

        private void emitClassConstantOrDynamic(Object c) {
            if (c instanceof org.objectweb.asm.ConstantDynamic) {
                super.visitLdcInsn(c);
                return;
            }
            Type t = (Type) c;
            switch (t.getSort()) {
                case Type.VOID:
                    super.visitFieldInsn(Opcodes.GETSTATIC, "java/lang/Void", "TYPE", "Ljava/lang/Class;");
                    break;
                case Type.BOOLEAN:
                    super.visitFieldInsn(Opcodes.GETSTATIC, "java/lang/Boolean", "TYPE", "Ljava/lang/Class;");
                    break;
                case Type.CHAR:
                    super.visitFieldInsn(Opcodes.GETSTATIC, "java/lang/Character", "TYPE", "Ljava/lang/Class;");
                    break;
                case Type.BYTE:
                    super.visitFieldInsn(Opcodes.GETSTATIC, "java/lang/Byte", "TYPE", "Ljava/lang/Class;");
                    break;
                case Type.SHORT:
                    super.visitFieldInsn(Opcodes.GETSTATIC, "java/lang/Short", "TYPE", "Ljava/lang/Class;");
                    break;
                case Type.INT:
                    super.visitFieldInsn(Opcodes.GETSTATIC, "java/lang/Integer", "TYPE", "Ljava/lang/Class;");
                    break;
                case Type.FLOAT:
                    super.visitFieldInsn(Opcodes.GETSTATIC, "java/lang/Float", "TYPE", "Ljava/lang/Class;");
                    break;
                case Type.LONG:
                    super.visitFieldInsn(Opcodes.GETSTATIC, "java/lang/Long", "TYPE", "Ljava/lang/Class;");
                    break;
                case Type.DOUBLE:
                    super.visitFieldInsn(Opcodes.GETSTATIC, "java/lang/Double", "TYPE", "Ljava/lang/Class;");
                    break;
                default:
                    super.visitLdcInsn(t);
                    break;
            }
        }

        @Override
        public void visitMethodInsn(int opcode, String owner, String name, String descriptor, boolean isInterface) {
            tryEmitJniObserverHook(opcode, owner, name, descriptor);

            if (!isClinit && shouldEmitRewindLocSet(opcode, owner, name, descriptor)) {
                emitRewindLocSet();
            }

            if (!isClinit && !"<init>".equals(name) && !"<clinit>".equals(name)
                    && isMockitoObservationCall(owner, name)) {
                String detail = "mockito:" + simpleOwnerName(owner) + "." + name;
                emitObservationPoint(detail);
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                emitObservationPoint(detail);
                return;
            }

            // --collection-shuffle sinks (F-PREEMPT-13): JDK copy/bulk/String/reflection calls that iterate
            // an unordered container internally. PRE hooks rewrite the top-of-stack argument and fall through.
            ShuffleSinkRewrites.Sink shuffleSink = ShuffleSinkRewrites.match(opcode, owner, name, descriptor);
            if (shuffleSink != null) {
                if (shuffleSink.kind == ShuffleSinkRewrites.POST) {
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                }
                super.visitMethodInsn(Opcodes.INVOKESTATIC, ShuffleSinkRewrites.SINKS,
                        shuffleSink.hook, shuffleSink.descriptor, false);
                if (shuffleSink.kind == ShuffleSinkRewrites.POST) {
                    return;
                }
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
                String rewritten = enclosing.substitution(owner);
                if (rewritten != null) {
                    super.visitMethodInsn(opcode, rewritten, name, descriptor, false);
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
            if (opcode == Opcodes.INVOKESTATIC && "java/lang/Boolean".equals(owner)
                    && "getBoolean".equals(name) && "(Ljava/lang/String;)Z".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "booleanGetBoolean", descriptor, false);
                return;
            }
            if (opcode == Opcodes.INVOKESTATIC && "java/lang/Integer".equals(owner)
                    && "getInteger".equals(name)
                    && ("(Ljava/lang/String;)Ljava/lang/Integer;".equals(descriptor)
                    || "(Ljava/lang/String;I)Ljava/lang/Integer;".equals(descriptor)
                    || "(Ljava/lang/String;Ljava/lang/Integer;)Ljava/lang/Integer;".equals(descriptor))) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "integerGetInteger", descriptor, false);
                return;
            }
            if (opcode == Opcodes.INVOKESTATIC && "java/lang/Long".equals(owner)
                    && "getLong".equals(name)
                    && ("(Ljava/lang/String;)Ljava/lang/Long;".equals(descriptor)
                    || "(Ljava/lang/String;J)Ljava/lang/Long;".equals(descriptor)
                    || "(Ljava/lang/String;Ljava/lang/Long;)Ljava/lang/Long;".equals(descriptor))) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "longGetLong", descriptor, false);
                return;
            }
            if (opcode == Opcodes.INVOKESTATIC && "java/nio/charset/Charset".equals(owner)
                    && "defaultCharset".equals(name)
                    && "()Ljava/nio/charset/Charset;".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "charsetDefaultCharset", descriptor, false);
                return;
            }
            if (opcode == Opcodes.INVOKESTATIC && "java/net/Authenticator".equals(owner)
                    && "setDefault".equals(name)
                    && "(Ljava/net/Authenticator;)V".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "authenticatorSetDefault", descriptor, false);
                return;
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
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/time/Clock".equals(owner)) {
                if ("instant".equals(name) && "()Ljava/time/Instant;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "clockInstant", "(Ljava/time/Clock;)Ljava/time/Instant;", false);
                    return;
                }
                if ("millis".equals(name) && "()J".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "clockMillis", "(Ljava/time/Clock;)J", false);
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
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, JAVA9_HOOKS, "cleanerCreate", descriptor, false);
                    return;
                }
                if (opcode == Opcodes.INVOKEVIRTUAL && "register".equals(name)
                        && "(Ljava/lang/Object;Ljava/lang/Runnable;)Ljava/lang/ref/Cleaner$Cleanable;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, JAVA9_HOOKS, "cleanerRegister",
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
            // ForkJoinPool.managedBlock -> modelled compensation; ForkJoinTask.invokeAll -> modelled fork/join
            // (JDK code would fork into the real common pool from a non-ForkJoinWorkerThread: A2:CON-01/02)
            if (opcode == Opcodes.INVOKESTATIC && "java/util/concurrent/ForkJoinPool".equals(owner)
                    && "managedBlock".equals(name)
                    && "(Ljava/util/concurrent/ForkJoinPool$ManagedBlocker;)V".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, "dev/rewind/rt/RewindForkJoinHooks", "forkJoinManagedBlock", descriptor, false);
                return;
            }
            if (opcode == Opcodes.INVOKESTATIC && "invokeAll".equals(name)
                    && ("(Ljava/util/concurrent/ForkJoinTask;Ljava/util/concurrent/ForkJoinTask;)V".equals(descriptor)
                    || "([Ljava/util/concurrent/ForkJoinTask;)V".equals(descriptor)
                    || "(Ljava/util/Collection;)Ljava/util/Collection;".equals(descriptor))
                    && (FORK_JOIN_TASK_OWNERS.contains(owner) || fieldMetaCache.isForkJoinTaskClass(loader, owner))) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, "dev/rewind/rt/RewindForkJoinHooks", "forkJoinTaskInvokeAll", descriptor, false);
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
                if ("completedFuture".equals(name)
                        && "(Ljava/lang/Object;)Ljava/util/concurrent/CompletableFuture;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "cfCompletedFuture", descriptor, false);
                    return;
                }
            }

            // Thread.getId / Thread.threadId & consistent Object.hashCode (also active in <clinit>)
            if ((opcode == Opcodes.INVOKEVIRTUAL || opcode == Opcodes.INVOKESPECIAL)
                    && ("getId".equals(name) || "threadId".equals(name))
                    && "()J".equals(descriptor)
                    && shouldRewriteThreadCall(opcode, owner, name, descriptor)) {
                if ("threadId".equals(name)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadThreadId", "(Ljava/lang/Thread;)J", false);
                    return;
                }
                if (opcode == Opcodes.INVOKESPECIAL) {
                    emitThreadSuperHook(opcode, owner, name, descriptor, isInterface,
                            "threadGetIdSuper", "(Ljava/lang/Thread;)J");
                } else {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadGetId", "(Ljava/lang/Thread;)J", false);
                }
                return;
            }
            if ("hashCode".equals(name) && "()I".equals(descriptor)) {
                if (opcode == Opcodes.INVOKEVIRTUAL && PURE_VALUE_HASHCODE_OWNERS.contains(owner)) {
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                    return;
                }
                if (opcode == Opcodes.INVOKEVIRTUAL || opcode == Opcodes.INVOKEINTERFACE) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "receiverHashCode", "(Ljava/lang/Object;)I", false);
                    return;
                }
                if (opcode == Opcodes.INVOKESPECIAL && "java/lang/Object".equals(owner)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "receiverIdentityHashCode", "(Ljava/lang/Object;)I", false);
                    return;
                }
            }

            // Reflective Method.invoke (also active in <clinit> and pre-super <init>, @CallerSensitive-safe)
            if (opcode == Opcodes.INVOKEVIRTUAL
                    && "java/lang/reflect/Method".equals(owner)
                    && "invoke".equals(name)
                    && "(Ljava/lang/Object;[Ljava/lang/Object;)Ljava/lang/Object;".equals(descriptor)) {
                if (isInit && !methodEntered) {
                    int argsLocal = newLocal(Type.getType("[Ljava/lang/Object;"));
                    int targetLocal = newLocal(Type.getType(Object.class));
                    int methodLocal = newLocal(Type.getObjectType("java/lang/reflect/Method"));
                    int deferLocal = newLocal(Type.BOOLEAN_TYPE);
                    int resLocal = newLocal(Type.getType(Object.class));
                    storeLocal(argsLocal);
                    storeLocal(targetLocal);
                    mv.visitInsn(Opcodes.DUP);
                    storeLocal(methodLocal);
                    loadLocal(targetLocal);
                    loadLocal(argsLocal);
                    pushFileLineToMv();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onMethodInvokeBefore",
                            "(Ljava/lang/reflect/Method;Ljava/lang/Object;[Ljava/lang/Object;Ljava/lang/String;I)Z",
                            false);
                    storeLocal(deferLocal);
                    loadLocal(methodLocal);
                    loadLocal(targetLocal);
                    loadLocal(argsLocal);
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                    storeLocal(resLocal);
                    loadLocal(deferLocal);
                    loadLocal(resLocal);
                    loadLocal(methodLocal);
                    loadLocal(targetLocal);
                    loadLocal(argsLocal);
                    pushFileLineToMv();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onMethodInvokeAfter",
                            "(ZLjava/lang/Object;Ljava/lang/reflect/Method;Ljava/lang/Object;[Ljava/lang/Object;Ljava/lang/String;I)Ljava/lang/Object;",
                            false);
                    return;
                }
                if (enclosing.computeMaxsMode) {
                    throw new RequiresComputeFramesException();
                }
                int argsLocal = newLocal(Type.getType("[Ljava/lang/Object;"));
                int targetLocal = newLocal(Type.getType(Object.class));
                int methodLocal = newLocal(Type.getObjectType("java/lang/reflect/Method"));
                int deferLocal = newLocal(Type.BOOLEAN_TYPE);
                int resLocal = newLocal(Type.getType(Object.class));
                storeLocal(argsLocal);
                storeLocal(targetLocal);
                super.visitInsn(Opcodes.DUP);
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "shouldInterceptMethodInvoke",
                        "(Ljava/lang/reflect/Method;)Z", false);
                Label directLabel = new Label();
                Label doneLabel = new Label();
                super.visitJumpInsn(Opcodes.IFEQ, directLabel);
                loadLocal(targetLocal);
                loadLocal(argsLocal);
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "methodInvoke",
                        "(Ljava/lang/reflect/Method;Ljava/lang/Object;[Ljava/lang/Object;)Ljava/lang/Object;", false);
                super.visitJumpInsn(Opcodes.GOTO, doneLabel);
                super.visitLabel(directLabel);
                storeLocal(methodLocal);
                loadLocal(methodLocal);
                loadLocal(targetLocal);
                loadLocal(argsLocal);
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onMethodInvokeBefore",
                        "(Ljava/lang/reflect/Method;Ljava/lang/Object;[Ljava/lang/Object;Ljava/lang/String;I)Z",
                        false);
                storeLocal(deferLocal);
                loadLocal(methodLocal);
                loadLocal(targetLocal);
                loadLocal(argsLocal);
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                storeLocal(resLocal);
                loadLocal(deferLocal);
                loadLocal(resLocal);
                loadLocal(methodLocal);
                loadLocal(targetLocal);
                loadLocal(argsLocal);
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onMethodInvokeAfter",
                        "(ZLjava/lang/Object;Ljava/lang/reflect/Method;Ljava/lang/Object;[Ljava/lang/Object;Ljava/lang/String;I)Ljava/lang/Object;",
                        false);
                super.visitLabel(doneLabel);
                return;
            }

            // UUID.randomUUID & SecureRandom replay determinism (also active in <clinit>)
            if (opcode == Opcodes.INVOKESTATIC && "java/util/UUID".equals(owner)
                    && "randomUUID".equals(name) && "()Ljava/util/UUID;".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, RANDOM_HOOKS, "randomUUID", "()Ljava/util/UUID;", false);
                return;
            }
            if (opcode == Opcodes.INVOKESTATIC && fieldMetaCache.isSecureRandomClass(loader, owner)
                    && "getSeed".equals(name) && "(I)[B".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, RANDOM_HOOKS, "secureRandomGetSeed", "(I)[B", false);
                return;
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && fieldMetaCache.isSecureRandomClass(loader, owner)) {
                String srHook = secureRandomHook(name, descriptor);
                if (srHook != null) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, RANDOM_HOOKS, srHook,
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

            if (tryRewriteUnsafeMemoryOp(opcode, owner, name, descriptor, isInterface)) {
                return;
            }
            if (tryEmitReflectiveInvalidationHook(opcode, owner, name, descriptor, isInterface)) {
                return;
            }
            if (tryRegisterVarHandleFactory(opcode, owner, name, descriptor, isInterface)) {
                return;
            }
            if (tryHookByteBufferAlias(opcode, owner, name, descriptor, isInterface)) {
                return;
            }

            if (!isClinit && tryRewriteCollectionShadowLock(opcode, owner, name, descriptor)) {
                return;
            }
            if (!isClinit && !surgicalMode && tryRewriteUnsafeStringBuilderAppend(opcode, owner, name, descriptor)) {
                return;
            }
            if (ShuffleSinkRewrites.isToStringSink(opcode, owner, name, descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, ShuffleSinkRewrites.SINKS, "objectToString",
                        "(Ljava/lang/Object;)Ljava/lang/String;", false);
                return;
            }
            if (tryRewriteParallelStreams(opcode, owner, name, descriptor)
                    || tryRewriteCollectionShuffle(opcode, owner, name, descriptor, isInterface)) {
                return;
            }

            if (isClinit) {
                if (tryRewriteFilesystem(opcode, owner, name, descriptor)
                        || tryRewriteExternalIo(opcode, owner, name, descriptor, isInterface)
                        || tryEmitVarHandleStaticUndoInClinit(opcode, owner, name, descriptor, isInterface)
                        || tryRewriteRandomCall(opcode, owner, name, descriptor)) {
                    return;
                }
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                return;
            }

            if (tryRewriteUnshadowedJdkCallbacks(opcode, owner, name, descriptor)) {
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
                    || (opcode == Opcodes.INVOKEVIRTUAL && FUTURE_CONCRETE_OWNERS.contains(owner))
                    || ((opcode == Opcodes.INVOKEINTERFACE || opcode == Opcodes.INVOKEVIRTUAL)
                        && "get".equals(name) && isFutureGetDescriptor(descriptor) && isFutureSubtypeOwner(owner))) {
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
            if (opcode == Opcodes.INVOKEVIRTUAL && isSemaphoreQueryOwner(owner)) {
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

            // F-JVMSEM-09 (A1:BC-09): final AQS/AQLS acquire*/release* and modelled queue queries on synchronizers.
            if (opcode == Opcodes.INVOKEVIRTUAL && !isInterface) {
                String aqsHookDesc = AqsCallSiteRewriter.hookDescriptor(loader, className, owner, name, descriptor);
                if (aqsHookDesc != null) {
                    if (AqsCallSiteRewriter.takesLocation(aqsHookDesc)) {
                        pushFileLine();
                    }
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, AqsCallSiteRewriter.HOOKS, name, aqsHookDesc, false);
                    return;
                }
            }

            // Thread.join / Thread.isAlive / Thread.interrupt / Thread.isVirtual / Thread.getState (on Thread or subclass)
            if ((opcode == Opcodes.INVOKEVIRTUAL || opcode == Opcodes.INVOKESPECIAL)
                    && fieldMetaCache.isThreadClass(loader, owner)
                    && (opcode != Opcodes.INVOKESPECIAL
                    || fieldMetaCache.resolvesToThreadVirtualMethod(loader, owner, name, descriptor))) {
                boolean isSuper = (opcode == Opcodes.INVOKESPECIAL);
                if ("join".equals(name)
                        && ("()V".equals(descriptor) || "(J)V".equals(descriptor) || "(JI)V".equals(descriptor))) {
                    pushFileLine();
                    String hookDesc = "(" + "Ljava/lang/Thread;" + descriptor.substring(1, descriptor.indexOf(')')) + "Ljava/lang/String;I)V";
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadJoin", hookDesc, false);
                    return;
                }
                if ("join".equals(name) && "(Ljava/time/Duration;)Z".equals(descriptor)) {
                    // JDK 19+ overload (A1:BC-16).
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, "dev/rewind/rt/RewindDurationHooks", "threadJoin",
                            "(Ljava/lang/Thread;Ljava/time/Duration;Ljava/lang/String;I)Z", false);
                    return;
                }
                if ("isAlive".equals(name) && "()Z".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadIsAlive", "(Ljava/lang/Thread;)Z", false);
                    return;
                }
                if ("interrupt".equals(name) && "()V".equals(descriptor)) {
                    if (isSuper) {
                        if (enclosing.isDirectRewindThreadSubclass
                                && ("java/lang/Thread".equals(owner) || REWIND_THREAD.equals(owner))) {
                            super.visitMethodInsn(Opcodes.INVOKESPECIAL, REWIND_THREAD, "interrupt", "()V", false);
                        } else {
                            if (enclosing.computeMaxsMode) {
                                throw new RequiresComputeFramesException();
                            }
                            super.visitInsn(Opcodes.DUP);
                            super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                            super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "afterSuperThreadInterrupt",
                                    "(Ljava/lang/Thread;)V", false);
                        }
                        return;
                    }
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadInterrupt", "(Ljava/lang/Thread;)V", false);
                    return;
                }
                if ("isInterrupted".equals(name) && "()Z".equals(descriptor)) {
                    if (isSuper) {
                        emitThreadSuperHook(opcode, owner, name, descriptor, isInterface,
                                "threadIsInterruptedSuper", "(Ljava/lang/Thread;)Z");
                    } else {
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadIsInterrupted", "(Ljava/lang/Thread;)Z", false);
                    }
                    return;
                }
                if ("isVirtual".equals(name) && "()Z".equals(descriptor)
                        && shouldRewriteThreadVirtualCall(owner, name, descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadIsVirtual", "(Ljava/lang/Thread;)Z", false);
                    return;
                }
                if ("getState".equals(name) && "()Ljava/lang/Thread$State;".equals(descriptor)) {
                    if (isSuper) {
                        emitThreadSuperHook(opcode, owner, name, descriptor, isInterface,
                                "threadGetStateSuper", "(Ljava/lang/Thread;)Ljava/lang/Thread$State;");
                    } else {
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadGetState", "(Ljava/lang/Thread;)Ljava/lang/Thread$State;", false);
                    }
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

            // Thread.sleep / Thread.yield / Thread.onSpinWait / Thread.holdsLock (including inherited calls on subclasses)
            if (opcode == Opcodes.INVOKESTATIC
                    && isThreadStaticHookMethod(name, descriptor)
                    && fieldMetaCache.resolvesToThreadStaticMethod(loader, owner, name, descriptor)) {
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
                if ("sleep".equals(name) && "(Ljava/time/Duration;)V".equals(descriptor)) {
                    // JDK 19+ overload (A1:BC-16).
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, "dev/rewind/rt/RewindDurationHooks", "threadSleep",
                            "(Ljava/time/Duration;Ljava/lang/String;I)V", false);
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
                if ("interrupted".equals(name) && "()Z".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadInterrupted", "()Z", false);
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
                if ("getBlocker".equals(name) && "(Ljava/lang/Thread;)Ljava/lang/Object;".equals(descriptor)) {
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            HOOKS,
                            "lockSupportGetBlocker",
                            "(Ljava/lang/Thread;)Ljava/lang/Object;",
                            false
                    );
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
            if (opcode == Opcodes.INVOKEVIRTUAL && ATOMIC_METHODS.contains(name)) {
                String atomicFamily = resolveAtomicFamily(owner);
                if (isAtomicApiMethod(atomicFamily, name, descriptor)) {
                    if (isInit && !methodEntered) {
                        super.visitLdcInsn(owner);
                        super.visitLdcInsn(name);
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onAtomicAccess",
                                "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;I)V", false);
                        super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                        return;
                    }
                    Type[] argTypes = Type.getArgumentTypes(descriptor);
                    int[] argLocals = new int[argTypes.length];
                    for (int i = argTypes.length - 1; i >= 0; i--) {
                        argLocals[i] = newLocal(argTypes[i]);
                        storeLocal(argLocals[i]);
                    }
                    int targetLocal = newLocal(Type.getObjectType(owner));
                    storeLocal(targetLocal);
                    emitInstrumentedAtomicCall(
                            this, mv, opcode, owner, atomicFamily, name, descriptor, isInterface,
                            sourceFile, currentLine, enclosing.computeMaxsMode,
                            targetLocal, argLocals, argTypes);
                    return;
                }
            }

            // Random
            if (opcode == Opcodes.INVOKESTATIC && "java/util/Collections".equals(owner)
                    && "shuffle".equals(name) && "(Ljava/util/List;)V".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "shuffle", "(Ljava/util/List;)V", false);
                return;
            }
            if (tryRewriteRandomCall(opcode, owner, name, descriptor)) {
                return;
            }

            if (tryRewriteFilesystem(opcode, owner, name, descriptor)
                    || tryRewriteExternalIo(opcode, owner, name, descriptor, isInterface)) {
                return;
            }

            if (tryRewriteDescriptorAsyncCall(opcode, owner, name, descriptor, isInterface)) {
                return;
            }

            super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
        }

        private boolean tryRewriteRandomCall(int opcode, String owner, String name, String descriptor) {
            if (opcode == Opcodes.INVOKESTATIC && "java/lang/Math".equals(owner)
                    && "random".equals(name) && "()D".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "mathRandom", "()D", false);
                return true;
            }
            if (opcode == Opcodes.INVOKESTATIC && "java/util/concurrent/ThreadLocalRandom".equals(owner)
                    && "current".equals(name) && "()Ljava/util/concurrent/ThreadLocalRandom;".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadLocalRandom",
                        "()Ljava/util/concurrent/ThreadLocalRandom;", false);
                return true;
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/util/concurrent/ThreadLocalRandom".equals(owner)) {
                String tlrHook = threadLocalRandomHook(name, descriptor);
                if (tlrHook != null) {
                    String hookDesc = "(Ljava/util/concurrent/ThreadLocalRandom;" + descriptor.substring(1);
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, tlrHook, hookDesc, false);
                    return true;
                }
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/util/Random".equals(owner)) {
                String randHook = randomHook(name, descriptor);
                if (randHook != null) {
                    String hookDesc = "(Ljava/util/Random;" + descriptor.substring(1);
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, randHook, hookDesc, false);
                    return true;
                }
            }
            return false;
        }

        private static boolean isMockitoObservationCall(String owner, String name) {
            if ("org/mockito/Mockito".equals(owner)) {
                return "verify".equals(name)
                        || "verifyNoInteractions".equals(name)
                        || "verifyNoMoreInteractions".equals(name)
                        || "verifyZeroInteractions".equals(name)
                        || "inOrder".equals(name)
                        || "mockingDetails".equals(name);
            }
            if ("org/mockito/InOrder".equals(owner)) {
                return "verify".equals(name) || "verifyNoMoreInteractions".equals(name);
            }
            if ("org/mockito/BDDMockito".equals(owner)) {
                return "then".equals(name)
                        || "verify".equals(name)
                        || "verifyNoInteractions".equals(name)
                        || "verifyNoMoreInteractions".equals(name)
                        || "verifyZeroInteractions".equals(name)
                        || "inOrder".equals(name)
                        || "mockingDetails".equals(name);
            }
            if ("org/mockito/ArgumentCaptor".equals(owner)) {
                return "capture".equals(name)
                        || "getValue".equals(name)
                        || "getAllValues".equals(name);
            }
            return false;
        }

        private static String simpleOwnerName(String owner) {
            if (owner == null) {
                return "";
            }
            int slash = owner.lastIndexOf('/');
            return slash >= 0 ? owner.substring(slash + 1) : owner;
        }

        private void emitObservationPoint(String detail) {
            super.visitLdcInsn(detail);
            pushFileLine();
            super.visitMethodInsn(
                    Opcodes.INVOKESTATIC,
                    HOOKS,
                    "onObservationPoint",
                    "(Ljava/lang/String;Ljava/lang/String;I)V",
                    false
            );
        }

        private boolean tryRewriteDescriptorAsyncCall(
                int opcode,
                String owner,
                String name,
                String descriptor,
                boolean isInterface
        ) {
            if (isInit && !methodEntered) {
                return false;
            }
            if (opcode == Opcodes.INVOKESPECIAL && "<init>".equals(name)) {
                return false;
            }
            if ("<init>".equals(name) || "<clinit>".equals(name) || owner == null || isRewindInternal(owner)) {
                return false;
            }
            ExecutorDescriptorRegistry.MatchedCall matched =
                    descriptorRegistry.matchCallSite(owner, name, descriptor, hierarchyLookup);
            if (matched == null) {
                return false;
            }
            ExecutorDescriptorRegistry.MethodKind kind = matched.rule.kind;
            if (kind != ExecutorDescriptorRegistry.MethodKind.SUBMIT
                    && kind != ExecutorDescriptorRegistry.MethodKind.CALLBACK) {
                return false;
            }
            if (kind == ExecutorDescriptorRegistry.MethodKind.SUBMIT
                    && ("invokeAll".equals(name) || "invokeAny".equals(name))) {
                if (!isInit || methodEntered) {
                    super.visitLdcInsn(className);
                    pushFileLine();
                    super.visitLdcInsn("submit:" + matched.descriptor.id);
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            HOOKS,
                            "onStep",
                            "(Ljava/lang/String;Ljava/lang/String;ILjava/lang/String;)V",
                            false
                    );
                }
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                return true;
            }

            Type[] argTypes = Type.getArgumentTypes(descriptor);
            boolean isStaticCall = (opcode == Opcodes.INVOKESTATIC);
            int[] argLocals = new int[argTypes.length];
            for (int i = argTypes.length - 1; i >= 0; i--) {
                argLocals[i] = newLocal(argTypes[i]);
                storeLocal(argLocals[i]);
            }
            int recvLocal = -1;
            if (!isStaticCall) {
                recvLocal = newLocal(Type.getObjectType(owner));
                storeLocal(recvLocal);
            }

            int targetIdx = selectDescriptorTargetArgIndex(kind, matched.rule.taskParam, argTypes);
            String paramDesc = (targetIdx >= 0 && targetIdx < argTypes.length)
                    ? argTypes[targetIdx].getDescriptor()
                    : null;

            if (kind == ExecutorDescriptorRegistry.MethodKind.CALLBACK) {
                String op = "cb:" + matched.descriptor.id;
                String wrapMethod = null;
                String wrapDesc = null;
                if ("Ljava/lang/Runnable;".equals(paramDesc)) {
                    wrapMethod = "wrapCallbackRunnable";
                    wrapDesc = "(Ljava/lang/Object;Ljava/lang/Runnable;Ljava/lang/String;Ljava/lang/String;I)Ljava/lang/Runnable;";
                } else if ("Ljava/util/function/Consumer;".equals(paramDesc)) {
                    wrapMethod = "wrapCallbackConsumer";
                    wrapDesc = "(Ljava/lang/Object;Ljava/util/function/Consumer;Ljava/lang/String;Ljava/lang/String;I)Ljava/util/function/Consumer;";
                } else if ("Ljava/util/function/BiConsumer;".equals(paramDesc)) {
                    wrapMethod = "wrapCallbackBiConsumer";
                    wrapDesc = "(Ljava/lang/Object;Ljava/util/function/BiConsumer;Ljava/lang/String;Ljava/lang/String;I)Ljava/util/function/BiConsumer;";
                } else if ("Ljava/util/function/Function;".equals(paramDesc)) {
                    wrapMethod = "wrapCallbackFunction";
                    wrapDesc = "(Ljava/lang/Object;Ljava/util/function/Function;Ljava/lang/String;Ljava/lang/String;I)Ljava/util/function/Function;";
                } else if ("Ljava/util/function/BiFunction;".equals(paramDesc)) {
                    wrapMethod = "wrapCallbackBiFunction";
                    wrapDesc = "(Ljava/lang/Object;Ljava/util/function/BiFunction;Ljava/lang/String;Ljava/lang/String;I)Ljava/util/function/BiFunction;";
                } else if ("Ljava/util/function/Supplier;".equals(paramDesc)) {
                    wrapMethod = "wrapCallbackSupplier";
                    wrapDesc = "(Ljava/lang/Object;Ljava/util/function/Supplier;Ljava/lang/String;Ljava/lang/String;I)Ljava/util/function/Supplier;";
                }

                pushReceiverOrNull(recvLocal);
                if (wrapMethod != null) {
                    loadLocal(argLocals[targetIdx]);
                    super.visitLdcInsn(op);
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, ASYNC_BOUNDARY, wrapMethod, wrapDesc, false);
                    storeLocal(argLocals[targetIdx]);
                } else {
                    super.visitLdcInsn(op);
                    pushFileLine();
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            ASYNC_BOUNDARY,
                            "onCallbackRegisterPoint",
                            "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;I)V",
                            false
                    );
                }

                if (recvLocal >= 0) {
                    loadLocal(recvLocal);
                }
                for (int i = 0; i < argLocals.length; i++) {
                    loadLocal(argLocals[i]);
                }
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                return true;
            }

            // MethodKind.SUBMIT
            String op = "submit:" + matched.descriptor.id;
            if ("Ljava/lang/Runnable;".equals(paramDesc)) {
                pushReceiverOrNull(recvLocal);
                loadLocal(argLocals[targetIdx]);
                super.visitLdcInsn(op);
                pushFileLine();
                super.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        ASYNC_BOUNDARY,
                        "wrapSubmitRunnable",
                        "(Ljava/lang/Object;Ljava/lang/Runnable;Ljava/lang/String;Ljava/lang/String;I)Ljava/lang/Runnable;",
                        false
                );
                storeLocal(argLocals[targetIdx]);
            } else if ("Ljava/util/concurrent/Callable;".equals(paramDesc)) {
                pushReceiverOrNull(recvLocal);
                loadLocal(argLocals[targetIdx]);
                super.visitLdcInsn(op);
                pushFileLine();
                super.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        ASYNC_BOUNDARY,
                        "wrapSubmitCallable",
                        "(Ljava/lang/Object;Ljava/util/concurrent/Callable;Ljava/lang/String;Ljava/lang/String;I)Ljava/util/concurrent/Callable;",
                        false
                );
                storeLocal(argLocals[targetIdx]);
            } else {
                pushReceiverOrNull(recvLocal);
                if (targetIdx >= 0 && isReferenceType(argTypes[targetIdx])) {
                    loadLocal(argLocals[targetIdx]);
                } else {
                    super.visitInsn(Opcodes.ACONST_NULL);
                }
                super.visitLdcInsn(op);
                pushFileLine();
                super.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        ASYNC_BOUNDARY,
                        "beforeSubmitPayload",
                        "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;I)V",
                        false
                );
            }

            if (recvLocal >= 0) {
                loadLocal(recvLocal);
            }
            for (int i = 0; i < argLocals.length; i++) {
                loadLocal(argLocals[i]);
            }
            super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);

            // Pass this call's own submitted value (wrapped task or payload) so the runtime resolves
            // exactly this submission's token: nesting-safe, and a throwing submit leaves no state.
            // A raw payload (not a wrapped Runnable/Callable) can only be entered through a run hook of the
            // same descriptor; without one nothing could ever un-count it, so pass null (never pending).
            boolean trackedTask = "Ljava/lang/Runnable;".equals(paramDesc)
                    || "Ljava/util/concurrent/Callable;".equals(paramDesc);
            pushReceiverOrNull(recvLocal);
            if (targetIdx >= 0 && targetIdx < argTypes.length && isReferenceType(argTypes[targetIdx])
                    && (trackedTask || !matched.descriptor.runMethods.isEmpty())) {
                loadLocal(argLocals[targetIdx]);
            } else {
                super.visitInsn(Opcodes.ACONST_NULL);
            }
            super.visitLdcInsn(op);
            pushFileLine();
            super.visitMethodInsn(
                    Opcodes.INVOKESTATIC,
                    ASYNC_BOUNDARY,
                    "afterSubmit",
                    "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;I)V",
                    false
            );
            return true;
        }

        private void pushReceiverOrNull(int recvLocal) {
            if (recvLocal >= 0) {
                loadLocal(recvLocal);
            } else {
                super.visitInsn(Opcodes.ACONST_NULL);
            }
        }

        private static boolean isReferenceType(Type type) {
            int sort = type.getSort();
            return sort == Type.OBJECT || sort == Type.ARRAY;
        }

        private static int selectDescriptorTargetArgIndex(
                ExecutorDescriptorRegistry.MethodKind kind,
                int ruleTaskParam,
                Type[] argTypes
        ) {
            if (argTypes.length == 0) {
                return -1;
            }
            if (ruleTaskParam >= 0 && ruleTaskParam < argTypes.length) {
                return ruleTaskParam;
            }
            if (kind == ExecutorDescriptorRegistry.MethodKind.SUBMIT) {
                for (int i = 0; i < argTypes.length; i++) {
                    if ("Ljava/lang/Runnable;".equals(argTypes[i].getDescriptor())) {
                        return i;
                    }
                }
                for (int i = 0; i < argTypes.length; i++) {
                    if ("Ljava/util/concurrent/Callable;".equals(argTypes[i].getDescriptor())) {
                        return i;
                    }
                }
                for (int i = 0; i < argTypes.length; i++) {
                    if (isReferenceType(argTypes[i])) {
                        return i;
                    }
                }
                return -1;
            }
            // MethodKind.CALLBACK
            for (int i = 0; i < argTypes.length; i++) {
                String d = argTypes[i].getDescriptor();
                if ("Ljava/lang/Runnable;".equals(d)
                        || "Ljava/util/function/Consumer;".equals(d)
                        || "Ljava/util/function/BiConsumer;".equals(d)
                        || "Ljava/util/function/Function;".equals(d)
                        || "Ljava/util/function/BiFunction;".equals(d)
                        || "Ljava/util/function/Supplier;".equals(d)) {
                    return i;
                }
            }
            return -1;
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
                if ("java/nio/channels/SocketChannel".equals(owner) && "open".equals(name)
                        && "(Ljava/net/SocketAddress;)Ljava/nio/channels/SocketChannel;".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketChannelOpen",
                            "(Ljava/net/SocketAddress;Ljava/lang/String;I)Ljava/nio/channels/SocketChannel;", false);
                    return true;
                }
                if ("java/net/http/HttpClient".equals(owner)
                        && "newHttpClient".equals(name)
                        && "()Ljava/net/http/HttpClient;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HTTP_SUPPORT, "httpClientNewHttpClient",
                            "()Ljava/lang/Object;", false);
                    super.visitTypeInsn(Opcodes.CHECKCAST, "java/net/http/HttpClient");
                    return true;
                }
                if ("com/sun/net/httpserver/HttpServer".equals(owner) && "create".equals(name)) {
                    if ("()Lcom/sun/net/httpserver/HttpServer;".equals(descriptor)) {
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HTTP_SUPPORT, "httpServerCreate",
                                "()Ljava/lang/Object;", false);
                        super.visitTypeInsn(Opcodes.CHECKCAST, "com/sun/net/httpserver/HttpServer");
                        return true;
                    }
                    if ("(Ljava/net/InetSocketAddress;I)Lcom/sun/net/httpserver/HttpServer;".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HTTP_SUPPORT, "httpServerCreate",
                                "(Ljava/net/InetSocketAddress;ILjava/lang/String;I)Ljava/lang/Object;", false);
                        super.visitTypeInsn(Opcodes.CHECKCAST, "com/sun/net/httpserver/HttpServer");
                        return true;
                    }
                }
                return false;
            }
            if ((opcode == Opcodes.INVOKEINTERFACE || opcode == Opcodes.INVOKEVIRTUAL)
                    && isSubclassOf(owner, "java/net/http/HttpClient$Builder")) {
                if ("executor".equals(name)
                        && "(Ljava/util/concurrent/Executor;)Ljava/net/http/HttpClient$Builder;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HTTP_SUPPORT, "httpClientBuilderExecutor",
                            "(Ljava/lang/Object;Ljava/util/concurrent/Executor;)Ljava/lang/Object;", false);
                    super.visitTypeInsn(Opcodes.CHECKCAST, "java/net/http/HttpClient$Builder");
                    return true;
                }
                if ("build".equals(name) && "()Ljava/net/http/HttpClient;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HTTP_SUPPORT, "httpClientBuilderBuild",
                            "(Ljava/lang/Object;)Ljava/lang/Object;", false);
                    super.visitTypeInsn(Opcodes.CHECKCAST, "java/net/http/HttpClient");
                    return true;
                }
            }
            if ((opcode == Opcodes.INVOKEVIRTUAL || opcode == Opcodes.INVOKEINTERFACE)
                    && isSubclassOf(owner, "io/grpc/Channel")
                    && "newCall".equals(name)
                    && "(Lio/grpc/MethodDescriptor;Lio/grpc/CallOptions;)Lio/grpc/ClientCall;".equals(descriptor)) {
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, NET_BOUNDARY, "grpcChannelNewCall",
                        "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;I)Ljava/lang/Object;",
                        false);
                super.visitTypeInsn(Opcodes.CHECKCAST, "io/grpc/ClientCall");
                return true;
            }
            if (opcode == Opcodes.INVOKEINTERFACE) {
                if (("java/nio/channels/ReadableByteChannel".equals(owner)
                        || "java/nio/channels/ByteChannel".equals(owner))
                        && "read".equals(name)
                        && "(Ljava/nio/ByteBuffer;)I".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "byteChannelRead",
                            "(Ljava/nio/channels/ReadableByteChannel;Ljava/nio/ByteBuffer;Ljava/lang/String;I)I", false);
                    return true;
                }
                if (("java/nio/channels/WritableByteChannel".equals(owner)
                        || "java/nio/channels/ByteChannel".equals(owner))
                        && "write".equals(name)
                        && "(Ljava/nio/ByteBuffer;)I".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "byteChannelWrite",
                            "(Ljava/nio/channels/WritableByteChannel;Ljava/nio/ByteBuffer;Ljava/lang/String;I)I", false);
                    return true;
                }
                if ("java/nio/channels/ScatteringByteChannel".equals(owner) && "read".equals(name)) {
                    if ("([Ljava/nio/ByteBuffer;)J".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "scatteringChannelRead",
                                "(Ljava/nio/channels/ScatteringByteChannel;[Ljava/nio/ByteBuffer;Ljava/lang/String;I)J", false);
                        return true;
                    }
                    if ("([Ljava/nio/ByteBuffer;II)J".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "scatteringChannelRead",
                                "(Ljava/nio/channels/ScatteringByteChannel;[Ljava/nio/ByteBuffer;IILjava/lang/String;I)J", false);
                        return true;
                    }
                }
                if ("java/nio/channels/GatheringByteChannel".equals(owner) && "write".equals(name)) {
                    if ("([Ljava/nio/ByteBuffer;)J".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "gatheringChannelWrite",
                                "(Ljava/nio/channels/GatheringByteChannel;[Ljava/nio/ByteBuffer;Ljava/lang/String;I)J", false);
                        return true;
                    }
                    if ("([Ljava/nio/ByteBuffer;II)J".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "gatheringChannelWrite",
                                "(Ljava/nio/channels/GatheringByteChannel;[Ljava/nio/ByteBuffer;IILjava/lang/String;I)J", false);
                        return true;
                    }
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
            if ("java/net/Socket".equals(owner) || REWIND_SOCKET.equals(owner)) {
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
                // INVOKEVIRTUAL only: a subclass's super.close() (INVOKESPECIAL) must not re-dispatch to itself.
                if (opcode == Opcodes.INVOKEVIRTUAL
                        && "getOutputStream".equals(name) && "()Ljava/io/OutputStream;".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketGetOutputStream",
                            "(Ljava/net/Socket;Ljava/lang/String;I)Ljava/io/OutputStream;", false);
                    return true;
                }
                String socketLifecycleHook = opcode == Opcodes.INVOKEVIRTUAL ? socketLifecycleHook(name, descriptor) : null;
                if (socketLifecycleHook != null) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, socketLifecycleHook, "(Ljava/net/Socket;)V", false);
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
                if ("read".equals(name)) {
                    if ("(Ljava/nio/ByteBuffer;)I".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketChannelRead",
                                "(Ljava/nio/channels/SocketChannel;Ljava/nio/ByteBuffer;Ljava/lang/String;I)I", false);
                        return true;
                    }
                    if ("([Ljava/nio/ByteBuffer;)J".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketChannelRead",
                                "(Ljava/nio/channels/SocketChannel;[Ljava/nio/ByteBuffer;Ljava/lang/String;I)J", false);
                        return true;
                    }
                    if ("([Ljava/nio/ByteBuffer;II)J".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketChannelRead",
                                "(Ljava/nio/channels/SocketChannel;[Ljava/nio/ByteBuffer;IILjava/lang/String;I)J", false);
                        return true;
                    }
                }
                if ("write".equals(name)) {
                    if ("(Ljava/nio/ByteBuffer;)I".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketChannelWrite",
                                "(Ljava/nio/channels/SocketChannel;Ljava/nio/ByteBuffer;Ljava/lang/String;I)I", false);
                        return true;
                    }
                    if ("([Ljava/nio/ByteBuffer;)J".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketChannelWrite",
                                "(Ljava/nio/channels/SocketChannel;[Ljava/nio/ByteBuffer;Ljava/lang/String;I)J", false);
                        return true;
                    }
                    if ("([Ljava/nio/ByteBuffer;II)J".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketChannelWrite",
                                "(Ljava/nio/channels/SocketChannel;[Ljava/nio/ByteBuffer;IILjava/lang/String;I)J", false);
                        return true;
                    }
                }
                if ("finishConnect".equals(name) && "()Z".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketChannelFinishConnect",
                            "(Ljava/nio/channels/SocketChannel;Ljava/lang/String;I)Z", false);
                    return true;
                }
                if (opcode != Opcodes.INVOKESPECIAL) {
                    if ("shutdownOutput".equals(name) && "()Ljava/nio/channels/SocketChannel;".equals(descriptor)) {
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketChannelShutdownOutput",
                                "(Ljava/nio/channels/SocketChannel;)Ljava/nio/channels/SocketChannel;", false);
                        return true;
                    }
                    if ("shutdownInput".equals(name) && "()Ljava/nio/channels/SocketChannel;".equals(descriptor)) {
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketChannelShutdownInput",
                                "(Ljava/nio/channels/SocketChannel;)Ljava/nio/channels/SocketChannel;", false);
                        return true;
                    }
                    if ("close".equals(name) && "()V".equals(descriptor)) {
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "channelClose",
                                "(Ljava/nio/channels/Channel;)V", false);
                        return true;
                    }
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
            if ("java/net/URL".equals(owner)) {
                if ("openConnection".equals(name)) {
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
                if ("openStream".equals(name) && "()Ljava/io/InputStream;".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HTTP_SUPPORT, "urlOpenStream",
                            "(Ljava/net/URL;Ljava/lang/String;I)Ljava/io/InputStream;", false);
                    return true;
                }
            }
            if (isSubclassOf(owner, "java/net/URLConnection")) {
                if ("connect".equals(name) && "()V".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HTTP_SUPPORT, "urlConnectionConnect",
                            "(Ljava/net/URLConnection;Ljava/lang/String;I)V", false);
                    return true;
                }
                if ("getInputStream".equals(name) && "()Ljava/io/InputStream;".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HTTP_SUPPORT, "urlConnectionGetInputStream",
                            "(Ljava/net/URLConnection;Ljava/lang/String;I)Ljava/io/InputStream;", false);
                    return true;
                }
                if (isSubclassOf(owner, "java/net/HttpURLConnection")) {
                    if ("getResponseCode".equals(name) && "()I".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HTTP_SUPPORT, "httpUrlConnectionGetResponseCode",
                                "(Ljava/net/HttpURLConnection;Ljava/lang/String;I)I", false);
                        return true;
                    }
                    if ("getResponseMessage".equals(name) && "()Ljava/lang/String;".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HTTP_SUPPORT, "httpUrlConnectionGetResponseMessage",
                                "(Ljava/net/HttpURLConnection;Ljava/lang/String;I)Ljava/lang/String;", false);
                        return true;
                    }
                    if ("getErrorStream".equals(name) && "()Ljava/io/InputStream;".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HTTP_SUPPORT, "httpUrlConnectionGetErrorStream",
                                "(Ljava/net/HttpURLConnection;Ljava/lang/String;I)Ljava/io/InputStream;", false);
                        return true;
                    }
                    if ("disconnect".equals(name) && "()V".equals(descriptor)) {
                        pushFileLine();
                        super.visitMethodInsn(Opcodes.INVOKESTATIC, HTTP_SUPPORT, "httpUrlConnectionDisconnect",
                                "(Ljava/net/HttpURLConnection;Ljava/lang/String;I)V", false);
                        return true;
                    }
                }
            }
            if (isSubclassOf(owner, "io/grpc/ClientCall")
                    && "start".equals(name)
                    && "(Lio/grpc/ClientCall$Listener;Lio/grpc/Metadata;)V".equals(descriptor)) {
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, NET_BOUNDARY, "grpcClientCallStart",
                        "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;I)V", false);
                return true;
            }
            if (isSubclassOf(owner, "com/sun/net/httpserver/HttpServer")) {
                if ("bind".equals(name) && "(Ljava/net/InetSocketAddress;I)V".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HTTP_SUPPORT, "httpServerBind",
                            "(Ljava/lang/Object;Ljava/net/InetSocketAddress;ILjava/lang/String;I)V", false);
                    return true;
                }
                if ("getAddress".equals(name) && "()Ljava/net/InetSocketAddress;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HTTP_SUPPORT, "httpServerGetAddress",
                            "(Ljava/lang/Object;)Ljava/net/InetSocketAddress;", false);
                    return true;
                }
                if ("start".equals(name) && "()V".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HTTP_SUPPORT, "httpServerStart",
                            "(Ljava/lang/Object;)V", false);
                    return true;
                }
                if ("stop".equals(name) && "(I)V".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HTTP_SUPPORT, "httpServerStop",
                            "(Ljava/lang/Object;I)V", false);
                    return true;
                }
                if ("setExecutor".equals(name) && "(Ljava/util/concurrent/Executor;)V".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HTTP_SUPPORT, "httpServerSetExecutor",
                            "(Ljava/lang/Object;Ljava/util/concurrent/Executor;)V", false);
                    return true;
                }
                if ("getExecutor".equals(name) && "()Ljava/util/concurrent/Executor;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HTTP_SUPPORT, "httpServerGetExecutor",
                            "(Ljava/lang/Object;)Ljava/util/concurrent/Executor;", false);
                    return true;
                }
                if ("createContext".equals(name)
                        && "(Ljava/lang/String;Lcom/sun/net/httpserver/HttpHandler;)Lcom/sun/net/httpserver/HttpContext;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HTTP_SUPPORT, "httpServerCreateContext",
                            "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/Object;)Ljava/lang/Object;", false);
                    super.visitTypeInsn(Opcodes.CHECKCAST, "com/sun/net/httpserver/HttpContext");
                    return true;
                }
            }
            if (isSubclassOf(owner, "com/sun/net/httpserver/HttpContext")
                    && "setHandler".equals(name)
                    && "(Lcom/sun/net/httpserver/HttpHandler;)V".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HTTP_SUPPORT, "httpContextSetHandler",
                        "(Ljava/lang/Object;Ljava/lang/Object;)V", false);
                return true;
            }
            if (isSubclassOf(owner, "java/net/http/HttpClient")) {
                if ("send".equals(name)
                        && "(Ljava/net/http/HttpRequest;Ljava/net/http/HttpResponse$BodyHandler;)Ljava/net/http/HttpResponse;".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HTTP_SUPPORT, "httpClientSend",
                            "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;I)Ljava/lang/Object;",
                            false);
                    super.visitTypeInsn(Opcodes.CHECKCAST, "java/net/http/HttpResponse");
                    return true;
                }
                if ("sendAsync".equals(name)
                        && "(Ljava/net/http/HttpRequest;Ljava/net/http/HttpResponse$BodyHandler;)Ljava/util/concurrent/CompletableFuture;".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HTTP_SUPPORT, "httpClientSendAsync",
                            "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;I)Ljava/util/concurrent/CompletableFuture;",
                            false);
                    return true;
                }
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
                boolean isInterface,
                int receiverLocal,
                int[] argLocals,
                Type[] argTypes
        ) {
            emitWeakCasOrInvoke(
                    this, mv, opcode, owner, name, descriptor, isInterface,
                    sourceFile, currentLine, enclosing.computeMaxsMode,
                    receiverLocal, argLocals, argTypes);
        }

        private static void emitInstrumentedAtomicCall(
                org.objectweb.asm.commons.GeneratorAdapter ga,
                MethodVisitor outMv,
                int opcode,
                String owner,
                String atomicFamily,
                String name,
                String descriptor,
                boolean isInterface,
                String sourceFile,
                int line,
                boolean computeMaxsMode,
                int targetLocal,
                int[] argLocals,
                Type[] argTypes
        ) {
            boolean isWeakCas = name.startsWith("weakCompareAndSet")
                    && Type.getReturnType(descriptor).getSort() == Type.BOOLEAN;
            boolean isAtomicArray = ATOMIC_ARRAY_OWNERS.contains(atomicFamily);
            boolean isFieldUpdater = !isAtomicArray && ATOMIC_FIELD_UPDATER_OWNERS.contains(atomicFamily);
            int locArgLocal = -1;
            if (isAtomicArray && argTypes.length >= 1 && argTypes[0].getSort() == Type.INT) {
                locArgLocal = ga.newLocal(Type.getType(Object.class));
                ga.loadLocal(argLocals[0]);
                ga.box(Type.INT_TYPE);
                ga.storeLocal(locArgLocal);
            } else if (isFieldUpdater && argTypes.length >= 1 && isReference(argTypes[0])) {
                locArgLocal = argLocals[0];
            }
            if (!isWeakCas) {
                outMv.visitLdcInsn(owner);
                outMv.visitLdcInsn(name);
                outMv.visitLdcInsn(sourceFile);
                emitInt(outMv, line);
                outMv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onAtomicAccess",
                        "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;I)V", false);
            }
            ga.loadLocal(targetLocal);
            if (locArgLocal >= 0) {
                ga.loadLocal(locArgLocal);
            }
            outMv.visitLdcInsn(owner);
            outMv.visitLdcInsn(name);
            outMv.visitLdcInsn(sourceFile);
            emitInt(outMv, line);
            outMv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onAtomicTarget",
                    locArgLocal >= 0
                            ? "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;I)V"
                            : "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;I)V",
                    false);
            ga.loadLocal(targetLocal);
            for (int i = 0; i < argLocals.length; i++) {
                ga.loadLocal(argLocals[i]);
            }
            if (isWeakCas) {
                emitWeakCasOrInvoke(
                        ga, outMv, opcode, owner, name, descriptor, isInterface,
                        sourceFile, line, computeMaxsMode, targetLocal, argLocals, argTypes);
            } else {
                outMv.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
            }
            // A2:JMM-03: emitted unconditionally; the runtime takes the edge when detectRaces OR staleReads
            // is on (both are per-session, so a transform-time flag cannot decide this).
            Type result = Type.getReturnType(descriptor);
            boolean exchange = name.startsWith("compareAndExchange") && argTypes.length >= 2
                    && result.equals(argTypes[argTypes.length - 2]);
            if (exchange && computeMaxsMode) {
                // The success test below branches; COMPUTE_MAXS cannot emit its stack-map frames.
                throw new RequiresComputeFramesException();
            }
            boolean cas = ("compareAndSet".equals(name) || isWeakCas
                    || "attemptStamp".equals(name) || "attemptMark".equals(name))
                    && result.equals(Type.BOOLEAN_TYPE);
            int witness = -1;
            if (cas || exchange) {
                witness = ga.newLocal(result);
                outMv.visitInsn(result.getSize() == 2 ? Opcodes.DUP2 : Opcodes.DUP);
                ga.storeLocal(witness);
            }
            ga.loadLocal(targetLocal);
            if (locArgLocal >= 0) {
                ga.loadLocal(locArgLocal);
            }
            outMv.visitLdcInsn(name);
            if (cas) {
                ga.loadLocal(witness);
            } else if (exchange) {
                Label equal = new Label();
                Label done = new Label();
                jumpIfExchangeOutcome(ga, outMv, result, witness, argLocals[argTypes.length - 2], true, equal);
                ga.push(false);
                ga.goTo(done);
                ga.mark(equal);
                ga.push(true);
                ga.mark(done);
            } else {
                ga.push(true);
            }
            outMv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onAtomicAfter",
                    locArgLocal >= 0
                            ? "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;Z)V"
                            : "(Ljava/lang/Object;Ljava/lang/String;Z)V",
                    false);
        }

        private static void emitWeakCasOrInvoke(
                org.objectweb.asm.commons.GeneratorAdapter ga,
                MethodVisitor outMv,
                int opcode,
                String owner,
                String name,
                String descriptor,
                boolean isInterface,
                String sourceFile,
                int line,
                boolean computeMaxsMode,
                int receiverLocal,
                int[] argLocals,
                Type[] argTypes
        ) {
            if (computeMaxsMode) {
                throw new RequiresComputeFramesException();
            }
            // Receiver and arguments are on the stack and also in the given locals.
            // A1:BC-13: a spurious failure may replace the real access only when that access would not throw
            // (receiver, coordinates, index, access mode, value types); otherwise the real access runs.
            Label doRealLabel = new Label();
            Label endLabel = new Label();
            Label noInjectLabel = new Label();
            outMv.visitMethodInsn(Opcodes.INVOKESTATIC, VARHANDLES, "armed", "()Z", false);
            outMv.visitJumpInsn(Opcodes.IFEQ, doRealLabel);
            ga.loadLocal(receiverLocal);
            ga.push(argLocals.length);
            ga.newArray(Type.getType(Object.class));
            for (int i = 0; i < argLocals.length; i++) {
                ga.dup();
                ga.push(i);
                ga.loadLocal(argLocals[i]);
                ga.box(argTypes[i]);
                ga.arrayStore(Type.getType(Object.class));
            }
            outMv.visitLdcInsn(owner);
            outMv.visitLdcInsn(name);
            outMv.visitLdcInsn(descriptor);
            outMv.visitMethodInsn(Opcodes.INVOKESTATIC, VARHANDLES, "weakCasLegal",
                    "(Ljava/lang/Object;[Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Z",
                    false);
            outMv.visitJumpInsn(Opcodes.IFEQ, noInjectLabel);
            outMv.visitLdcInsn(owner);
            outMv.visitLdcInsn(name);
            outMv.visitLdcInsn(sourceFile);
            emitInt(outMv, line);
            outMv.visitMethodInsn(
                    Opcodes.INVOKESTATIC,
                    HOOKS,
                    "shouldInjectWeakCasBefore",
                    "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;I)Z",
                    false
            );
            outMv.visitJumpInsn(Opcodes.IFEQ, doRealLabel);

            for (int i = argTypes.length - 1; i >= 0; i--) {
                outMv.visitInsn(argTypes[i].getSize() == 2 ? Opcodes.POP2 : Opcodes.POP);
            }
            outMv.visitInsn(Opcodes.POP);
            outMv.visitInsn(Opcodes.ICONST_0);
            outMv.visitJumpInsn(Opcodes.GOTO, endLabel);

            // Same scheduling point the injection probe would have taken.
            outMv.visitLabel(noInjectLabel);
            outMv.visitLdcInsn(owner);
            outMv.visitLdcInsn(name);
            outMv.visitLdcInsn(sourceFile);
            emitInt(outMv, line);
            outMv.visitMethodInsn(Opcodes.INVOKESTATIC, VARHANDLES, "weakCasAccess",
                    "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;I)V", false);

            outMv.visitLabel(doRealLabel);
            outMv.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
            outMv.visitLabel(endLabel);
        }

        /**
         * A1:BC-11: records the memory location of every VarHandle created in instrumented code (also in
         * {@code <clinit>}, where {@code static final} handles are made), so VarHandle accesses get canonical
         * location ids. The program's own factory call is emitted unchanged; the hook only observes its
         * arguments and result.
         */
        private boolean tryRegisterVarHandleFactory(
                int opcode,
                String owner,
                String name,
                String descriptor,
                boolean isInterface
        ) {
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/lang/invoke/MethodHandles$Lookup".equals(owner)) {
                if (("findVarHandle".equals(name) || "findStaticVarHandle".equals(name))
                        && "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/VarHandle;"
                        .equals(descriptor)) {
                    int typeLocal = newLocal(Type.getType(Class.class));
                    storeLocal(typeLocal);
                    int nameLocal = newLocal(Type.getType(String.class));
                    storeLocal(nameLocal);
                    int recvLocal = newLocal(Type.getType(Class.class));
                    storeLocal(recvLocal);
                    loadLocal(recvLocal);
                    loadLocal(nameLocal);
                    loadLocal(typeLocal);
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                    mv.visitInsn(Opcodes.DUP);
                    loadLocal(recvLocal);
                    loadLocal(nameLocal);
                    loadLocal(typeLocal);
                    emitInt(mv, "findStaticVarHandle".equals(name) ? 1 : 0);
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, VARHANDLES, "registerFieldHandle",
                            "(Ljava/lang/Object;Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;Z)V", false);
                    return true;
                }
                if ("unreflectVarHandle".equals(name)
                        && "(Ljava/lang/reflect/Field;)Ljava/lang/invoke/VarHandle;".equals(descriptor)) {
                    mv.visitInsn(Opcodes.DUP_X1);                                      // f, lookup, f
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface); // f, vh
                    mv.visitInsn(Opcodes.DUP_X1);                                      // vh, f, vh
                    mv.visitInsn(Opcodes.SWAP);                                        // vh, vh, f
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, VARHANDLES, "registerReflectedFieldHandle",
                            "(Ljava/lang/Object;Ljava/lang/reflect/Field;)V", false);
                    return true;
                }
                if ("findVirtual".equals(name)
                        && "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/MethodHandle;"
                        .equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "lookupFindVirtual",
                            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/Class;Ljava/lang/String;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/MethodHandle;",
                            false);
                    return true;
                }
                if ("findStatic".equals(name)
                        && "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/MethodHandle;"
                        .equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "lookupFindStatic",
                            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/Class;Ljava/lang/String;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/MethodHandle;",
                            false);
                    return true;
                }
                if ("bind".equals(name)
                        && "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/MethodHandle;"
                        .equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "lookupBind",
                            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/Object;Ljava/lang/String;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/MethodHandle;",
                            false);
                    return true;
                }
                if ("unreflect".equals(name)
                        && "(Ljava/lang/reflect/Method;)Ljava/lang/invoke/MethodHandle;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "lookupUnreflect",
                            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/reflect/Method;)Ljava/lang/invoke/MethodHandle;",
                            false);
                    return true;
                }
                if ("revealDirect".equals(name)
                        && "(Ljava/lang/invoke/MethodHandle;)Ljava/lang/invoke/MethodHandleInfo;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "lookupRevealDirect",
                            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/invoke/MethodHandle;)Ljava/lang/invoke/MethodHandleInfo;",
                            false);
                    return true;
                }
                return false;
            }
            if (opcode == Opcodes.INVOKESTATIC && "java/lang/invoke/LambdaMetafactory".equals(owner)) {
                if ("metafactory".equals(name)
                        && "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/CallSite;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "lambdaMetafactory", descriptor, false);
                    return true;
                }
                if ("altMetafactory".equals(name)
                        && "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;[Ljava/lang/Object;)Ljava/lang/invoke/CallSite;".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "lambdaAltMetafactory", descriptor, false);
                    return true;
                }
            }
            if (opcode == Opcodes.INVOKESTATIC && "java/lang/invoke/ConstantBootstraps".equals(owner)) {
                if (("staticFieldVarHandle".equals(name) || "fieldVarHandle".equals(name))
                        && "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/Class;Ljava/lang/Class;Ljava/lang/Class;)Ljava/lang/invoke/VarHandle;"
                        .equals(descriptor)) {
                    int fieldTypeLocal = newLocal(Type.getType(Class.class));
                    storeLocal(fieldTypeLocal);
                    int declLocal = newLocal(Type.getType(Class.class));
                    storeLocal(declLocal);
                    int vhTypeLocal = newLocal(Type.getType(Class.class));
                    storeLocal(vhTypeLocal);
                    int nameLocal = newLocal(Type.getType(String.class));
                    storeLocal(nameLocal);
                    int lookupLocal = newLocal(Type.getObjectType("java/lang/invoke/MethodHandles$Lookup"));
                    storeLocal(lookupLocal);
                    loadLocal(lookupLocal);
                    loadLocal(nameLocal);
                    loadLocal(vhTypeLocal);
                    loadLocal(declLocal);
                    loadLocal(fieldTypeLocal);
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                    mv.visitInsn(Opcodes.DUP);
                    loadLocal(declLocal);
                    loadLocal(nameLocal);
                    loadLocal(fieldTypeLocal);
                    emitInt(mv, "staticFieldVarHandle".equals(name) ? 1 : 0);
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, VARHANDLES, "registerFieldHandle",
                            "(Ljava/lang/Object;Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;Z)V", false);
                    return true;
                }
                if ("arrayVarHandle".equals(name)
                        && "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/Class;Ljava/lang/Class;)Ljava/lang/invoke/VarHandle;"
                        .equals(descriptor)) {
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                    mv.visitInsn(Opcodes.DUP);
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, VARHANDLES, "registerArrayElementHandle",
                            "(Ljava/lang/Object;)V", false);
                    return true;
                }
            }
            if (opcode == Opcodes.INVOKESTATIC && "newUpdater".equals(name)) {
                if (("java/util/concurrent/atomic/AtomicIntegerFieldUpdater".equals(owner)
                        && "(Ljava/lang/Class;Ljava/lang/String;)Ljava/util/concurrent/atomic/AtomicIntegerFieldUpdater;".equals(descriptor))
                        || ("java/util/concurrent/atomic/AtomicLongFieldUpdater".equals(owner)
                        && "(Ljava/lang/Class;Ljava/lang/String;)Ljava/util/concurrent/atomic/AtomicLongFieldUpdater;".equals(descriptor))) {
                    int nameLocal = newLocal(Type.getType(String.class));
                    storeLocal(nameLocal);
                    int tclassLocal = newLocal(Type.getType(Class.class));
                    storeLocal(tclassLocal);
                    loadLocal(tclassLocal);
                    loadLocal(nameLocal);
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                    mv.visitInsn(Opcodes.DUP);
                    loadLocal(tclassLocal);
                    loadLocal(nameLocal);
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "registerAtomicFieldUpdater",
                            "(Ljava/lang/Object;Ljava/lang/Class;Ljava/lang/String;)V", false);
                    return true;
                }
                if ("java/util/concurrent/atomic/AtomicReferenceFieldUpdater".equals(owner)
                        && "(Ljava/lang/Class;Ljava/lang/Class;Ljava/lang/String;)Ljava/util/concurrent/atomic/AtomicReferenceFieldUpdater;".equals(descriptor)) {
                    int nameLocal = newLocal(Type.getType(String.class));
                    storeLocal(nameLocal);
                    int vclassLocal = newLocal(Type.getType(Class.class));
                    storeLocal(vclassLocal);
                    int tclassLocal = newLocal(Type.getType(Class.class));
                    storeLocal(tclassLocal);
                    loadLocal(tclassLocal);
                    loadLocal(vclassLocal);
                    loadLocal(nameLocal);
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                    mv.visitInsn(Opcodes.DUP);
                    loadLocal(tclassLocal);
                    loadLocal(nameLocal);
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "registerAtomicFieldUpdater",
                            "(Ljava/lang/Object;Ljava/lang/Class;Ljava/lang/String;)V", false);
                    return true;
                }
            }
            if (opcode == Opcodes.INVOKESTATIC && "java/lang/invoke/MethodHandles".equals(owner)) {
                if ("arrayElementVarHandle".equals(name)
                        && "(Ljava/lang/Class;)Ljava/lang/invoke/VarHandle;".equals(descriptor)) {
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                    mv.visitInsn(Opcodes.DUP);
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, VARHANDLES, "registerArrayElementHandle",
                            "(Ljava/lang/Object;)V", false);
                    return true;
                }
                if (("byteArrayViewVarHandle".equals(name) || "byteBufferViewVarHandle".equals(name))
                        && "(Ljava/lang/Class;Ljava/nio/ByteOrder;)Ljava/lang/invoke/VarHandle;".equals(descriptor)) {
                    int orderLocal = newLocal(Type.getObjectType("java/nio/ByteOrder"));
                    storeLocal(orderLocal);
                    int viewArrayLocal = newLocal(Type.getType(Class.class));
                    storeLocal(viewArrayLocal);
                    loadLocal(viewArrayLocal);
                    loadLocal(orderLocal);
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                    mv.visitInsn(Opcodes.DUP);
                    loadLocal(viewArrayLocal);
                    loadLocal(orderLocal);
                    mv.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            VARHANDLES,
                            "byteArrayViewVarHandle".equals(name)
                                    ? "registerByteArrayViewHandle"
                                    : "registerByteBufferViewHandle",
                            "(Ljava/lang/Object;Ljava/lang/Class;Ljava/nio/ByteOrder;)V",
                            false);
                    return true;
                }
                if (("varHandleInvoker".equals(name) || "varHandleExactInvoker".equals(name))
                        && "(Ljava/lang/invoke/VarHandle$AccessMode;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/MethodHandle;"
                        .equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, JAVA9_HOOKS, name, descriptor, false);
                    return true;
                }
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && VARHANDLE_OWNER.equals(owner)) {
                if (("withInvokeExactBehavior".equals(name) || "withInvokeBehavior".equals(name))
                        && "()Ljava/lang/invoke/VarHandle;".equals(descriptor)) {
                    mv.visitInsn(Opcodes.DUP);                                         // vh, vh
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface); // vh, vh2
                    mv.visitInsn(Opcodes.DUP_X1);                                      // vh2, vh, vh2
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, VARHANDLES, "registerDerivedHandle",
                            "(Ljava/lang/Object;Ljava/lang/Object;)V", false);
                    return true;
                }
                if ("toMethodHandle".equals(name)
                        && "(Ljava/lang/invoke/VarHandle$AccessMode;)Ljava/lang/invoke/MethodHandle;".equals(descriptor)) {
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            JAVA9_HOOKS,
                            "varHandleToMethodHandle",
                            "(Ljava/lang/invoke/VarHandle;Ljava/lang/invoke/VarHandle$AccessMode;)Ljava/lang/invoke/MethodHandle;",
                            false);
                    return true;
                }
            }
            return false;
        }

        private static boolean isByteBufferAliasCall(String owner, String name, String descriptor) {
            if ((!"java/nio/ByteBuffer".equals(owner) && !"java/nio/MappedByteBuffer".equals(owner))
                    || name == null || descriptor == null) {
                return false;
            }
            if ("duplicate".equals(name) || "asReadOnlyBuffer".equals(name) || "slice".equals(name)) {
                if ("()Ljava/nio/ByteBuffer;".equals(descriptor)
                        || "()Ljava/nio/MappedByteBuffer;".equals(descriptor)) {
                    return true;
                }
                return "slice".equals(name)
                        && ("(II)Ljava/nio/ByteBuffer;".equals(descriptor)
                        || "(II)Ljava/nio/MappedByteBuffer;".equals(descriptor));
            }
            return "alignedSlice".equals(name) && "(I)Ljava/nio/ByteBuffer;".equals(descriptor);
        }

        private boolean tryHookByteBufferAlias(
                int opcode,
                String owner,
                String name,
                String descriptor,
                boolean isInterface
        ) {
            if (opcode != Opcodes.INVOKEVIRTUAL || !isByteBufferAliasCall(owner, name, descriptor)) {
                return false;
            }
            if ("duplicate".equals(name) || "asReadOnlyBuffer".equals(name)) {
                int sourceLocal = newLocal(Type.getObjectType(owner));
                storeLocal(sourceLocal);
                loadLocal(sourceLocal);
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                mv.visitInsn(Opcodes.DUP);
                loadLocal(sourceLocal);
                mv.visitInsn(Opcodes.SWAP);
                mv.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        VARHANDLES,
                        "registerByteBufferDuplicateOrReadOnly",
                        "(Ljava/nio/ByteBuffer;Ljava/nio/ByteBuffer;)V",
                        false);
                return true;
            }
            if ("slice".equals(name) && descriptor.startsWith("()")) {
                int sourceLocal = newLocal(Type.getObjectType(owner));
                int posLocal = newLocal(Type.INT_TYPE);
                storeLocal(sourceLocal);
                loadLocal(sourceLocal);
                mv.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        VARHANDLES,
                        "captureByteBufferPosition",
                        "(Ljava/nio/ByteBuffer;)I",
                        false);
                storeLocal(posLocal);
                loadLocal(sourceLocal);
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                mv.visitInsn(Opcodes.DUP);
                loadLocal(sourceLocal);
                mv.visitInsn(Opcodes.SWAP);
                loadLocal(posLocal);
                mv.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        VARHANDLES,
                        "registerByteBufferSlice",
                        "(Ljava/nio/ByteBuffer;Ljava/nio/ByteBuffer;I)V",
                        false);
                return true;
            }
            if ("slice".equals(name) && descriptor.startsWith("(II)")) {
                int lenLocal = newLocal(Type.INT_TYPE);
                int idxLocal = newLocal(Type.INT_TYPE);
                int sourceLocal = newLocal(Type.getObjectType(owner));
                storeLocal(lenLocal);
                storeLocal(idxLocal);
                storeLocal(sourceLocal);
                loadLocal(sourceLocal);
                loadLocal(idxLocal);
                loadLocal(lenLocal);
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                mv.visitInsn(Opcodes.DUP);
                loadLocal(sourceLocal);
                mv.visitInsn(Opcodes.SWAP);
                loadLocal(idxLocal);
                mv.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        VARHANDLES,
                        "registerByteBufferSlice",
                        "(Ljava/nio/ByteBuffer;Ljava/nio/ByteBuffer;I)V",
                        false);
                return true;
            }
            if ("alignedSlice".equals(name)) {
                int unitLocal = newLocal(Type.INT_TYPE);
                int sourceLocal = newLocal(Type.getObjectType(owner));
                int posLocal = newLocal(Type.INT_TYPE);
                storeLocal(unitLocal);
                storeLocal(sourceLocal);
                loadLocal(sourceLocal);
                mv.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        VARHANDLES,
                        "captureByteBufferPosition",
                        "(Ljava/nio/ByteBuffer;)I",
                        false);
                storeLocal(posLocal);
                loadLocal(sourceLocal);
                loadLocal(unitLocal);
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                mv.visitInsn(Opcodes.DUP);
                loadLocal(sourceLocal);
                mv.visitInsn(Opcodes.SWAP);
                loadLocal(posLocal);
                loadLocal(unitLocal);
                mv.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        VARHANDLES,
                        "registerByteBufferAlignedSlice",
                        "(Ljava/nio/ByteBuffer;Ljava/nio/ByteBuffer;II)V",
                        false);
                return true;
            }
            return false;
        }

        private static boolean isVarHandleReadMethod(String name) {
            return "get".equals(name)
                    || "getVolatile".equals(name)
                    || "getAcquire".equals(name)
                    || "getOpaque".equals(name)
                    || "getPlain".equals(name);
        }

        private boolean tryEmitVarHandleStaticUndoInClinit(
                int opcode,
                String owner,
                String name,
                String descriptor,
                boolean isInterface
        ) {
            if (opcode != Opcodes.INVOKEVIRTUAL
                    || !VARHANDLE_OWNER.equals(owner)
                    || !VARHANDLE_METHODS.contains(name)
                    || isVarHandleReadMethod(name)) {
                return false;
            }
            if (enclosing.computeMaxsMode) {
                throw new RequiresComputeFramesException();
            }
            Type[] argTypes = Type.getArgumentTypes(descriptor);
            int[] args = new int[argTypes.length];
            for (int i = args.length - 1; i >= 0; i--) {
                args[i] = newLocal(argTypes[i]);
                storeLocal(args[i]);
            }
            int handle = newLocal(Type.getObjectType(owner));
            storeLocal(handle);
            loadLocal(handle);
            super.visitMethodInsn(Opcodes.INVOKESTATIC, VARHANDLES, "onBeforeWrite",
                    "(Ljava/lang/Object;)V", false);
            loadLocal(handle);
            for (int arg : args) {
                loadLocal(arg);
            }
            super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
            return true;
        }

        private boolean tryRewriteVarHandle(
                int opcode,
                String owner,
                String name,
                String descriptor,
                boolean isInterface
        ) {
            if (opcode == Opcodes.INVOKESTATIC
                    && VARHANDLE_OWNER.equals(owner)
                    && "()V".equals(descriptor)
                    && VARHANDLE_FENCE_METHODS.contains(name)) {
                super.visitLdcInsn(name);
                pushFileLine();
                super.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        HOOKS,
                        "varHandleFence",
                        "(Ljava/lang/String;Ljava/lang/String;I)V",
                        false
                );
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                return true;
            }
            if (opcode != Opcodes.INVOKEVIRTUAL
                    || !VARHANDLE_OWNER.equals(owner)
                    || !VARHANDLE_METHODS.contains(name)) {
                return false;
            }
            if (isInit && !methodEntered) {
                if (!isVarHandleReadMethod(name)) {
                    super.visitLdcInsn(name);
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, VARHANDLES, "onBeforePreSuperWrite",
                            "(Ljava/lang/String;)V", false);
                }
                super.visitLdcInsn(owner);
                super.visitLdcInsn(name);
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onVarHandleAccess",
                        "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;I)V", false);
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                return true;
            }
            if (enclosing.computeMaxsMode) {
                throw new RequiresComputeFramesException();
            }

            Type[] argTypes = Type.getArgumentTypes(descriptor);
            Type retType = Type.getReturnType(descriptor);

            boolean voidReturn = retType.getSort() == Type.VOID;
            boolean weak = name.startsWith("weakCompareAndSet") && retType.equals(Type.BOOLEAN_TYPE);
            boolean exchange = name.startsWith("compareAndExchange");
            boolean cas = name.startsWith("weakCompareAndSet") || "compareAndSet".equals(name);
            boolean update = name.startsWith("getAnd");
            boolean write = name.startsWith("set");
            boolean read = !write && !cas && !exchange && !update;
            boolean acquireHb = !write && !name.endsWith("Opaque") && !name.endsWith("Plain")
                    && !name.endsWith("Release") && !"get".equals(name);
            boolean releaseHb = !read && !name.endsWith("Opaque") && !name.endsWith("Plain")
                    && !name.endsWith("Acquire") && !"set".equals(name);
            int coordinates = argTypes.length - (read ? 0 : cas || exchange ? 2 : 1);

            Type operandType = (!read && argTypes.length > 0) ? argTypes[argTypes.length - 1] : null;
            boolean isBitwiseUpdate = update && name.startsWith("getAndBitwise");
            boolean isAddUpdate = update && name.startsWith("getAndAdd");
            boolean unsupportedMathOp =
                    (isBitwiseUpdate && operandType != null
                            && (operandType.getSort() == Type.FLOAT || operandType.getSort() == Type.DOUBLE))
                    || (isAddUpdate && operandType != null && operandType.getSort() == Type.BOOLEAN);

            // A1:BC-12: the target-aware path is emitted whatever the transform-time staleReads flag; the runtime
            // guard (RewindVarHandles.tracking: stale reads or race detection, both per session) selects it.
            // N-JVM-03: unsupported float/double bitwise and boolean-add combinations stay untouched so runtime throws cleanly.
            // N-JVM-04: void-return calls (discarded witness) are instrumented so HB and write tracking still run.
            boolean instrument = coordinates >= 0
                    && !unsupportedMathOp
                    && (!cas || voidReturn || retType.equals(Type.BOOLEAN_TYPE))
                    && (!read || voidReturn || isSupportedVarHandleStaleType(retType));
            if (!instrument && !weak && read) {
                super.visitLdcInsn(owner);
                super.visitLdcInsn(name);
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onVarHandleAccess",
                        "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;I)V", false);
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                return true;
            }
            int[] args = new int[argTypes.length];
            for (int i = args.length - 1; i >= 0; i--) {
                args[i] = newLocal(argTypes[i]);
                storeLocal(args[i]);
            }
            int handle = newLocal(Type.getObjectType(owner));
            storeLocal(handle);
            if (!read && !unsupportedMathOp) {
                loadLocal(handle);
                super.visitMethodInsn(Opcodes.INVOKESTATIC, VARHANDLES, "onBeforeWrite",
                        "(Ljava/lang/Object;)V", false);
            }
            Label normal = new Label();
            Label done = new Label();
            if (instrument) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, VARHANDLES, "tracking", "()Z", false);
                super.visitJumpInsn(Opcodes.IFEQ, normal);
                if (!weak) {
                    // Yield BEFORE the real VarHandle access (and before captureOld/captureNative) so
                    // post-access HB clock merges and write records run atomically with the real access.
                    super.visitLdcInsn(owner);
                    super.visitLdcInsn(name);
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onVarHandleAccess",
                            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;I)V", false);
                }
                // Location = (handle, first reference coordinate, second coordinate boxed): A1:BC-11.
                int c0 = (coordinates == 1 || coordinates == 2) && isReference(argTypes[0]) ? args[0] : -1;
                int c1 = coordinates == 2 ? args[1]
                        : (coordinates == 1 && !isReference(argTypes[0]) ? args[0] : -1);
                Type c1Type = coordinates == 2 ? argTypes[1]
                        : (coordinates == 1 && !isReference(argTypes[0]) ? argTypes[0] : null);
                boolean needFastUpdateMath = update
                        && !voidReturn
                        && !name.startsWith("getAndSet")
                        && operandType != null
                        && !isReference(operandType)
                        && operandType.equals(retType)
                        && ((isAddUpdate && isVarHandleAddMathType(operandType))
                                || (isBitwiseUpdate && isVarHandleBitwiseMathType(operandType)));
                boolean needFastGetAndSet = update
                        && !voidReturn
                        && name.startsWith("getAndSet")
                        && operandType != null
                        && !isReference(operandType)
                        && operandType.equals(retType);
                boolean needNativePreOp =
                        (cas && voidReturn)
                        || (exchange && (voidReturn || isReference(retType)
                                || retType.getSort() == Type.FLOAT
                                || retType.getSort() == Type.DOUBLE
                                || !retType.equals(argTypes[coordinates])))
                        || (update && (voidReturn || (!needFastGetAndSet && !needFastUpdateMath)));
                int oldVal = -1;
                if (write || needNativePreOp) {
                    // A1:BC-06 / N-JVM-04 / N-JVM-07: read native value directly without guessing a call descriptor.
                    oldVal = newLocal(Type.getType(Object.class));
                    loadLocal(handle);
                    pushVarHandleCoordinates(c0, c1, c1Type);
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            VARHANDLES,
                            write ? "captureOld" : "captureNative",
                            "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
                            false
                    );
                    storeLocal(oldVal);
                }
                loadLocal(handle);
                for (int arg : args) loadLocal(arg);
                if (weak) emitWeakCasOrInvoke(opcode, owner, name, descriptor, isInterface, handle, args, argTypes);
                else super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);

                int result = -1;
                if (!write && !voidReturn) {
                    result = newLocal(retType);
                    storeLocal(result);
                }
                if (!write && (read || acquireHb)) {
                    loadLocal(handle);
                    pushVarHandleCoordinates(c0, c1, c1Type);
                    if (voidReturn) {
                        if (read || oldVal < 0) {
                            super.visitFieldInsn(
                                    Opcodes.GETSTATIC,
                                    "dev/rewind/rt/RewindScheduler",
                                    "UNKNOWN_OLD_VALUE",
                                    "Ljava/lang/Object;"
                            );
                        } else {
                            loadLocal(oldVal);
                        }
                    } else {
                        loadLocal(result);
                        if (!read) box(retType);
                    }
                    super.visitLdcInsn(name);
                    push(acquireHb);
                    pushFileLine();
                    emitVarHandleMaybeStaleCall((read && !voidReturn) ? retType : Type.getType(Object.class));
                    // An atomic operation or void-return read has no value for the caller to consume.
                    if (!read || voidReturn) pop();
                }
                if (!read) {
                    int witnessBoxed = -1;
                    if (!write && !voidReturn && (exchange || (update && !needFastGetAndSet && !needFastUpdateMath))) {
                        witnessBoxed = newLocal(Type.getType(Object.class));
                        loadLocal(result);
                        box(retType);
                        storeLocal(witnessBoxed);
                    }
                    Label skipWrite = new Label();
                    if (cas && !voidReturn) {
                        loadLocal(result);
                        ifZCmp(EQ, skipWrite);
                    } else if (cas || exchange) {
                        if (!voidReturn && !isReference(retType)
                                && !needNativePreOp
                                && retType.equals(argTypes[coordinates])) {
                            jumpIfExchangeOutcome(retType, result, args[coordinates], false, skipWrite);
                        } else {
                            loadLocal(handle);
                            if (witnessBoxed >= 0) {
                                loadLocal(witnessBoxed);
                            } else {
                                super.visitFieldInsn(
                                        Opcodes.GETSTATIC,
                                        "dev/rewind/rt/RewindScheduler",
                                        "UNKNOWN_OLD_VALUE",
                                        "Ljava/lang/Object;"
                                );
                            }
                            if (oldVal >= 0) {
                                loadLocal(oldVal);
                            } else {
                                super.visitFieldInsn(
                                        Opcodes.GETSTATIC,
                                        "dev/rewind/rt/RewindScheduler",
                                        "UNKNOWN_OLD_VALUE",
                                        "Ljava/lang/Object;"
                                );
                            }
                            loadLocal(args[coordinates]);
                            box(argTypes[coordinates]);
                            super.visitMethodInsn(
                                    Opcodes.INVOKESTATIC,
                                    VARHANDLES,
                                    "varHandleExchangeSucceeded",
                                    "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;)Z",
                                    false
                            );
                            ifZCmp(EQ, skipWrite);
                        }
                    }
                    int resolvedOldLocal = -1;
                    if ((exchange && needNativePreOp) || (update && !needFastGetAndSet && !needFastUpdateMath)) {
                        resolvedOldLocal = newLocal(Type.getType(Object.class));
                        loadLocal(handle);
                        if (oldVal >= 0) {
                            loadLocal(oldVal);
                        } else {
                            super.visitFieldInsn(
                                    Opcodes.GETSTATIC,
                                    "dev/rewind/rt/RewindScheduler",
                                    "UNKNOWN_OLD_VALUE",
                                    "Ljava/lang/Object;"
                            );
                        }
                        if (witnessBoxed >= 0) {
                            loadLocal(witnessBoxed);
                        } else {
                            super.visitFieldInsn(
                                    Opcodes.GETSTATIC,
                                    "dev/rewind/rt/RewindScheduler",
                                    "UNKNOWN_OLD_VALUE",
                                    "Ljava/lang/Object;"
                            );
                        }
                        super.visitMethodInsn(
                                Opcodes.INVOKESTATIC,
                                VARHANDLES,
                                "resolveOldValue",
                                "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
                                false
                        );
                        storeLocal(resolvedOldLocal);
                    }
                    loadLocal(handle);
                    pushVarHandleCoordinates(c0, c1, c1Type);
                    if (write) {
                        loadLocal(oldVal);
                    } else if (cas) {
                        if (oldVal >= 0) {
                            loadLocal(oldVal);
                        } else {
                            loadLocal(args[coordinates]);
                            box(argTypes[coordinates]);
                        }
                    } else if (resolvedOldLocal >= 0) {
                        loadLocal(resolvedOldLocal);
                    } else {
                        loadLocal(result);
                        box(retType);
                    }
                    int last = args.length - 1;
                    Type value = argTypes[last];
                    if (needFastUpdateMath) {
                        loadLocal(result);
                        loadLocal(args[last]);
                        int operation = isAddUpdate ? ADD
                                : name.startsWith("getAndBitwiseAnd") ? AND
                                : name.startsWith("getAndBitwiseOr") ? OR : XOR;
                        math(operation, value.equals(Type.BOOLEAN_TYPE) ? Type.INT_TYPE : value);
                        if (value.equals(Type.BYTE_TYPE) || value.equals(Type.SHORT_TYPE)
                                || value.equals(Type.CHAR_TYPE)) {
                            cast(Type.INT_TYPE, value);
                        }
                        box(value);
                    } else if (update && !needFastGetAndSet) {
                        loadLocal(handle);
                        super.visitLdcInsn(name);
                        pushVarHandleCoordinates(c0, c1, c1Type);
                        loadLocal(resolvedOldLocal);
                        loadLocal(args[last]);
                        box(value);
                        super.visitMethodInsn(
                                Opcodes.INVOKESTATIC,
                                VARHANDLES,
                                "computeUpdateNewValue",
                                "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
                                false
                        );
                    } else {
                        loadLocal(handle);
                        loadLocal(args[last]);
                        box(value);
                        super.visitMethodInsn(
                                Opcodes.INVOKESTATIC,
                                VARHANDLES,
                                "normalizeValue",
                                "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
                                false
                        );
                    }
                    super.visitLdcInsn(name);
                    push(releaseHb);
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, VARHANDLES, "varHandleRecordWrite",
                            "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;ZLjava/lang/String;I)V",
                            false);
                    mark(skipWrite);
                    if (!write && !voidReturn) loadLocal(result);
                }
                goTo(done);
                mark(normal);
            }
            loadLocal(handle);
            for (int arg : args) loadLocal(arg);
            if (weak) {
                emitWeakCasOrInvoke(opcode, owner, name, descriptor, isInterface, handle, args, argTypes);
            } else {
                super.visitLdcInsn(owner);
                super.visitLdcInsn(name);
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onVarHandleAccess",
                        "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;I)V", false);
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
            }
            if (instrument) mark(done);
            return true;
        }

        private static boolean isVarHandleAddMathType(Type t) {
            int s = t.getSort();
            return s == Type.BYTE || s == Type.SHORT || s == Type.CHAR
                    || s == Type.INT || s == Type.LONG || s == Type.FLOAT || s == Type.DOUBLE;
        }

        private static boolean isVarHandleBitwiseMathType(Type t) {
            int s = t.getSort();
            return s == Type.BYTE || s == Type.SHORT || s == Type.CHAR
                    || s == Type.INT || s == Type.LONG || s == Type.BOOLEAN;
        }

        private void jumpIfExchangeOutcome(
                Type valueType,
                int witnessLocal,
                int expectedLocal,
                boolean jumpIfEqual,
                Label target
        ) {
            jumpIfExchangeOutcome(this, mv, valueType, witnessLocal, expectedLocal, jumpIfEqual, target);
        }

        private static void jumpIfExchangeOutcome(
                org.objectweb.asm.commons.GeneratorAdapter ga,
                MethodVisitor outMv,
                Type valueType,
                int witnessLocal,
                int expectedLocal,
                boolean jumpIfEqual,
                Label target
        ) {
            if (valueType.getSort() == Type.FLOAT) {
                ga.loadLocal(witnessLocal);
                ga.loadLocal(expectedLocal);
                outMv.visitMethodInsn(Opcodes.INVOKESTATIC, VARHANDLES, "floatBitsEqual", "(FF)Z", false);
                ga.ifZCmp(jumpIfEqual ? NE : EQ, target);
                return;
            }
            if (valueType.getSort() == Type.DOUBLE) {
                ga.loadLocal(witnessLocal);
                ga.loadLocal(expectedLocal);
                outMv.visitMethodInsn(Opcodes.INVOKESTATIC, VARHANDLES, "doubleBitsEqual", "(DD)Z", false);
                ga.ifZCmp(jumpIfEqual ? NE : EQ, target);
                return;
            }
            ga.loadLocal(witnessLocal);
            ga.loadLocal(expectedLocal);
            ga.ifCmp(valueType, jumpIfEqual ? EQ : NE, target);
        }

        private static boolean isReference(Type type) {
            return type.getSort() == Type.OBJECT || type.getSort() == Type.ARRAY;
        }

        private static boolean isSupportedVarHandleStaleType(Type retType) {
            int sort = retType.getSort();
            return sort == Type.INT
                    || sort == Type.LONG
                    || sort == Type.BOOLEAN
                    || sort == Type.FLOAT
                    || sort == Type.DOUBLE
                    || sort == Type.BYTE
                    || sort == Type.SHORT
                    || sort == Type.CHAR
                    || sort == Type.OBJECT
                    || sort == Type.ARRAY;
        }

        /** Pushes (first reference coordinate or null, second coordinate boxed or null) for RewindVarHandles. */
        private void pushVarHandleCoordinates(int c0, int c1, Type c1Type) {
            if (c0 >= 0) {
                loadLocal(c0);
            } else {
                super.visitInsn(Opcodes.ACONST_NULL);
            }
            if (c1 >= 0) {
                loadLocal(c1);
                box(c1Type);
            } else {
                super.visitInsn(Opcodes.ACONST_NULL);
            }
        }

        private void emitVarHandleMaybeStaleCall(Type retType) {
            switch (retType.getSort()) {
                case Type.INT:
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            VARHANDLES,
                            "varHandleMaybeStaleInt",
                            "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;ILjava/lang/String;ZLjava/lang/String;I)I",
                            false
                    );
                    break;
                case Type.LONG:
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            VARHANDLES,
                            "varHandleMaybeStaleLong",
                            "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;JLjava/lang/String;ZLjava/lang/String;I)J",
                            false
                    );
                    break;
                case Type.BOOLEAN:
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            VARHANDLES,
                            "varHandleMaybeStaleBoolean",
                            "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;ZLjava/lang/String;ZLjava/lang/String;I)Z",
                            false
                    );
                    break;
                case Type.BYTE:
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            VARHANDLES,
                            "varHandleMaybeStaleByte",
                            "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;BLjava/lang/String;ZLjava/lang/String;I)B",
                            false
                    );
                    break;
                case Type.SHORT:
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            VARHANDLES,
                            "varHandleMaybeStaleShort",
                            "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;SLjava/lang/String;ZLjava/lang/String;I)S",
                            false
                    );
                    break;
                case Type.CHAR:
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            VARHANDLES,
                            "varHandleMaybeStaleChar",
                            "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;CLjava/lang/String;ZLjava/lang/String;I)C",
                            false
                    );
                    break;
                case Type.FLOAT:
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            VARHANDLES,
                            "varHandleMaybeStaleFloat",
                            "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;FLjava/lang/String;ZLjava/lang/String;I)F",
                            false
                    );
                    break;
                case Type.DOUBLE:
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            VARHANDLES,
                            "varHandleMaybeStaleDouble",
                            "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;DLjava/lang/String;ZLjava/lang/String;I)D",
                            false
                    );
                    break;
                default:
                    if ((classVersion & 0xFFFF) >= Opcodes.V1_5
                            && (retType.getSort() == Type.ARRAY
                                    || (retType.getSort() == Type.OBJECT
                                            && !"java/lang/Object".equals(retType.getInternalName())))) {
                        super.visitLdcInsn(retType);
                        super.visitMethodInsn(
                                Opcodes.INVOKESTATIC,
                                VARHANDLES,
                                "varHandleMaybeStaleObject",
                                "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;ZLjava/lang/String;ILjava/lang/Class;)Ljava/lang/Object;",
                                false
                        );
                    } else {
                        super.visitMethodInsn(
                                Opcodes.INVOKESTATIC,
                                VARHANDLES,
                                "varHandleMaybeStaleObject",
                                "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;ZLjava/lang/String;I)Ljava/lang/Object;",
                                false
                        );
                    }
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
            return isSubclassOf(owner, PARALLEL_STREAM_COLLECTION_OWNERS);
        }

        private void tryEmitJniObserverHook(int opcode, String owner, String name, String descriptor) {
            if (!dev.rewind.rt.RewindJniObserver.isEnabled() || owner == null || isRewindInternal(owner)) {
                return;
            }
            if (opcode == Opcodes.INVOKESTATIC
                    && "java/lang/System".equals(owner)
                    && ("load".equals(name) || "loadLibrary".equals(name))
                    && "(Ljava/lang/String;)V".equals(descriptor)) {
                String file = (sourceFile != null && !sourceFile.isEmpty()) ? sourceFile : "unknown";
                String loc = file + ":" + currentLine;
                super.visitInsn(Opcodes.DUP);
                super.visitLdcInsn("System." + name);
                super.visitInsn(Opcodes.SWAP);
                super.visitLdcInsn(loc);
                super.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        JNI_OBSERVER,
                        "onLibraryLoad",
                        "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
                        false
                );
                return;
            }
            if (opcode == Opcodes.INVOKEVIRTUAL
                    && "java/lang/Runtime".equals(owner)
                    && ("load".equals(name) || "loadLibrary".equals(name))
                    && "(Ljava/lang/String;)V".equals(descriptor)) {
                String file = (sourceFile != null && !sourceFile.isEmpty()) ? sourceFile : "unknown";
                String loc = file + ":" + currentLine;
                super.visitInsn(Opcodes.DUP);
                super.visitLdcInsn("Runtime." + name);
                super.visitInsn(Opcodes.SWAP);
                super.visitLdcInsn(loc);
                super.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        JNI_OBSERVER,
                        "onLibraryLoad",
                        "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
                        false
                );
                return;
            }
            String category = jniNativeCategory(owner, name, descriptor);
            if (category != null) {
                String file = (sourceFile != null && !sourceFile.isEmpty()) ? sourceFile : "unknown";
                String loc = file + ":" + currentLine;
                super.visitLdcInsn(category);
                super.visitLdcInsn(owner);
                super.visitLdcInsn(name);
                super.visitLdcInsn(descriptor);
                super.visitLdcInsn(loc);
                super.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        JNI_OBSERVER,
                        "onNativeBoundary",
                        "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
                        false
                );
            }
        }

        private static String jniNativeCategory(String owner, String name, String descriptor) {
            if ("sun/misc/Unsafe".equals(owner) || "jdk/internal/misc/Unsafe".equals(owner)) {
                return "unsafe";
            }
            if ("java/io/FileDescriptor".equals(owner)) {
                return "file_descriptor";
            }
            if ("java/lang/ProcessBuilder".equals(owner)) {
                return "process";
            }
            if ("java/net/Socket".equals(owner)
                    || "java/net/ServerSocket".equals(owner)
                    || "java/nio/channels/SocketChannel".equals(owner)
                    || "java/nio/channels/ServerSocketChannel".equals(owner)) {
                return "socket";
            }
            if (dev.rewind.rt.RewindJniObserver.isDeclaredNative(owner, name, descriptor)) {
                return "user_native";
            }
            return null;
        }

        private String resolveAtomicFamily(String owner) {
            if (owner == null) {
                return null;
            }
            if (ATOMIC_OWNERS.contains(owner)) {
                return owner;
            }
            String cur = owner;
            Set<String> visited = new HashSet<>();
            for (int depth = 0; cur != null && !"java/lang/Object".equals(cur) && depth < 32 && visited.add(cur); depth++) {
                if (ATOMIC_OWNERS.contains(cur)) {
                    return cur;
                }
                TypeInfo info = readTypeInfo(loader, cur);
                if (info == null) {
                    return null;
                }
                cur = info.superName;
            }
            return null;
        }

        private boolean isSubclassOf(String owner, String targetBase) {
            return isAssignableType(loader, owner, targetBase);
        }

        private boolean isSubclassOf(String owner, Set<String> targets) {
            return matchesHierarchy(owner, targets, new HashSet<String>());
        }

        private boolean matchesHierarchy(String owner, Set<String> targets, Set<String> visited) {
            if (owner == null || !visited.add(owner)) return false;
            if (targets.contains(owner)) return true;
            TypeInfo info = readTypeInfo(loader, owner);
            if (info == null) return false;
            if (matchesHierarchy(info.superName, targets, visited)) return true;
            for (String iface : info.interfaces) {
                if (matchesHierarchy(iface, targets, visited)) return true;
            }
            return false;
        }

        private boolean receiverMatchesSpec(String owner, HookSpec spec) {
            return spec != null && (spec.requiredReceiverType == null
                    || "java/lang/Object".equals(spec.requiredReceiverType)
                    || isSubclassOf(owner, spec.requiredReceiverType));
        }

        private static boolean isExcludedCollectionOwner(String owner) {
            return owner == null
                    || owner.startsWith("com/fasterxml/jackson/")
                    || owner.startsWith("com/google/protobuf/")
                    || owner.startsWith("scala/");
        }

        private void emitCollectionHookSpec(HookSpec spec) {
            pushFileLine();
            super.visitMethodInsn(Opcodes.INVOKESTATIC, spec.owner, spec.method, spec.descriptor, false);
            if (spec.checkcast != null) {
                super.visitTypeInsn(Opcodes.CHECKCAST, spec.checkcast);
            }
        }

        private boolean tryRewriteUnsafeMemoryOp(
                int opcode,
                String owner,
                String name,
                String descriptor,
                boolean isInterface
        ) {
            if (isClinit || (isInit && !methodEntered)
                    || opcode != Opcodes.INVOKEVIRTUAL
                    || owner == null || name == null || descriptor == null
                    || (!"sun/misc/Unsafe".equals(owner) && !"jdk/internal/misc/Unsafe".equals(owner))) {
                return false;
            }
            Type[] argTypes = Type.getArgumentTypes(descriptor);
            if (argTypes.length < 2
                    || !"Ljava/lang/Object;".equals(argTypes[0].getDescriptor())
                    || argTypes[1].getSort() != Type.LONG) {
                return false;
            }
            Type retType = Type.getReturnType(descriptor);
            boolean isBooleanCas = argTypes.length >= 4
                    && retType.getSort() == Type.BOOLEAN
                    && ("compareAndSwapObject".equals(name)
                            || "compareAndSwapInt".equals(name)
                            || "compareAndSwapLong".equals(name)
                            || name.startsWith("compareAndSet")
                            || name.startsWith("weakCompareAndSet"));
            boolean isExchangeCas = !isBooleanCas
                    && argTypes.length >= 4
                    && name.startsWith("compareAndExchange")
                    && retType.equals(argTypes[2]);
            boolean isRmw = !isBooleanCas && !isExchangeCas
                    && argTypes.length >= 3
                    && retType.getSort() != Type.VOID
                    && (name.startsWith("getAndAdd")
                            || name.startsWith("getAndSet")
                            || name.startsWith("getAndBitwise"));
            boolean isVolatileLoad = !isBooleanCas && !isExchangeCas && !isRmw
                    && argTypes.length == 2
                    && retType.getSort() != Type.VOID
                    && name.startsWith("get")
                    && (name.endsWith("Volatile") || name.endsWith("Acquire"));
            boolean isVolatileStore = !isBooleanCas && !isExchangeCas && !isRmw && !isVolatileLoad
                    && argTypes.length == 3
                    && retType.getSort() == Type.VOID
                    && ((name.startsWith("put") && (name.endsWith("Volatile") || name.endsWith("Release")))
                            || name.startsWith("putOrdered"));
            if (!isBooleanCas && !isExchangeCas && !isRmw && !isVolatileLoad && !isVolatileStore) {
                return false;
            }
            if (isExchangeCas && enclosing.computeMaxsMode) {
                throw new RequiresComputeFramesException();
            }
            int[] argLocals = new int[argTypes.length];
            for (int i = argTypes.length - 1; i >= 0; i--) {
                argLocals[i] = newLocal(argTypes[i]);
                storeLocal(argLocals[i]);
            }
            int unsafeLocal = newLocal(Type.getObjectType(owner));
            storeLocal(unsafeLocal);
            loadLocal(argLocals[0]);
            loadLocal(argLocals[1]);
            super.visitLdcInsn(name);
            pushFileLine();
            super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onUnsafeAccessBefore",
                    "(Ljava/lang/Object;JLjava/lang/String;Ljava/lang/String;I)V", false);
            loadLocal(unsafeLocal);
            for (int i = 0; i < argLocals.length; i++) {
                loadLocal(argLocals[i]);
            }
            super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
            if (isBooleanCas) {
                int witnessLocal = newLocal(Type.BOOLEAN_TYPE);
                super.visitInsn(Opcodes.DUP);
                storeLocal(witnessLocal);
                loadLocal(argLocals[0]);
                loadLocal(argLocals[1]);
                super.visitLdcInsn(name);
                loadLocal(witnessLocal);
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onUnsafeAccessAfter",
                        "(Ljava/lang/Object;JLjava/lang/String;Z)V", false);
            } else if (isExchangeCas) {
                int witnessLocal = newLocal(retType);
                super.visitInsn(retType.getSize() == 2 ? Opcodes.DUP2 : Opcodes.DUP);
                storeLocal(witnessLocal);
                loadLocal(argLocals[0]);
                loadLocal(argLocals[1]);
                super.visitLdcInsn(name);
                Label equal = new Label();
                Label done = new Label();
                jumpIfExchangeOutcome(retType, witnessLocal, argLocals[2], true, equal);
                push(false);
                goTo(done);
                mark(equal);
                push(true);
                mark(done);
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onUnsafeAccessAfter",
                        "(Ljava/lang/Object;JLjava/lang/String;Z)V", false);
            } else {
                int retLocal = -1;
                if (retType.getSort() != Type.VOID) {
                    retLocal = newLocal(retType);
                    storeLocal(retLocal);
                }
                loadLocal(argLocals[0]);
                loadLocal(argLocals[1]);
                super.visitLdcInsn(name);
                push(true);
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onUnsafeAccessAfter",
                        "(Ljava/lang/Object;JLjava/lang/String;Z)V", false);
                if (retLocal >= 0) {
                    loadLocal(retLocal);
                }
            }
            return true;
        }

        private boolean tryEmitReflectiveInvalidationHook(
                int opcode,
                String owner,
                String name,
                String descriptor,
                boolean isInterface
        ) {
            if (opcode != Opcodes.INVOKEVIRTUAL || owner == null || name == null || descriptor == null) {
                return false;
            }
            // Emit auxiliary hook ops directly to mv (keeping AdviceAdapter's pre-super stackFrame
            // matched to the original call) so constructors before super()/this() stay valid.
            if ("java/lang/reflect/Field".equals(owner)) {
                if ("setAccessible".equals(name) && "(Z)V".equals(descriptor)) {
                    mv.visitInsn(Opcodes.DUP2);
                    mv.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            HOOKS,
                            "onFieldSetAccessible",
                            "(Ljava/lang/reflect/Field;Z)V",
                            false
                    );
                    return false;
                }
                if (isFieldReflectiveSetMethod(name, descriptor)) {
                    Type[] args = Type.getArgumentTypes(descriptor);
                    int valLocal = newLocal(args[1]);
                    int targetLocal = newLocal(Type.getType(Object.class));
                    int fieldLocal = newLocal(Type.getObjectType("java/lang/reflect/Field"));
                    int deferLocal = newLocal(Type.BOOLEAN_TYPE);
                    storeLocal(valLocal);
                    storeLocal(targetLocal);
                    mv.visitInsn(Opcodes.DUP);
                    storeLocal(fieldLocal);
                    loadLocal(targetLocal);
                    pushFileLineToMv();
                    mv.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            HOOKS,
                            "onReflectiveFieldWriteBefore",
                            "(Ljava/lang/reflect/Field;Ljava/lang/Object;Ljava/lang/String;I)Z",
                            false
                    );
                    storeLocal(deferLocal);
                    loadLocal(fieldLocal);
                    loadLocal(targetLocal);
                    loadLocal(valLocal);
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                    loadLocal(deferLocal);
                    loadLocal(fieldLocal);
                    loadLocal(targetLocal);
                    pushFileLineToMv();
                    mv.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            HOOKS,
                            "onReflectiveFieldWriteAfter",
                            "(ZLjava/lang/reflect/Field;Ljava/lang/Object;Ljava/lang/String;I)V",
                            false
                    );
                    return true;
                }
                return false;
            }
            if ("java/lang/invoke/MethodHandles$Lookup".equals(owner)) {
                if ("findStaticSetter".equals(name)
                        && "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/MethodHandle;".equals(descriptor)) {
                    int typeLocal = newLocal(Type.getType(Class.class));
                    int nameLocal = newLocal(Type.getType(String.class));
                    int refcLocal = newLocal(Type.getType(Class.class));
                    storeLocal(typeLocal);
                    storeLocal(nameLocal);
                    storeLocal(refcLocal);
                    loadLocal(refcLocal);
                    loadLocal(nameLocal);
                    mv.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            HOOKS,
                            "onLookupFindSetter",
                            "(Ljava/lang/Class;Ljava/lang/String;)V",
                            false
                    );
                    loadLocal(refcLocal);
                    loadLocal(nameLocal);
                    loadLocal(typeLocal);
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                    loadLocal(refcLocal);
                    loadLocal(nameLocal);
                    loadLocal(typeLocal);
                    mv.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            HOOKS,
                            "onLookupFindStaticSetter",
                            "(Ljava/lang/invoke/MethodHandle;Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/MethodHandle;",
                            false
                    );
                    return true;
                }
                if (("findSetter".equals(name)
                        && "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/MethodHandle;".equals(descriptor))
                        || (("findVarHandle".equals(name) || "findStaticVarHandle".equals(name))
                        && "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/VarHandle;".equals(descriptor))) {
                    int typeLocal = newLocal(Type.getType(Class.class));
                    storeLocal(typeLocal);
                    mv.visitInsn(Opcodes.DUP2);
                    mv.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            HOOKS,
                            "onLookupFindSetter",
                            "(Ljava/lang/Class;Ljava/lang/String;)V",
                            false
                    );
                    loadLocal(typeLocal);
                    return false;
                }
                if ("unreflectSetter".equals(name)
                        && "(Ljava/lang/reflect/Field;)Ljava/lang/invoke/MethodHandle;".equals(descriptor)) {
                    int fieldLocal = newLocal(Type.getObjectType("java/lang/reflect/Field"));
                    storeLocal(fieldLocal);
                    loadLocal(fieldLocal);
                    mv.visitInsn(Opcodes.ICONST_1);
                    mv.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            HOOKS,
                            "onFieldSetAccessible",
                            "(Ljava/lang/reflect/Field;Z)V",
                            false
                    );
                    loadLocal(fieldLocal);
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                    loadLocal(fieldLocal);
                    mv.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            HOOKS,
                            "onUnreflectSetter",
                            "(Ljava/lang/invoke/MethodHandle;Ljava/lang/reflect/Field;)Ljava/lang/invoke/MethodHandle;",
                            false
                    );
                    return true;
                }
                if ("unreflectVarHandle".equals(name)
                        && "(Ljava/lang/reflect/Field;)Ljava/lang/invoke/VarHandle;".equals(descriptor)) {
                    mv.visitInsn(Opcodes.DUP);
                    mv.visitInsn(Opcodes.ICONST_1);
                    mv.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            HOOKS,
                            "onFieldSetAccessible",
                            "(Ljava/lang/reflect/Field;Z)V",
                            false
                    );
                    return false;
                }
                return false;
            }
            if ("sun/misc/Unsafe".equals(owner) || "jdk/internal/misc/Unsafe".equals(owner)) {
                if ("park".equals(name) && "(ZJ)V".equals(descriptor)) {
                    int timeLocal = newLocal(Type.LONG_TYPE);
                    storeLocal(timeLocal);
                    int absLocal = newLocal(Type.BOOLEAN_TYPE);
                    storeLocal(absLocal);
                    loadLocal(absLocal);
                    loadLocal(timeLocal);
                    super.visitLdcInsn(sourceFile + ":" + currentLine);
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            "dev/rewind/rt/RewindVirtualThreadSupport",
                            "onUnsafePark",
                            "(ZJLjava/lang/String;)V",
                            false
                    );
                    loadLocal(absLocal);
                    loadLocal(timeLocal);
                    return false;
                }
                if ("unpark".equals(name) && "(Ljava/lang/Object;)V".equals(descriptor)) {
                    super.visitInsn(Opcodes.DUP);
                    super.visitLdcInsn(sourceFile + ":" + currentLine);
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            "dev/rewind/rt/RewindVirtualThreadSupport",
                            "onUnsafeUnpark",
                            "(Ljava/lang/Object;Ljava/lang/String;)V",
                            false
                    );
                    return false;
                }
                if (isUnsafePutFieldMethod(name, descriptor)) {
                    Type[] args = Type.getArgumentTypes(descriptor);
                    int valLocal = newLocal(args[2]);
                    storeLocal(valLocal);
                    int offsetLocal = newLocal(Type.LONG_TYPE);
                    storeLocal(offsetLocal);
                    super.visitInsn(Opcodes.DUP);
                    loadLocal(offsetLocal);
                    super.visitMethodInsn(
                            Opcodes.INVOKESTATIC,
                            HOOKS,
                            "onUnsafePutField",
                            "(Ljava/lang/Object;J)V",
                            false
                    );
                    loadLocal(offsetLocal);
                    loadLocal(valLocal);
                }
            }
            return false;
        }

        private boolean isSemaphoreQueryOwner(String owner) {
            if ("java/util/concurrent/Semaphore".equals(owner) || REWIND_SEMAPHORE.equals(owner)) {
                return true;
            }
            if (owner == null || owner.isEmpty() || owner.startsWith("[")
                    || owner.startsWith("java/") || owner.startsWith("javax/")) {
                return false;
            }
            return isAssignableType(loader, owner, "java/util/concurrent/Semaphore");
        }

        private static boolean isFieldReflectiveSetMethod(String name, String descriptor) {
            if ("set".equals(name)) {
                return "(Ljava/lang/Object;Ljava/lang/Object;)V".equals(descriptor);
            }
            if ("setBoolean".equals(name)) {
                return "(Ljava/lang/Object;Z)V".equals(descriptor);
            }
            if ("setByte".equals(name)) {
                return "(Ljava/lang/Object;B)V".equals(descriptor);
            }
            if ("setChar".equals(name)) {
                return "(Ljava/lang/Object;C)V".equals(descriptor);
            }
            if ("setShort".equals(name)) {
                return "(Ljava/lang/Object;S)V".equals(descriptor);
            }
            if ("setInt".equals(name)) {
                return "(Ljava/lang/Object;I)V".equals(descriptor);
            }
            if ("setLong".equals(name)) {
                return "(Ljava/lang/Object;J)V".equals(descriptor);
            }
            if ("setFloat".equals(name)) {
                return "(Ljava/lang/Object;F)V".equals(descriptor);
            }
            if ("setDouble".equals(name)) {
                return "(Ljava/lang/Object;D)V".equals(descriptor);
            }
            return false;
        }

        private static boolean isUnsafePutFieldMethod(String name, String descriptor) {
            if (!(name.startsWith("putObject")
                    || name.startsWith("putReference")
                    || name.startsWith("putInt")
                    || name.startsWith("putLong")
                    || name.startsWith("putBoolean")
                    || name.startsWith("putByte")
                    || name.startsWith("putChar")
                    || name.startsWith("putShort")
                    || name.startsWith("putFloat")
                    || name.startsWith("putDouble"))) {
                return false;
            }
            Type[] args = Type.getArgumentTypes(descriptor);
            return args.length == 3
                    && "Ljava/lang/Object;".equals(args[0].getDescriptor())
                    && args[1].getSort() == Type.LONG
                    && Type.getReturnType(descriptor).getSort() == Type.VOID;
        }

        private boolean tryRewriteCollectionShadowLock(int opcode, String owner, String name, String descriptor) {
            if (opcode != Opcodes.INVOKEINTERFACE && opcode != Opcodes.INVOKEVIRTUAL) {
                return false;
            }
            if (methodAnalysis != null
                    && methodAnalysis.nonEscapingCollectionInsnIndices.contains(Integer.valueOf(currentRealInsnOrdinal))) {
                return false;
            }
            if (isExcludedCollectionOwner(owner)) {
                return false;
            }
            if ("java/util/ServiceLoader".equals(owner)) {
                return false;
            }
            if ("java/lang/StringBuffer".equals(owner)) {
                HookSpec spec = STRING_BUFFER_HOOKS.get(name + descriptor);
                if (spec != null && receiverMatchesSpec(owner, spec)) {
                    emitCollectionHookSpec(spec);
                    return true;
                }
                return false;
            }
            if ("java/util/Dictionary".equals(owner)) {
                HookSpec spec = DICTIONARY_HOOKS.get(name + descriptor);
                if (spec != null && receiverMatchesSpec(owner, spec)) {
                    emitCollectionHookSpec(spec);
                    return true;
                }
                return false;
            }
            if (!isSubclassOf(owner, COLLECTION_SHADOW_OWNERS)) {
                return false;
            }
            String key = name + descriptor;
            if (isSubclassOf(owner, "java/util/Stack")) {
                HookSpec spec = STACK_HOOKS.get(key);
                if (spec != null && receiverMatchesSpec(owner, spec)) {
                    emitCollectionHookSpec(spec);
                    return true;
                }
            }
            if (isSubclassOf(owner, "java/util/Vector")) {
                HookSpec spec = VECTOR_HOOKS.get(key);
                if (spec != null && receiverMatchesSpec(owner, spec)) {
                    emitCollectionHookSpec(spec);
                    return true;
                }
            }
            if (isSubclassOf(owner, "java/util/concurrent/CopyOnWriteArrayList")) {
                HookSpec spec = COW_HOOKS.get(key);
                if (spec != null && receiverMatchesSpec(owner, spec)) {
                    emitCollectionHookSpec(spec);
                    return true;
                }
            }
            if (isSubclassOf(owner, "java/util/Properties")) {
                HookSpec spec = PROPERTIES_HOOKS.get(key);
                if (spec != null && receiverMatchesSpec(owner, spec)) {
                    emitCollectionHookSpec(spec);
                    return true;
                }
            }
            if (isSubclassOf(owner, "java/util/Hashtable")) {
                HookSpec spec = HASHTABLE_HOOKS.get(key);
                if (spec != null && receiverMatchesSpec(owner, spec)) {
                    emitCollectionHookSpec(spec);
                    return true;
                }
            }
            if (isSubclassOf(owner, "java/util/concurrent/ConcurrentHashMap")) {
                HookSpec spec = CHM_HOOKS.get(key);
                if (spec != null && receiverMatchesSpec(owner, spec)) {
                    emitCollectionHookSpec(spec);
                    return true;
                }
            }
            if (isSubclassOf(owner, MAP_SHADOW_OWNERS)) {
                HookSpec spec = MAP_METHOD_HOOKS.get(key);
                if (spec != null && receiverMatchesSpec(owner, spec)) {
                    if ("merge(Ljava/lang/Object;Ljava/lang/Object;Ljava/util/function/BiFunction;)Ljava/lang/Object;".equals(key)) {
                        if (CONCRETE_UNSAFE_MAP_OWNERS.contains(owner)) {
                            pushFileLine();
                            super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "unsafeMapMerge",
                                    "(Ljava/util/Map;Ljava/lang/Object;Ljava/lang/Object;Ljava/util/function/BiFunction;Ljava/lang/String;I)Ljava/lang/Object;",
                                    false);
                            return true;
                        }
                        if ((!isInit || methodEntered)
                                && !isSubclassOf(owner, "java/util/concurrent/ConcurrentMap")
                                && !isSubclassOf(owner, "java/util/Hashtable")
                                && !isSubclassOf(owner, "java/util/Properties")) {
                            if (enclosing.computeMaxsMode) {
                                throw new RequiresComputeFramesException();
                            }
                            int fnLocal = newLocal(Type.getObjectType("java/util/function/BiFunction"));
                            int valLocal = newLocal(Type.getObjectType("java/lang/Object"));
                            int keyLocal = newLocal(Type.getObjectType("java/lang/Object"));
                            storeLocal(fnLocal);
                            storeLocal(valLocal);
                            storeLocal(keyLocal);
                            Label useUnsafe = new Label();
                            Label done = new Label();
                            super.visitInsn(Opcodes.DUP);
                            super.visitTypeInsn(Opcodes.INSTANCEOF, "java/util/HashMap");
                            super.visitJumpInsn(Opcodes.IFNE, useUnsafe);
                            super.visitInsn(Opcodes.DUP);
                            super.visitTypeInsn(Opcodes.INSTANCEOF, "java/util/TreeMap");
                            super.visitJumpInsn(Opcodes.IFNE, useUnsafe);
                            super.visitInsn(Opcodes.DUP);
                            super.visitTypeInsn(Opcodes.INSTANCEOF, "java/util/IdentityHashMap");
                            super.visitJumpInsn(Opcodes.IFNE, useUnsafe);
                            super.visitInsn(Opcodes.DUP);
                            super.visitTypeInsn(Opcodes.INSTANCEOF, "java/util/WeakHashMap");
                            super.visitJumpInsn(Opcodes.IFNE, useUnsafe);
                            loadLocal(keyLocal);
                            loadLocal(valLocal);
                            loadLocal(fnLocal);
                            emitCollectionHookSpec(spec);
                            super.visitJumpInsn(Opcodes.GOTO, done);
                            super.visitLabel(useUnsafe);
                            loadLocal(keyLocal);
                            loadLocal(valLocal);
                            loadLocal(fnLocal);
                            pushFileLine();
                            super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "unsafeMapMerge",
                                    "(Ljava/util/Map;Ljava/lang/Object;Ljava/lang/Object;Ljava/util/function/BiFunction;Ljava/lang/String;I)Ljava/lang/Object;",
                                    false);
                            super.visitLabel(done);
                            return true;
                        }
                    }
                    emitCollectionHookSpec(spec);
                    return true;
                }
            }
            if (isSubclassOf(owner, COLLECTION_ITERABLE_OWNERS)) {
                HookSpec spec = COLLECTION_METHOD_HOOKS.get(key);
                if (spec != null && receiverMatchesSpec(owner, spec)) {
                    if ("add(Ljava/lang/Object;)Z".equals(key)) {
                        if (CONCRETE_UNSAFE_COLLECTION_OWNERS.contains(owner)) {
                            pushFileLine();
                            super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "unsafeCollectionAdd",
                                    "(Ljava/util/Collection;Ljava/lang/Object;Ljava/lang/String;I)Z", false);
                            return true;
                        }
                        if (!isSubclassOf(owner, "java/util/Vector")
                                && !isSubclassOf(owner, "java/util/concurrent/CopyOnWriteArrayList")
                                && !isSubclassOf(owner, "java/util/concurrent/CopyOnWriteArraySet")) {
                            if (enclosing.computeMaxsMode) {
                                throw new RequiresComputeFramesException();
                            }
                            Label unsafePop1 = new Label();
                            Label unsafe = new Label();
                            Label done = new Label();
                            super.visitInsn(Opcodes.DUP2);
                            super.visitInsn(Opcodes.POP);
                            super.visitInsn(Opcodes.DUP);
                            super.visitTypeInsn(Opcodes.INSTANCEOF, "java/util/ArrayList");
                            super.visitJumpInsn(Opcodes.IFNE, unsafePop1);
                            super.visitInsn(Opcodes.DUP);
                            super.visitTypeInsn(Opcodes.INSTANCEOF, "java/util/HashSet");
                            super.visitJumpInsn(Opcodes.IFNE, unsafePop1);
                            super.visitInsn(Opcodes.DUP);
                            super.visitTypeInsn(Opcodes.INSTANCEOF, "java/util/LinkedList");
                            super.visitJumpInsn(Opcodes.IFNE, unsafePop1);
                            super.visitInsn(Opcodes.DUP);
                            super.visitTypeInsn(Opcodes.INSTANCEOF, "java/util/TreeSet");
                            super.visitJumpInsn(Opcodes.IFNE, unsafePop1);
                            super.visitInsn(Opcodes.DUP);
                            super.visitTypeInsn(Opcodes.INSTANCEOF, "java/util/ArrayDeque");
                            super.visitJumpInsn(Opcodes.IFNE, unsafePop1);
                            super.visitTypeInsn(Opcodes.INSTANCEOF, "java/util/PriorityQueue");
                            super.visitJumpInsn(Opcodes.IFNE, unsafe);
                            emitCollectionHookSpec(spec);
                            super.visitJumpInsn(Opcodes.GOTO, done);
                            super.visitLabel(unsafePop1);
                            super.visitInsn(Opcodes.POP);
                            super.visitLabel(unsafe);
                            pushFileLine();
                            super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "unsafeCollectionAdd",
                                    "(Ljava/util/Collection;Ljava/lang/Object;Ljava/lang/String;I)Z", false);
                            super.visitLabel(done);
                            return true;
                        }
                    }
                    emitCollectionHookSpec(spec);
                    return true;
                }
            }
            return false;
        }

        private boolean tryRewriteUnsafeStringBuilderAppend(int opcode, String owner, String name, String descriptor) {
            if (opcode != Opcodes.INVOKEVIRTUAL || !"java/lang/StringBuilder".equals(owner) || !"append".equals(name)) {
                return false;
            }
            if (methodAnalysis != null
                    && methodAnalysis.nonEscapingCollectionInsnIndices.contains(Integer.valueOf(currentRealInsnOrdinal))) {
                return false;
            }
            if ("(Ljava/lang/String;)Ljava/lang/StringBuilder;".equals(descriptor)
                    || "(Ljava/lang/CharSequence;)Ljava/lang/StringBuilder;".equals(descriptor)) {
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "unsafeStringBuilderAppend",
                        "(Ljava/lang/StringBuilder;Ljava/lang/CharSequence;Ljava/lang/String;I)Ljava/lang/StringBuilder;",
                        false);
                return true;
            }
            if ("(C)Ljava/lang/StringBuilder;".equals(descriptor)) {
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "unsafeStringBuilderAppend",
                        "(Ljava/lang/StringBuilder;CLjava/lang/String;I)Ljava/lang/StringBuilder;", false);
                return true;
            }
            if ("(Ljava/lang/Object;)Ljava/lang/StringBuilder;".equals(descriptor)) {
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "unsafeStringBuilderAppend",
                        "(Ljava/lang/StringBuilder;Ljava/lang/Object;Ljava/lang/String;I)Ljava/lang/StringBuilder;", false);
                return true;
            }
            if ("(I)Ljava/lang/StringBuilder;".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Integer", "valueOf", "(I)Ljava/lang/Integer;", false);
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "unsafeStringBuilderAppend",
                        "(Ljava/lang/StringBuilder;Ljava/lang/Object;Ljava/lang/String;I)Ljava/lang/StringBuilder;", false);
                return true;
            }
            if ("(J)Ljava/lang/StringBuilder;".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Long", "valueOf", "(J)Ljava/lang/Long;", false);
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "unsafeStringBuilderAppend",
                        "(Ljava/lang/StringBuilder;Ljava/lang/Object;Ljava/lang/String;I)Ljava/lang/StringBuilder;", false);
                return true;
            }
            if ("(Z)Ljava/lang/StringBuilder;".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Boolean", "valueOf", "(Z)Ljava/lang/Boolean;", false);
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "unsafeStringBuilderAppend",
                        "(Ljava/lang/StringBuilder;Ljava/lang/Object;Ljava/lang/String;I)Ljava/lang/StringBuilder;", false);
                return true;
            }
            if ("(F)Ljava/lang/StringBuilder;".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Float", "valueOf", "(F)Ljava/lang/Float;", false);
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "unsafeStringBuilderAppend",
                        "(Ljava/lang/StringBuilder;Ljava/lang/Object;Ljava/lang/String;I)Ljava/lang/StringBuilder;", false);
                return true;
            }
            if ("(D)Ljava/lang/StringBuilder;".equals(descriptor)) {
                super.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Double", "valueOf", "(D)Ljava/lang/Double;", false);
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "unsafeStringBuilderAppend",
                        "(Ljava/lang/StringBuilder;Ljava/lang/Object;Ljava/lang/String;I)Ljava/lang/StringBuilder;", false);
                return true;
            }
            return false;
        }

        private boolean tryRewriteUnshadowedJdkCallbacks(int opcode, String owner, String name, String descriptor) {
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/io/PrintStream".equals(owner)) {
                if ("print".equals(name) && "(Ljava/lang/Object;)V".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "printStreamPrint",
                            "(Ljava/io/PrintStream;Ljava/lang/Object;)V", false);
                    return true;
                }
                if ("println".equals(name) && "(Ljava/lang/Object;)V".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "printStreamPrintln",
                            "(Ljava/io/PrintStream;Ljava/lang/Object;)V", false);
                    return true;
                }
                if ("printf".equals(name)
                        && ("(Ljava/lang/String;[Ljava/lang/Object;)Ljava/io/PrintStream;".equals(descriptor)
                        || "(Ljava/util/Locale;Ljava/lang/String;[Ljava/lang/Object;)Ljava/io/PrintStream;".equals(descriptor))) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "printStreamPrintf",
                            "(Ljava/io/PrintStream;" + descriptor.substring(1), false);
                    return true;
                }
                if ("format".equals(name)
                        && ("(Ljava/lang/String;[Ljava/lang/Object;)Ljava/io/PrintStream;".equals(descriptor)
                        || "(Ljava/util/Locale;Ljava/lang/String;[Ljava/lang/Object;)Ljava/io/PrintStream;".equals(descriptor))) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "printStreamFormat",
                            "(Ljava/io/PrintStream;" + descriptor.substring(1), false);
                    return true;
                }
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/io/PrintWriter".equals(owner)) {
                if ("print".equals(name) && "(Ljava/lang/Object;)V".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "printWriterPrint",
                            "(Ljava/io/PrintWriter;Ljava/lang/Object;)V", false);
                    return true;
                }
                if ("println".equals(name) && "(Ljava/lang/Object;)V".equals(descriptor)) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "printWriterPrintln",
                            "(Ljava/io/PrintWriter;Ljava/lang/Object;)V", false);
                    return true;
                }
                if ("printf".equals(name)
                        && ("(Ljava/lang/String;[Ljava/lang/Object;)Ljava/io/PrintWriter;".equals(descriptor)
                        || "(Ljava/util/Locale;Ljava/lang/String;[Ljava/lang/Object;)Ljava/io/PrintWriter;".equals(descriptor))) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "printWriterPrintf",
                            "(Ljava/io/PrintWriter;" + descriptor.substring(1), false);
                    return true;
                }
                if ("format".equals(name)
                        && ("(Ljava/lang/String;[Ljava/lang/Object;)Ljava/io/PrintWriter;".equals(descriptor)
                        || "(Ljava/util/Locale;Ljava/lang/String;[Ljava/lang/Object;)Ljava/io/PrintWriter;".equals(descriptor))) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "printWriterFormat",
                            "(Ljava/io/PrintWriter;" + descriptor.substring(1), false);
                    return true;
                }
            }
            if (opcode == Opcodes.INVOKESTATIC && "java/util/Arrays".equals(owner)) {
                if ("sort".equals(name)
                        && ("([Ljava/lang/Object;)V".equals(descriptor)
                        || "([Ljava/lang/Object;II)V".equals(descriptor)
                        || "([Ljava/lang/Object;Ljava/util/Comparator;)V".equals(descriptor)
                        || "([Ljava/lang/Object;IILjava/util/Comparator;)V".equals(descriptor))) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "arraysSort", descriptor, false);
                    return true;
                }
                if ("parallelSort".equals(name)
                        && ("([Ljava/lang/Object;Ljava/util/Comparator;)V".equals(descriptor)
                        || "([Ljava/lang/Object;IILjava/util/Comparator;)V".equals(descriptor))) {
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "arraysParallelSort", descriptor, false);
                    return true;
                }
            }
            if (opcode == Opcodes.INVOKESTATIC && "java/util/Collections".equals(owner) && "sort".equals(name)) {
                if ("(Ljava/util/List;)V".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "collectionsSort",
                            "(Ljava/util/List;Ljava/lang/String;I)V", false);
                    return true;
                }
                if ("(Ljava/util/List;Ljava/util/Comparator;)V".equals(descriptor)) {
                    pushFileLine();
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "collectionsSort",
                            "(Ljava/util/List;Ljava/util/Comparator;Ljava/lang/String;I)V", false);
                    return true;
                }
            }
            return false;
        }

        private boolean tryRewriteCollectionShuffle(
                int opcode, String owner, String name, String descriptor, boolean isInterface) {
            if (opcode != Opcodes.INVOKEINTERFACE && opcode != Opcodes.INVOKEVIRTUAL) {
                return false;
            }
            if (isExcludedCollectionOwner(owner)) {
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
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "afterClassGetDeclaredMethods",
                            "([Ljava/lang/reflect/Method;)[Ljava/lang/reflect/Method;", false);
                    return true;
                }
                if ("getDeclaredFields".equals(name) && "()[Ljava/lang/reflect/Field;".equals(descriptor)) {
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "afterClassGetDeclaredFields",
                            "([Ljava/lang/reflect/Field;)[Ljava/lang/reflect/Field;", false);
                    return true;
                }
                if ("getMethods".equals(name) && "()[Ljava/lang/reflect/Method;".equals(descriptor)) {
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "afterClassGetMethods",
                            "([Ljava/lang/reflect/Method;)[Ljava/lang/reflect/Method;", false);
                    return true;
                }
                if ("getFields".equals(name) && "()[Ljava/lang/reflect/Field;".equals(descriptor)) {
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "afterClassGetFields",
                            "([Ljava/lang/reflect/Field;)[Ljava/lang/reflect/Field;", false);
                    return true;
                }
                if ("getDeclaredConstructors".equals(name)
                        && "()[Ljava/lang/reflect/Constructor;".equals(descriptor)) {
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "afterClassGetDeclaredConstructors",
                            "([Ljava/lang/reflect/Constructor;)[Ljava/lang/reflect/Constructor;", false);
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
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, JAVA9_HOOKS, "serviceLoaderStream",
                            "(Ljava/util/ServiceLoader;)Ljava/util/stream/Stream;", false);
                    return true;
                }
            }
            return false;
        }

        private boolean tryRewriteMapCheckThenAct(int opcode, String owner, String name, String descriptor) {
            if (methodAnalysis != null
                    && methodAnalysis.nonEscapingCollectionInsnIndices.contains(Integer.valueOf(currentRealInsnOrdinal))) {
                return false;
            }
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

        private static final String MONITOR_REF_DESC = "(Ljava/lang/Object;Ljava/lang/String;I)Ljava/lang/Object;";

        private MonitorPairingAnalyzer.Result monitorPairing() {
            return methodAnalysis != null ? methodAnalysis.monitorPairing : null;
        }

        private int monitorLockLocal(int site, int siteCount) {
            if (monitorLockLocals == null) {
                monitorLockLocals = new int[siteCount];
                java.util.Arrays.fill(monitorLockLocals, -1);
            }
            if (monitorLockLocals[site] < 0) {
                monitorLockLocals[site] = newLocal(Type.getObjectType("java/lang/Object"));
            }
            return monitorLockLocals[site];
        }

        /*
         * MONITORENTER/MONITOREXIT keep the physical JVM monitor (F-JVMSEM-03). Stack effects go through the
         * AdviceAdapter (super.*) except the net-zero DUP/ASTORE and ALOAD/MONITOREXIT pairs on our own locals,
         * which go straight to mv (indices from newLocal are already remapped).
         *
         * Paired site k (MonitorPairingAnalyzer):  enter: monitorEnterRef(obj); DUP; ASTORE Lk; MONITORENTER
         *   exit covered by a handler:   monitorExit(obj); ALOAD Lk; MONITOREXIT   (virtual first: a throwing
         *                                hook inside a self-covering handler range never repeats the real exit)
         *   exit not covered (kotlinc):  ALOAD Lk; MONITOREXIT; monitorExit(obj)  (keeps the hook call outside
         *                                the locked region, where HotSpot requires catch-all coverage)
         * Unpaired: enter: monitorEnterRef(obj); MONITORENTER   exit: monitorExitRef(obj); MONITOREXIT.
         */
        private void emitMonitorEnter() {
            MonitorPairingAnalyzer.Result p = monitorPairing();
            int site = -1;
            if (p != null && p.paired) {
                site = p.enterSite(currentRealInsnOrdinal);
                if (site < 0) {
                    throw new IllegalStateException("monitor pairing ordinal mismatch at " + currentRealInsnOrdinal);
                }
            }
            pushFileLine();
            super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "monitorEnterRef", MONITOR_REF_DESC, false);
            if (site >= 0) {
                int lp = monitorLockLocal(site, p.siteCount);
                mv.visitInsn(Opcodes.DUP);
                mv.visitVarInsn(Opcodes.ASTORE, lp);
            }
            super.visitInsn(Opcodes.MONITORENTER);
        }

        private void emitMonitorExit() {
            MonitorPairingAnalyzer.Result p = monitorPairing();
            if (p == null || !p.paired) {
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "monitorExitRef", MONITOR_REF_DESC, false);
                super.visitInsn(Opcodes.MONITOREXIT);
                return;
            }
            int site = p.exitSite(currentRealInsnOrdinal);
            if (site < 0) {
                throw new IllegalStateException("monitor pairing ordinal mismatch at " + currentRealInsnOrdinal);
            }
            int lp = monitorLockLocal(site, p.siteCount);
            if (p.exitCovered(currentRealInsnOrdinal)) {
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "monitorExit", "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
                mv.visitVarInsn(Opcodes.ALOAD, lp);
                mv.visitInsn(Opcodes.MONITOREXIT);
            } else {
                mv.visitVarInsn(Opcodes.ALOAD, lp);
                mv.visitInsn(Opcodes.MONITOREXIT);
                pushFileLine();
                super.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "monitorExit", "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
            }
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

        private static boolean isThreadStaticHookMethod(String name, String descriptor) {
            if ("sleep".equals(name)) {
                return "(J)V".equals(descriptor)
                        || "(JI)V".equals(descriptor)
                        || "(Ljava/time/Duration;)V".equals(descriptor);
            }
            if ("yield".equals(name) || "onSpinWait".equals(name)) {
                return "()V".equals(descriptor);
            }
            if ("holdsLock".equals(name)) {
                return "(Ljava/lang/Object;)Z".equals(descriptor);
            }
            if ("interrupted".equals(name)) {
                return "()Z".equals(descriptor);
            }
            if ("startVirtualThread".equals(name)) {
                return "(Ljava/lang/Runnable;)Ljava/lang/Thread;".equals(descriptor);
            }
            return false;
        }

        private static boolean isFutureGetDescriptor(String descriptor) {
            return "()Ljava/lang/Object;".equals(descriptor)
                    || "(JLjava/util/concurrent/TimeUnit;)Ljava/lang/Object;".equals(descriptor);
        }

        /**
         * A1:BC-17: is {@code owner} a subtype of {@code java.util.concurrent.Future} outside the fixed JDK owner sets
         * (a FutureTask subclass, a custom Future interface, ...)? Its {@code get()} then overrides Future.get, and
         * the hook keeps an overriding implementation's semantics (it calls it as-is). A hierarchy that cannot be
         * read is left untouched and recorded as a coverage gap.
         */
        private boolean isFutureSubtypeOwner(String owner) {
            if (owner == null || owner.startsWith("[") || owner.startsWith("dev/rewind/rt/")
                    || FUTURE_INTERFACE_OWNERS.contains(owner) || FUTURE_CONCRETE_OWNERS.contains(owner)) {
                return false;
            }
            java.util.ArrayDeque<String> queue = new java.util.ArrayDeque<String>();
            java.util.HashSet<String> visited = new java.util.HashSet<String>();
            queue.add(owner);
            visited.add(owner);
            boolean unknown = false;
            while (!queue.isEmpty()) {
                String cur = queue.poll();
                TypeInfo info = readTypeInfo(loader, cur);
                if (info == null) {
                    unknown = true;
                    continue;
                }
                List<String> parents = new ArrayList<String>();
                if (info.superName != null) {
                    parents.add(info.superName);
                }
                if (info.interfaces != null) {
                    parents.addAll(Arrays.asList(info.interfaces));
                }
                for (String parent : parents) {
                    if ("java/util/concurrent/Future".equals(parent)) {
                        return true;
                    }
                    if (!"java/lang/Object".equals(parent) && visited.add(parent)) {
                        queue.add(parent);
                    }
                }
            }
            if (unknown) {
                dev.rewind.rt.RewindInstrumentationCoverage.record(
                        className, dev.rewind.rt.RewindInstrumentationCoverage.KIND_DEGRADED,
                        "future_get_owner_unresolved: " + owner + ".get", enclosing.codeSource);
                enclosing.degradedRecorded = true;
            }
            return false;
        }

        private void pushFileLine() {
            super.visitLdcInsn(sourceFile);
            pushInt(currentLine);
        }

        private void pushFileLineToMv() {
            mv.visitLdcInsn(sourceFile);
            emitInt(mv, currentLine);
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
