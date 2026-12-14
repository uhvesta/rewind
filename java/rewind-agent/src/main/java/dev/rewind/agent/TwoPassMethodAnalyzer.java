package dev.rewind.agent;

import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindSurgicalStrategy;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ConstantDynamic;
import org.objectweb.asm.Handle;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.Type;
import org.objectweb.asm.tree.AbstractInsnNode;
import org.objectweb.asm.tree.ClassNode;
import org.objectweb.asm.tree.FieldInsnNode;
import org.objectweb.asm.tree.FieldNode;
import org.objectweb.asm.tree.FrameNode;
import org.objectweb.asm.tree.InvokeDynamicInsnNode;
import org.objectweb.asm.tree.JumpInsnNode;
import org.objectweb.asm.tree.LabelNode;
import org.objectweb.asm.tree.LdcInsnNode;
import org.objectweb.asm.tree.LookupSwitchInsnNode;
import org.objectweb.asm.tree.MethodInsnNode;
import org.objectweb.asm.tree.MethodNode;
import org.objectweb.asm.tree.MultiANewArrayInsnNode;
import org.objectweb.asm.tree.TableSwitchInsnNode;
import org.objectweb.asm.tree.TryCatchBlockNode;
import org.objectweb.asm.tree.TypeInsnNode;
import org.objectweb.asm.tree.VarInsnNode;

import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;

/**
 * Fast, zero-false-negative 2-pass bytecode analyzer built on ASM Tree API.
 * Pass 1 identifies locally effectively-final private fields (checking {@code this} escape in {@code <init>}).
 * Pass 2 computes exact original JVMS BCIs, per-method summary flags, array provenance,
 * non-escaping local collections, time-tainted {@code LCMP}s, sync-free loop back-edges,
 * pure-copy eligibility, and {@code COMPUTE_MAXS} safety.
 */
public final class TwoPassMethodAnalyzer {

    private static final long VAL_UNINIT = 0L;
    private static final long VAL_NONE = 1L;
    private static final long VAL_NULL = 2L;
    private static final long VAL_SHARED = 3L;
    private static final long TAG_SHIFT = 32;
    private static final long TAG_FRESH_ARRAY = 1L;
    private static final long TAG_FRESH_COLLECTION = 2L;
    private static final long PAYLOAD_MASK = 0xFFFFFFFFL;

    private static final int THIS_OTHER = 0;
    private static final int THIS_REF = 1;

    private static final Set<String> REWRITTEN_TYPES = unmodifiableSet(
            "java/lang/Thread",
            "java/util/Random",
            "java/util/concurrent/locks/ReentrantLock",
            "java/util/concurrent/locks/ReentrantReadWriteLock",
            "java/util/concurrent/locks/StampedLock",
            "java/util/concurrent/Semaphore",
            "java/util/concurrent/CountDownLatch",
            "java/util/concurrent/CyclicBarrier",
            "java/util/concurrent/Phaser",
            "java/util/concurrent/Exchanger",
            "java/util/concurrent/ThreadPoolExecutor",
            "java/util/concurrent/ScheduledThreadPoolExecutor",
            "java/util/concurrent/ForkJoinPool",
            "java/util/concurrent/ArrayBlockingQueue",
            "java/util/concurrent/LinkedBlockingQueue",
            "java/util/concurrent/LinkedBlockingDeque",
            "java/util/concurrent/LinkedTransferQueue",
            "java/util/concurrent/SynchronousQueue",
            "java/util/concurrent/DelayQueue",
            "java/util/concurrent/PriorityBlockingQueue",
            "java/util/Timer",
            "java/util/concurrent/CompletableFuture",
            "java/io/FileInputStream",
            "java/io/FileOutputStream",
            "java/io/FileReader",
            "java/io/FileWriter",
            "java/io/RandomAccessFile",
            "java/net/ServerSocket",
            "java/net/Socket",
            "java/io/PipedInputStream",
            "java/io/PipedOutputStream"
    );

    private static final Set<String> EXTRA_PURE_EXCLUDED_NEW_TYPES = unmodifiableSet(
            "java/util/Date",
            "java/util/concurrent/ExecutorCompletionService",
            "java/util/concurrent/SubmissionPublisher"
    );

    private static final Set<String> BOXED_PRIMITIVE_OWNERS = unmodifiableSet(
            "java/lang/Boolean",
            "java/lang/Byte",
            "java/lang/Short",
            "java/lang/Character",
            "java/lang/Integer",
            "java/lang/Long",
            "java/lang/Float",
            "java/lang/Double"
    );

    private static final Set<String> TRACKED_LOCAL_COLLECTION_TYPES = unmodifiableSet(
            "java/util/ArrayList",
            "java/util/HashMap",
            "java/util/HashSet",
            "java/util/LinkedList",
            "java/lang/StringBuilder"
    );

    private static final Set<String> COLLECTION_ITERATION_OR_VIEW_METHODS = unmodifiableSet(
            "iterator",
            "listIterator",
            "spliterator",
            "entrySet",
            "keySet",
            "values",
            "forEach",
            "stream",
            "parallelStream",
            "toArray",
            "subList",
            "descendingSet",
            "descendingMap",
            "descendingIterator",
            "navigableKeySet",
            "subSet",
            "headSet",
            "tailSet",
            "subMap",
            "headMap",
            "tailMap",
            "reversed",
            "sequencedKeySet",
            "sequencedValues",
            "sequencedEntrySet"
    );

    private static final Set<String> COLLECTION_VIEW_ESCAPE_METHODS = unmodifiableSet(
            "subList",
            "entrySet",
            "keySet",
            "values",
            "iterator",
            "listIterator",
            "spliterator",
            "stream",
            "parallelStream",
            "descendingSet",
            "descendingMap",
            "descendingIterator",
            "navigableKeySet",
            "subSet",
            "headSet",
            "tailSet",
            "subMap",
            "headMap",
            "tailMap",
            "reversed",
            "sequencedKeySet",
            "sequencedValues",
            "sequencedEntrySet"
    );

    private static final Set<String> COLLECTION_SHADOW_OWNERS = unmodifiableSet(
            "java/lang/Iterable",
            "java/util/Collection",
            "java/util/List",
            "java/util/Set",
            "java/util/SortedSet",
            "java/util/NavigableSet",
            "java/util/Queue",
            "java/util/Deque",
            "java/util/ArrayDeque",
            "java/util/PriorityQueue",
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
            "java/util/ArrayList",
            "java/util/LinkedList",
            "java/util/HashMap",
            "java/util/LinkedHashMap",
            "java/util/TreeMap",
            "java/util/WeakHashMap",
            "java/util/IdentityHashMap",
            "java/util/HashSet",
            "java/util/LinkedHashSet",
            "java/util/TreeSet",
            "java/util/Collections",
            "java/lang/StringBuffer"
    );

    private static final Set<String> MAP_CHECK_THEN_ACT_METHODS = unmodifiableSet(
            "containsKey",
            "get",
            "putIfAbsent",
            "computeIfAbsent"
    );

    private static final Set<String> YIELDING_THREAD_METHODS = unmodifiableSet(
            "sleep",
            "yield",
            "join",
            "start",
            "interrupt",
            "onSpinWait",
            "startVirtualThread"
    );

    private static final Set<String> YIELDING_LOCK_METHODS = unmodifiableSet(
            "lock",
            "lockInterruptibly",
            "tryLock",
            "unlock",
            "await",
            "awaitNanos",
            "awaitUninterruptibly",
            "awaitUntil",
            "signal",
            "signalAll",
            "readLock",
            "writeLock",
            "tryReadLock",
            "tryWriteLock",
            "readLockInterruptibly",
            "writeLockInterruptibly",
            "unlockRead",
            "unlockWrite",
            "tryUnlockRead",
            "tryUnlockWrite",
            "tryConvertToWriteLock",
            "tryConvertToReadLock"
    );

    private static final Set<String> YIELDING_QUEUE_OWNERS = unmodifiableSet(
            "java/util/concurrent/BlockingQueue",
            "java/util/concurrent/BlockingDeque",
            "java/util/concurrent/TransferQueue",
            "java/util/concurrent/ArrayBlockingQueue",
            "java/util/concurrent/LinkedBlockingQueue",
            "java/util/concurrent/LinkedBlockingDeque",
            "java/util/concurrent/SynchronousQueue",
            "java/util/concurrent/DelayQueue",
            "java/util/concurrent/PriorityBlockingQueue",
            "java/util/concurrent/LinkedTransferQueue"
    );

    private static final Set<String> YIELDING_QUEUE_METHODS = unmodifiableSet(
            "put",
            "putFirst",
            "putLast",
            "take",
            "takeFirst",
            "takeLast",
            "offer",
            "offerFirst",
            "offerLast",
            "poll",
            "pollFirst",
            "pollLast",
            "transfer",
            "tryTransfer",
            "add",
            "remove",
            "drainTo"
    );

    private static final Set<String> YIELDING_FUTURE_OWNERS = unmodifiableSet(
            "java/util/concurrent/Future",
            "java/util/concurrent/ScheduledFuture",
            "java/util/concurrent/RunnableFuture",
            "java/util/concurrent/RunnableScheduledFuture",
            "java/util/concurrent/FutureTask",
            "java/util/concurrent/CompletableFuture",
            "java/util/concurrent/ForkJoinTask",
            "java/util/concurrent/RecursiveTask",
            "java/util/concurrent/RecursiveAction",
            "java/util/concurrent/CountedCompleter"
    );

    private static final Set<String> YIELDING_FUTURE_METHODS = unmodifiableSet(
            "get",
            "join",
            "getNow",
            "complete",
            "completeExceptionally",
            "obtrudeValue",
            "obtrudeException",
            "cancel",
            "fork",
            "invoke",
            "invokeAll",
            "completeAsync",
            "runAsync",
            "supplyAsync",
            "thenApply",
            "thenAccept",
            "thenRun",
            "thenCompose",
            "thenCombine",
            "whenComplete",
            "handle",
            "allOf",
            "anyOf"
    );

    private static final Set<String> YIELDING_EXECUTOR_OWNERS = unmodifiableSet(
            "java/util/concurrent/Executor",
            "java/util/concurrent/ExecutorService",
            "java/util/concurrent/ScheduledExecutorService",
            "java/util/concurrent/ThreadPoolExecutor",
            "java/util/concurrent/ScheduledThreadPoolExecutor",
            "java/util/concurrent/ForkJoinPool",
            "java/util/concurrent/AbstractExecutorService",
            "java/util/concurrent/CompletionService",
            "java/util/concurrent/ExecutorCompletionService"
    );

    private static final Set<String> YIELDING_EXECUTOR_METHODS = unmodifiableSet(
            "execute",
            "submit",
            "invokeAll",
            "invokeAny",
            "schedule",
            "scheduleAtFixedRate",
            "scheduleWithFixedDelay",
            "shutdown",
            "shutdownNow",
            "awaitTermination",
            "take",
            "poll"
    );

    private static final Set<String> YIELDING_ATOMIC_OWNERS = unmodifiableSet(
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

    private static final Set<String> YIELDING_ATOMIC_EXACT_METHODS = unmodifiableSet(
            "get",
            "set",
            "lazySet",
            "compareAndSet",
            "getAcquire",
            "getOpaque",
            "getPlain",
            "setRelease",
            "setOpaque",
            "setPlain",
            "add",
            "increment",
            "decrement",
            "sum",
            "reset",
            "sumThenReset",
            "accumulate",
            "getThenReset",
            "longValue",
            "intValue",
            "doubleValue",
            "floatValue",
            "getReference",
            "getStamp",
            "isMarked",
            "attemptStamp",
            "attemptMark"
    );

    private static final Set<String> YIELDING_VARHANDLE_METHODS = unmodifiableSet(
            "get", "getVolatile", "getAcquire", "getOpaque", "getPlain",
            "set", "setVolatile", "setRelease", "setOpaque", "setPlain",
            "compareAndSet", "weakCompareAndSet",
            "weakCompareAndSetPlain", "weakCompareAndSetAcquire", "weakCompareAndSetRelease",
            "weakCompareAndSetVolatile",
            "compareAndExchange", "compareAndExchangeAcquire", "compareAndExchangeRelease",
            "getAndSet", "getAndSetAcquire", "getAndSetRelease",
            "getAndAdd", "getAndAddAcquire", "getAndAddRelease",
            "getAndBitwiseOr", "getAndBitwiseOrAcquire", "getAndBitwiseOrRelease",
            "getAndBitwiseAnd", "getAndBitwiseAndAcquire", "getAndBitwiseAndRelease",
            "getAndBitwiseXor", "getAndBitwiseXorAcquire", "getAndBitwiseXorRelease",
            "acquireFence", "releaseFence", "fullFence", "loadLoadFence", "storeStoreFence"
    );

    private TwoPassMethodAnalyzer() {
    }

    public static final class ClassAnalysis {
        public final String className;
        public final Set<String> localEffectivelyFinalFields;
        public final Map<String, MethodAnalysis> methods;
        public final boolean canUseComputeMaxs;
        /**
         * JDK owner (internal name) -> constructor descriptors this class invokes on it, through
         * {@code INVOKESPECIAL <init>} (including super-constructor calls) or {@code H_NEWINVOKESPECIAL} handles.
         * Read before any instruction is emitted so a type substitution can be decided once for the whole class.
         */
        public final Map<String, Set<String>> jdkConstructorUses;
        /** Owners whose substitution is skipped in this class; computed once by the transformer (retries reuse it). */
        volatile Set<String> skippedSubstitutions;
        /** Non-null when {@code <clinit>} reads env/time/randomness or dynamically initializes non-constant statics. */
        public final String clinitRetireReason;

        ClassAnalysis(
                String className,
                Set<String> localEffectivelyFinalFields,
                Map<String, MethodAnalysis> methods,
                boolean canUseComputeMaxs
        ) {
            this(className, localEffectivelyFinalFields, methods, canUseComputeMaxs,
                    Collections.<String, Set<String>>emptyMap(), null);
        }

        ClassAnalysis(
                String className,
                Set<String> localEffectivelyFinalFields,
                Map<String, MethodAnalysis> methods,
                boolean canUseComputeMaxs,
                Map<String, Set<String>> jdkConstructorUses
        ) {
            this(className, localEffectivelyFinalFields, methods, canUseComputeMaxs, jdkConstructorUses, null);
        }

        ClassAnalysis(
                String className,
                Set<String> localEffectivelyFinalFields,
                Map<String, MethodAnalysis> methods,
                boolean canUseComputeMaxs,
                Map<String, Set<String>> jdkConstructorUses,
                String clinitRetireReason
        ) {
            this.className = className;
            this.localEffectivelyFinalFields = localEffectivelyFinalFields;
            this.methods = methods;
            this.canUseComputeMaxs = canUseComputeMaxs;
            this.jdkConstructorUses = jdkConstructorUses;
            this.clinitRetireReason = clinitRetireReason;
        }

        public boolean isLocalEffectivelyFinal(String fieldName) {
            if (fieldName == null) {
                return false;
            }
            return localEffectivelyFinalFields.contains(fieldName)
                    && !RewindHooks.isFieldInvalidated(className, fieldName);
        }

        public MethodAnalysis getMethod(String name, String desc) {
            if (name == null || desc == null) {
                return null;
            }
            return methods.get(name + desc);
        }
    }

    public static final class MethodAnalysis {
        public final String name;
        public final String desc;
        public final int flags;
        public final boolean pureCopyEligible;
        public final boolean hasBranchesOrFrames;
        public final int[] insnBcis;
        public final Set<Integer> sharedArrayInsnIndices;
        public final Set<Integer> freshArrayInsnIndices;
        public final Set<Integer> nonEscapingCollectionInsnIndices;
        public final Set<Integer> timeTaintedLcmpIndices;
        public final Set<Integer> syncFreeLoopBackEdgeIndices;
        /** Enter/exit pairing of MONITORENTER/MONITOREXIT sites, or null when the method has none. */
        MonitorPairingAnalyzer.Result monitorPairing;

        MethodAnalysis(
                String name,
                String desc,
                int flags,
                boolean pureCopyEligible,
                boolean hasBranchesOrFrames,
                int[] insnBcis,
                Set<Integer> sharedArrayInsnIndices,
                Set<Integer> freshArrayInsnIndices,
                Set<Integer> nonEscapingCollectionInsnIndices,
                Set<Integer> timeTaintedLcmpIndices,
                Set<Integer> syncFreeLoopBackEdgeIndices
        ) {
            this.name = name;
            this.desc = desc;
            this.flags = flags;
            this.pureCopyEligible = pureCopyEligible;
            this.hasBranchesOrFrames = hasBranchesOrFrames;
            this.insnBcis = insnBcis;
            this.sharedArrayInsnIndices = sharedArrayInsnIndices;
            this.freshArrayInsnIndices = freshArrayInsnIndices;
            this.nonEscapingCollectionInsnIndices = nonEscapingCollectionInsnIndices;
            this.timeTaintedLcmpIndices = timeTaintedLcmpIndices;
            this.syncFreeLoopBackEdgeIndices = syncFreeLoopBackEdgeIndices;
        }

        public int getBciForRealInsn(int realInsnOrdinal) {
            if (realInsnOrdinal < 0 || realInsnOrdinal >= insnBcis.length) {
                return -1;
            }
            return insnBcis[realInsnOrdinal];
        }
    }

    public static ClassAnalysis analyze(
            byte[] classfileBuffer,
            ClassSummaryIndex summaryIndex,
            boolean syncGranularity,
            boolean staleReadsEnabled,
            boolean lineStepsEnabled,
            boolean jniObserve,
            boolean staticUndoLogEnabled,
            RewindSurgicalStrategy.TargetSpec surgicalSpec
    ) {
        return analyze(
                new ClassReader(classfileBuffer),
                classfileBuffer,
                summaryIndex,
                syncGranularity,
                staleReadsEnabled,
                lineStepsEnabled,
                jniObserve,
                staticUndoLogEnabled,
                surgicalSpec,
                true
        );
    }

    static ClassAnalysis analyze(
            ClassReader cr,
            byte[] classfileBuffer,
            ClassSummaryIndex summaryIndex,
            boolean syncGranularity,
            boolean staleReadsEnabled,
            boolean lineStepsEnabled,
            boolean jniObserve,
            boolean staticUndoLogEnabled,
            RewindSurgicalStrategy.TargetSpec surgicalSpec,
            boolean extractBcis
    ) {
        ClassNode classNode = new ClassNode(Opcodes.ASM9);
        cr.accept(classNode, 0);

        String className = classNode.name != null ? classNode.name : "";
        ClassSummaryIndex safeSummary = summaryIndex != null ? summaryIndex : ClassSummaryIndex.empty();
        Map<String, int[]> methodBcisMap = extractBcis
                ? extractMethodBcis(classfileBuffer)
                : Collections.<String, int[]>emptyMap();
        boolean surgicalMode = surgicalSpec != null && !surgicalSpec.isEmpty();

        Set<String> finalFields = new HashSet<>();
        Set<String> volatileFields = new HashSet<>();
        Set<String> syntheticFields = new HashSet<>();
        Set<String> privateStaticCandidates = new HashSet<>();
        Set<String> privateInstanceCandidates = new HashSet<>();

        if (classNode.fields != null) {
            for (FieldNode fn : classNode.fields) {
                if (fn == null || fn.name == null) {
                    continue;
                }
                if ((fn.access & Opcodes.ACC_FINAL) != 0) {
                    finalFields.add(fn.name);
                }
                if ((fn.access & Opcodes.ACC_VOLATILE) != 0) {
                    volatileFields.add(fn.name);
                }
                if ((fn.access & Opcodes.ACC_SYNTHETIC) != 0 || fn.name.startsWith("$")) {
                    syntheticFields.add(fn.name);
                    continue;
                }
                if ((fn.access & Opcodes.ACC_PRIVATE) == 0) {
                    continue;
                }
                if ((fn.access & (Opcodes.ACC_FINAL | Opcodes.ACC_VOLATILE)) != 0) {
                    continue;
                }
                if ((fn.access & Opcodes.ACC_STATIC) != 0) {
                    privateStaticCandidates.add(fn.name);
                } else {
                    privateInstanceCandidates.add(fn.name);
                }
            }
        }

        // A1:BC-19: nestmates (class files 55+) write each other's private fields directly, from class files this
        // local analysis never sees, so a private field of a nest member is not provably effectively final.
        if (classNode.nestHostClass != null || (classNode.nestMembers != null && !classNode.nestMembers.isEmpty())) {
            privateStaticCandidates.clear();
            privateInstanceCandidates.clear();
        }

        // Pass 1: Local effectively-final field detection (skipped in surgical mode: only volatile fields are tracked).
        Set<String> localEfFields = surgicalMode
                ? Collections.<String>emptySet()
                : detectLocalEffectivelyFinalFields(
                        classNode, className, privateStaticCandidates, privateInstanceCandidates, safeSummary);

        // Pass 2: Per-method analysis & computeMaxs check.
        int classMajorVersion = classNode.version & 0xFFFF;
        boolean canComputeMaxs = classMajorVersion >= Opcodes.V1_7
                && !staleReadsEnabled
                && !REWRITTEN_TYPES.contains(classNode.superName);

        Map<String, MethodAnalysis> methodResults = new HashMap<>();
        if (classNode.methods != null) {
            for (MethodNode m : classNode.methods) {
                if (m == null || m.name == null || m.desc == null) {
                    continue;
                }
                MethodAnalysisResult res = analyzeMethod(
                        classNode,
                        className,
                        m,
                        methodBcisMap.get(m.name + m.desc),
                        safeSummary,
                        finalFields,
                        volatileFields,
                        syntheticFields,
                        localEfFields,
                        syncGranularity,
                        staleReadsEnabled,
                        lineStepsEnabled,
                        jniObserve,
                        surgicalMode,
                        surgicalSpec
                );
                methodResults.put(m.name + m.desc, res.analysis);
                if (!res.canUseComputeMaxsForMethod) {
                    canComputeMaxs = false;
                }
            }
        }

        String clinitRetireReason = staticUndoLogEnabled
                ? analyzeClinitWarmSafety(classNode, className)
                : null;

        return new ClassAnalysis(
                className,
                Collections.unmodifiableSet(localEfFields),
                Collections.unmodifiableMap(methodResults),
                canComputeMaxs,
                collectJdkConstructorUses(classNode),
                clinitRetireReason
        );
    }

    /** See {@link ClassAnalysis#jdkConstructorUses}. */
    static Map<String, Set<String>> collectJdkConstructorUses(ClassNode classNode) {
        Map<String, Set<String>> uses = new HashMap<>();
        if (classNode.methods == null) {
            return uses;
        }
        for (MethodNode m : classNode.methods) {
            if (m == null || m.instructions == null) {
                continue;
            }
            for (AbstractInsnNode insn = m.instructions.getFirst(); insn != null; insn = insn.getNext()) {
                if (insn instanceof MethodInsnNode) {
                    MethodInsnNode mi = (MethodInsnNode) insn;
                    if (mi.getOpcode() == Opcodes.INVOKESPECIAL && "<init>".equals(mi.name)) {
                        addJdkConstructorUse(uses, mi.owner, mi.desc);
                    }
                } else if (insn instanceof InvokeDynamicInsnNode) {
                    Object[] args = ((InvokeDynamicInsnNode) insn).bsmArgs;
                    if (args == null) {
                        continue;
                    }
                    for (Object arg : args) {
                        if (arg instanceof Handle) {
                            Handle h = (Handle) arg;
                            if (h.getTag() == Opcodes.H_NEWINVOKESPECIAL && "<init>".equals(h.getName())) {
                                addJdkConstructorUse(uses, h.getOwner(), h.getDesc());
                            }
                        }
                    }
                }
            }
        }
        return uses;
    }

    private static void addJdkConstructorUse(Map<String, Set<String>> uses, String owner, String desc) {
        if (owner == null || desc == null || !owner.startsWith("java/")) {
            return;
        }
        Set<String> descs = uses.get(owner);
        if (descs == null) {
            descs = new HashSet<>();
            uses.put(owner, descs);
        }
        descs.add(desc);
    }

    private static Set<String> detectLocalEffectivelyFinalFields(
            ClassNode classNode,
            String className,
            Set<String> privateStaticCandidates,
            Set<String> privateInstanceCandidates,
            ClassSummaryIndex summaryIndex
    ) {
        if (privateStaticCandidates.isEmpty() && privateInstanceCandidates.isEmpty()) {
            return Collections.emptySet();
        }
        Set<String> staticCandidates = new HashSet<>(privateStaticCandidates);
        Set<String> instanceCandidates = new HashSet<>(privateInstanceCandidates);
        boolean anyInitEscapedThis = false;

        if (classNode.methods != null) {
            for (MethodNode m : classNode.methods) {
                if (m == null || m.instructions == null) {
                    continue;
                }
                boolean isClinit = "<clinit>".equals(m.name);
                boolean isInit = "<init>".equals(m.name);

                for (AbstractInsnNode insn = m.instructions.getFirst(); insn != null; insn = insn.getNext()) {
                    if (insn instanceof FieldInsnNode) {
                        FieldInsnNode fin = (FieldInsnNode) insn;
                        if (className.equals(fin.owner)) {
                            if (fin.getOpcode() == Opcodes.PUTSTATIC && !isClinit) {
                                staticCandidates.remove(fin.name);
                            } else if (fin.getOpcode() == Opcodes.PUTFIELD && !isInit) {
                                instanceCandidates.remove(fin.name);
                            }
                        }
                    }
                }

                if (isInit && !instanceCandidates.isEmpty()) {
                    InitThisCheckResult initRes = checkInitThisAndFieldWrites(classNode, className, m, summaryIndex);
                    if (initRes.thisEscaped) {
                        anyInitEscapedThis = true;
                    }
                    instanceCandidates.removeAll(initRes.writtenOnNonThis);
                }
            }
        }

        Set<String> out = new HashSet<>(staticCandidates);
        if (!anyInitEscapedThis) {
            out.addAll(instanceCandidates);
        }
        return out;
    }

    private static final class InitThisCheckResult {
        boolean thisEscaped;
        final Set<String> writtenOnNonThis = new HashSet<>();
    }

    private static InitThisCheckResult checkInitThisAndFieldWrites(
            ClassNode classNode,
            String className,
            MethodNode m,
            ClassSummaryIndex summaryIndex
    ) {
        InitThisCheckResult result = new InitThisCheckResult();
        List<AbstractInsnNode> insns = new ArrayList<>();
        Map<LabelNode, Integer> labelIndex = new HashMap<>();

        int ord = 0;
        for (AbstractInsnNode insn = m.instructions.getFirst(); insn != null; insn = insn.getNext()) {
            if (insn instanceof LabelNode) {
                labelIndex.put((LabelNode) insn, Integer.valueOf(ord));
            } else if (insn.getOpcode() >= 0) {
                insns.add(insn);
                ord++;
            }
        }
        if (insns.isEmpty()) {
            return result;
        }

        int n = insns.size();
        int maxLocals = Math.max(m.maxLocals, Math.max(1, computeMinLocals(m)));
        int maxStack = Math.max(m.maxStack + 8, 32);

        int[][] inLocals = new int[n][];
        int[][] inStack = new int[n][];
        int[] inSp = new int[n];
        Arrays.fill(inSp, -1);

        inLocals[0] = new int[maxLocals];
        inLocals[0][0] = THIS_REF;
        inStack[0] = new int[maxStack];
        inSp[0] = 0;

        ArrayDeque<Integer> worklist = new ArrayDeque<>();
        boolean[] inQueue = new boolean[n];
        int[] visits = new int[n];
        worklist.add(Integer.valueOf(0));
        inQueue[0] = true;

        int totalSteps = 0;
        int maxSteps = n * 16 + 256;

        while (!worklist.isEmpty()) {
            if (++totalSteps > maxSteps) {
                result.thisEscaped = true;
                return result;
            }
            int idx = worklist.removeFirst().intValue();
            inQueue[idx] = false;
            if (++visits[idx] > 32) {
                result.thisEscaped = true;
                return result;
            }

            int[] locals = inLocals[idx].clone();
            int[] stack = inStack[idx].clone();
            int sp = inSp[idx];
            AbstractInsnNode insn = insns.get(idx);
            int op = insn.getOpcode();

            boolean fallsThrough = true;

            switch (op) {
                case Opcodes.NOP:
                    break;
                case Opcodes.ACONST_NULL:
                case Opcodes.ICONST_M1:
                case Opcodes.ICONST_0:
                case Opcodes.ICONST_1:
                case Opcodes.ICONST_2:
                case Opcodes.ICONST_3:
                case Opcodes.ICONST_4:
                case Opcodes.ICONST_5:
                case Opcodes.FCONST_0:
                case Opcodes.FCONST_1:
                case Opcodes.FCONST_2:
                case Opcodes.BIPUSH:
                case Opcodes.SIPUSH:
                case Opcodes.NEW:
                    sp = pushInt(stack, sp, THIS_OTHER);
                    break;
                case Opcodes.LCONST_0:
                case Opcodes.LCONST_1:
                case Opcodes.DCONST_0:
                case Opcodes.DCONST_1:
                    sp = pushInt(stack, sp, THIS_OTHER);
                    sp = pushInt(stack, sp, THIS_OTHER);
                    break;
                case Opcodes.LDC: {
                    Object cst = ((LdcInsnNode) insn).cst;
                    sp = pushInt(stack, sp, THIS_OTHER);
                    if (cst instanceof Long
                            || cst instanceof Double
                            || (cst instanceof ConstantDynamic && ((ConstantDynamic) cst).getSize() == 2)) {
                        sp = pushInt(stack, sp, THIS_OTHER);
                    }
                    break;
                }
                case Opcodes.ILOAD:
                case Opcodes.FLOAD:
                case Opcodes.ALOAD: {
                    int var = ((VarInsnNode) insn).var;
                    int v = var < locals.length ? locals[var] : THIS_OTHER;
                    sp = pushInt(stack, sp, v);
                    break;
                }
                case Opcodes.LLOAD:
                case Opcodes.DLOAD:
                    sp = pushInt(stack, sp, THIS_OTHER);
                    sp = pushInt(stack, sp, THIS_OTHER);
                    break;
                case Opcodes.ISTORE:
                case Opcodes.FSTORE:
                case Opcodes.ASTORE: {
                    if (sp < 1) {
                        result.thisEscaped = true;
                        return result;
                    }
                    int v = stack[--sp];
                    int var = ((VarInsnNode) insn).var;
                    if (var >= 0 && var < locals.length) {
                        locals[var] = v;
                    }
                    break;
                }
                case Opcodes.LSTORE:
                case Opcodes.DSTORE: {
                    if (sp < 2) {
                        result.thisEscaped = true;
                        return result;
                    }
                    sp -= 2;
                    int var = ((VarInsnNode) insn).var;
                    if (var >= 0 && var + 1 < locals.length) {
                        locals[var] = THIS_OTHER;
                        locals[var + 1] = THIS_OTHER;
                    }
                    break;
                }
                case Opcodes.IALOAD:
                case Opcodes.FALOAD:
                case Opcodes.AALOAD:
                case Opcodes.BALOAD:
                case Opcodes.CALOAD:
                case Opcodes.SALOAD:
                    if (sp < 2) {
                        result.thisEscaped = true;
                        return result;
                    }
                    sp -= 2;
                    sp = pushInt(stack, sp, THIS_OTHER);
                    break;
                case Opcodes.LALOAD:
                case Opcodes.DALOAD:
                    if (sp < 2) {
                        result.thisEscaped = true;
                        return result;
                    }
                    sp -= 2;
                    sp = pushInt(stack, sp, THIS_OTHER);
                    sp = pushInt(stack, sp, THIS_OTHER);
                    break;
                case Opcodes.IASTORE:
                case Opcodes.FASTORE:
                case Opcodes.BASTORE:
                case Opcodes.CASTORE:
                case Opcodes.SASTORE:
                    if (sp < 3) {
                        result.thisEscaped = true;
                        return result;
                    }
                    sp -= 3;
                    break;
                case Opcodes.AASTORE:
                    if (sp < 3) {
                        result.thisEscaped = true;
                        return result;
                    }
                    if (stack[sp - 1] == THIS_REF) {
                        result.thisEscaped = true;
                    }
                    sp -= 3;
                    break;
                case Opcodes.LASTORE:
                case Opcodes.DASTORE:
                    if (sp < 4) {
                        result.thisEscaped = true;
                        return result;
                    }
                    sp -= 4;
                    break;
                case Opcodes.POP:
                    if (sp < 1) {
                        result.thisEscaped = true;
                        return result;
                    }
                    sp -= 1;
                    break;
                case Opcodes.POP2:
                    if (sp < 2) {
                        result.thisEscaped = true;
                        return result;
                    }
                    sp -= 2;
                    break;
                case Opcodes.DUP:
                    if (sp < 1) {
                        result.thisEscaped = true;
                        return result;
                    }
                    sp = pushInt(stack, sp, stack[sp - 1]);
                    break;
                case Opcodes.DUP_X1: {
                    if (sp < 2) {
                        result.thisEscaped = true;
                        return result;
                    }
                    int v1 = stack[sp - 1];
                    int v2 = stack[sp - 2];
                    sp -= 2;
                    sp = pushInt(stack, sp, v1);
                    sp = pushInt(stack, sp, v2);
                    sp = pushInt(stack, sp, v1);
                    break;
                }
                case Opcodes.DUP_X2: {
                    if (sp < 3) {
                        result.thisEscaped = true;
                        return result;
                    }
                    int v1 = stack[sp - 1];
                    int v2 = stack[sp - 2];
                    int v3 = stack[sp - 3];
                    sp -= 3;
                    sp = pushInt(stack, sp, v1);
                    sp = pushInt(stack, sp, v3);
                    sp = pushInt(stack, sp, v2);
                    sp = pushInt(stack, sp, v1);
                    break;
                }
                case Opcodes.DUP2: {
                    if (sp < 2) {
                        result.thisEscaped = true;
                        return result;
                    }
                    int v1 = stack[sp - 1];
                    int v2 = stack[sp - 2];
                    sp = pushInt(stack, sp, v2);
                    sp = pushInt(stack, sp, v1);
                    break;
                }
                case Opcodes.DUP2_X1: {
                    if (sp < 3) {
                        result.thisEscaped = true;
                        return result;
                    }
                    int v1 = stack[sp - 1];
                    int v2 = stack[sp - 2];
                    int v3 = stack[sp - 3];
                    sp -= 3;
                    sp = pushInt(stack, sp, v2);
                    sp = pushInt(stack, sp, v1);
                    sp = pushInt(stack, sp, v3);
                    sp = pushInt(stack, sp, v2);
                    sp = pushInt(stack, sp, v1);
                    break;
                }
                case Opcodes.DUP2_X2: {
                    if (sp < 4) {
                        result.thisEscaped = true;
                        return result;
                    }
                    int v1 = stack[sp - 1];
                    int v2 = stack[sp - 2];
                    int v3 = stack[sp - 3];
                    int v4 = stack[sp - 4];
                    sp -= 4;
                    sp = pushInt(stack, sp, v2);
                    sp = pushInt(stack, sp, v1);
                    sp = pushInt(stack, sp, v4);
                    sp = pushInt(stack, sp, v3);
                    sp = pushInt(stack, sp, v2);
                    sp = pushInt(stack, sp, v1);
                    break;
                }
                case Opcodes.SWAP: {
                    if (sp < 2) {
                        result.thisEscaped = true;
                        return result;
                    }
                    int tmp = stack[sp - 1];
                    stack[sp - 1] = stack[sp - 2];
                    stack[sp - 2] = tmp;
                    break;
                }
                case Opcodes.GETSTATIC: {
                    FieldInsnNode fin = (FieldInsnNode) insn;
                    int sz = Type.getType(fin.desc).getSize();
                    for (int s = 0; s < sz; s++) {
                        sp = pushInt(stack, sp, THIS_OTHER);
                    }
                    break;
                }
                case Opcodes.PUTSTATIC: {
                    FieldInsnNode fin = (FieldInsnNode) insn;
                    int sz = Type.getType(fin.desc).getSize();
                    if (sp < sz) {
                        result.thisEscaped = true;
                        return result;
                    }
                    if (sz == 1 && stack[sp - 1] == THIS_REF) {
                        result.thisEscaped = true;
                    }
                    sp -= sz;
                    break;
                }
                case Opcodes.GETFIELD: {
                    if (sp < 1) {
                        result.thisEscaped = true;
                        return result;
                    }
                    sp -= 1;
                    FieldInsnNode fin = (FieldInsnNode) insn;
                    int sz = Type.getType(fin.desc).getSize();
                    for (int s = 0; s < sz; s++) {
                        sp = pushInt(stack, sp, THIS_OTHER);
                    }
                    break;
                }
                case Opcodes.PUTFIELD: {
                    FieldInsnNode fin = (FieldInsnNode) insn;
                    int sz = Type.getType(fin.desc).getSize();
                    if (sp < sz + 1) {
                        result.thisEscaped = true;
                        return result;
                    }
                    if (sz == 1 && stack[sp - 1] == THIS_REF) {
                        result.thisEscaped = true;
                    }
                    sp -= sz;
                    int objRef = stack[--sp];
                    if (className.equals(fin.owner) && objRef != THIS_REF) {
                        result.writtenOnNonThis.add(fin.name);
                    }
                    break;
                }
                case Opcodes.INVOKEVIRTUAL:
                case Opcodes.INVOKESPECIAL:
                case Opcodes.INVOKESTATIC:
                case Opcodes.INVOKEINTERFACE: {
                    MethodInsnNode min = (MethodInsnNode) insn;
                    Type[] argTypes = Type.getArgumentTypes(min.desc);
                    int argWords = wordsForTypes(argTypes);
                    if (sp < argWords + (op == Opcodes.INVOKESTATIC ? 0 : 1)) {
                        result.thisEscaped = true;
                        return result;
                    }
                    for (int k = 0; k < argWords; k++) {
                        if (stack[sp - 1 - k] == THIS_REF) {
                            result.thisEscaped = true;
                        }
                    }
                    sp -= argWords;
                    if (op != Opcodes.INVOKESTATIC) {
                        int recv = stack[--sp];
                        if (recv == THIS_REF) {
                            boolean safeSuperInit = false;
                            if (op == Opcodes.INVOKESPECIAL && "<init>".equals(min.name)) {
                                if (className.equals(min.owner)
                                        || "java/lang/Object".equals(min.owner)
                                        || "java/lang/Enum".equals(min.owner)
                                        || "java/lang/Record".equals(min.owner)
                                        || "java/lang/Throwable".equals(min.owner)
                                        || "java/lang/Exception".equals(min.owner)
                                        || "java/lang/RuntimeException".equals(min.owner)
                                        || "java/lang/Error".equals(min.owner)) {
                                    safeSuperInit = true;
                                } else if (min.owner.equals(classNode.superName) && summaryIndex != null && !summaryIndex.isEmpty()) {
                                    int cf = summaryIndex.getMethodFlags(min.owner, "<init>", min.desc);
                                    // Bit 6 (0x0040) is arg0 (this) escape in FLAG_ARG_ESCAPE_MASK (0x3FC0)
                                    if (cf >= 0 && (cf & 0x0040) == 0) {
                                        safeSuperInit = true;
                                    }
                                }
                            }
                            if (!safeSuperInit) {
                                result.thisEscaped = true;
                            }
                        }
                    }
                    int retSize = Type.getReturnType(min.desc).getSize();
                    for (int s = 0; s < retSize; s++) {
                        sp = pushInt(stack, sp, THIS_OTHER);
                    }
                    break;
                }
                case Opcodes.INVOKEDYNAMIC: {
                    InvokeDynamicInsnNode indy = (InvokeDynamicInsnNode) insn;
                    int argWords = wordsForTypes(Type.getArgumentTypes(indy.desc));
                    if (sp < argWords) {
                        result.thisEscaped = true;
                        return result;
                    }
                    for (int k = 0; k < argWords; k++) {
                        if (stack[sp - 1 - k] == THIS_REF) {
                            result.thisEscaped = true;
                        }
                    }
                    sp -= argWords;
                    int retSize = Type.getReturnType(indy.desc).getSize();
                    for (int s = 0; s < retSize; s++) {
                        sp = pushInt(stack, sp, THIS_OTHER);
                    }
                    break;
                }
                case Opcodes.ANEWARRAY:
                case Opcodes.NEWARRAY:
                case Opcodes.ARRAYLENGTH:
                case Opcodes.INSTANCEOF:
                case Opcodes.I2F:
                case Opcodes.F2I:
                case Opcodes.I2B:
                case Opcodes.I2C:
                case Opcodes.I2S:
                case Opcodes.INEG:
                case Opcodes.FNEG:
                    if (sp < 1) {
                        result.thisEscaped = true;
                        return result;
                    }
                    stack[sp - 1] = THIS_OTHER;
                    break;
                case Opcodes.CHECKCAST:
                    if (sp < 1) {
                        result.thisEscaped = true;
                        return result;
                    }
                    break;
                case Opcodes.MULTIANEWARRAY: {
                    int dims = ((MultiANewArrayInsnNode) insn).dims;
                    if (sp < dims) {
                        result.thisEscaped = true;
                        return result;
                    }
                    sp -= dims;
                    sp = pushInt(stack, sp, THIS_OTHER);
                    break;
                }
                case Opcodes.MONITORENTER:
                case Opcodes.MONITOREXIT:
                    if (sp < 1) {
                        result.thisEscaped = true;
                        return result;
                    }
                    sp -= 1;
                    break;
                case Opcodes.IFEQ:
                case Opcodes.IFNE:
                case Opcodes.IFLT:
                case Opcodes.IFGE:
                case Opcodes.IFGT:
                case Opcodes.IFLE:
                case Opcodes.IFNULL:
                case Opcodes.IFNONNULL: {
                    if (sp < 1) {
                        result.thisEscaped = true;
                        return result;
                    }
                    sp -= 1;
                    Integer target = labelIndex.get(((JumpInsnNode) insn).label);
                    if (target != null && target.intValue() < n) {
                        if (!mergeInitState(target.intValue(), locals, stack, sp, inLocals, inStack, inSp, worklist, inQueue)) {
                            result.thisEscaped = true;
                            return result;
                        }
                    }
                    break;
                }
                case Opcodes.IF_ICMPEQ:
                case Opcodes.IF_ICMPNE:
                case Opcodes.IF_ICMPLT:
                case Opcodes.IF_ICMPGE:
                case Opcodes.IF_ICMPGT:
                case Opcodes.IF_ICMPLE:
                case Opcodes.IF_ACMPEQ:
                case Opcodes.IF_ACMPNE: {
                    if (sp < 2) {
                        result.thisEscaped = true;
                        return result;
                    }
                    sp -= 2;
                    Integer target = labelIndex.get(((JumpInsnNode) insn).label);
                    if (target != null && target.intValue() < n) {
                        if (!mergeInitState(target.intValue(), locals, stack, sp, inLocals, inStack, inSp, worklist, inQueue)) {
                            result.thisEscaped = true;
                            return result;
                        }
                    }
                    break;
                }
                case Opcodes.GOTO: {
                    fallsThrough = false;
                    Integer target = labelIndex.get(((JumpInsnNode) insn).label);
                    if (target != null && target.intValue() < n) {
                        if (!mergeInitState(target.intValue(), locals, stack, sp, inLocals, inStack, inSp, worklist, inQueue)) {
                            result.thisEscaped = true;
                            return result;
                        }
                    }
                    break;
                }
                case Opcodes.JSR: {
                    sp = pushInt(stack, sp, THIS_OTHER);
                    Integer target = labelIndex.get(((JumpInsnNode) insn).label);
                    if (target != null && target.intValue() < n) {
                        if (!mergeInitState(target.intValue(), locals, stack, sp, inLocals, inStack, inSp, worklist, inQueue)) {
                            result.thisEscaped = true;
                            return result;
                        }
                    }
                    break;
                }
                case Opcodes.RET:
                    fallsThrough = false;
                    break;
                case Opcodes.TABLESWITCH: {
                    fallsThrough = false;
                    if (sp < 1) {
                        result.thisEscaped = true;
                        return result;
                    }
                    sp -= 1;
                    TableSwitchInsnNode ts = (TableSwitchInsnNode) insn;
                    if (!propagateSwitchTargets(ts.dflt, ts.labels, labelIndex, n, locals, stack, sp, inLocals, inStack, inSp, worklist, inQueue)) {
                        result.thisEscaped = true;
                        return result;
                    }
                    break;
                }
                case Opcodes.LOOKUPSWITCH: {
                    fallsThrough = false;
                    if (sp < 1) {
                        result.thisEscaped = true;
                        return result;
                    }
                    sp -= 1;
                    LookupSwitchInsnNode ls = (LookupSwitchInsnNode) insn;
                    if (!propagateSwitchTargets(ls.dflt, ls.labels, labelIndex, n, locals, stack, sp, inLocals, inStack, inSp, worklist, inQueue)) {
                        result.thisEscaped = true;
                        return result;
                    }
                    break;
                }
                case Opcodes.IRETURN:
                case Opcodes.FRETURN:
                    fallsThrough = false;
                    if (sp < 1) {
                        result.thisEscaped = true;
                        return result;
                    }
                    sp -= 1;
                    break;
                case Opcodes.ARETURN:
                case Opcodes.ATHROW:
                    fallsThrough = false;
                    if (sp < 1) {
                        result.thisEscaped = true;
                        return result;
                    }
                    if (stack[sp - 1] == THIS_REF) {
                        result.thisEscaped = true;
                    }
                    sp -= 1;
                    break;
                case Opcodes.LRETURN:
                case Opcodes.DRETURN:
                    fallsThrough = false;
                    if (sp < 2) {
                        result.thisEscaped = true;
                        return result;
                    }
                    sp -= 2;
                    break;
                case Opcodes.RETURN:
                    fallsThrough = false;
                    break;
                case Opcodes.IINC:
                    break;
                default:
                    sp = applySimpleNumericOp(op, stack, sp);
                    if (sp < 0) {
                        result.thisEscaped = true;
                        return result;
                    }
                    break;
            }

            if (m.tryCatchBlocks != null && !m.tryCatchBlocks.isEmpty()) {
                for (TryCatchBlockNode tcb : m.tryCatchBlocks) {
                    if (tcb == null || tcb.start == null || tcb.end == null || tcb.handler == null) {
                        continue;
                    }
                    Integer startOrd = labelIndex.get(tcb.start);
                    Integer endOrd = labelIndex.get(tcb.end);
                    Integer handlerOrd = labelIndex.get(tcb.handler);
                    if (startOrd != null && endOrd != null && handlerOrd != null
                            && idx >= startOrd.intValue() && idx < endOrd.intValue()
                            && handlerOrd.intValue() < n) {
                        int[] exStack = new int[maxStack];
                        exStack[0] = THIS_OTHER;
                        if (!mergeInitState(handlerOrd.intValue(), locals, exStack, 1, inLocals, inStack, inSp, worklist, inQueue)) {
                            result.thisEscaped = true;
                            return result;
                        }
                    }
                }
            }

            if (fallsThrough && idx + 1 < n) {
                if (!mergeInitState(idx + 1, locals, stack, sp, inLocals, inStack, inSp, worklist, inQueue)) {
                    result.thisEscaped = true;
                    return result;
                }
            }
        }

        return result;
    }

    private static boolean propagateSwitchTargets(
            LabelNode dflt,
            List<LabelNode> labels,
            Map<LabelNode, Integer> labelIndex,
            int n,
            int[] locals,
            int[] stack,
            int sp,
            int[][] inLocals,
            int[][] inStack,
            int[] inSp,
            ArrayDeque<Integer> worklist,
            boolean[] inQueue
    ) {
        if (dflt != null) {
            Integer t = labelIndex.get(dflt);
            if (t != null && t.intValue() < n) {
                if (!mergeInitState(t.intValue(), locals, stack, sp, inLocals, inStack, inSp, worklist, inQueue)) {
                    return false;
                }
            }
        }
        if (labels != null) {
            for (LabelNode lbl : labels) {
                if (lbl == null) {
                    continue;
                }
                Integer t = labelIndex.get(lbl);
                if (t != null && t.intValue() < n) {
                    if (!mergeInitState(t.intValue(), locals, stack, sp, inLocals, inStack, inSp, worklist, inQueue)) {
                        return false;
                    }
                }
            }
        }
        return true;
    }

    private static boolean mergeInitState(
            int target,
            int[] locals,
            int[] stack,
            int sp,
            int[][] inLocals,
            int[][] inStack,
            int[] inSp,
            ArrayDeque<Integer> worklist,
            boolean[] inQueue
    ) {
        if (inSp[target] < 0) {
            inLocals[target] = locals.clone();
            inStack[target] = stack.clone();
            inSp[target] = sp;
            if (!inQueue[target]) {
                worklist.add(Integer.valueOf(target));
                inQueue[target] = true;
            }
            return true;
        }
        if (inSp[target] != sp) {
            return false;
        }
        boolean changed = false;
        int[] tLocals = inLocals[target];
        for (int i = 0; i < locals.length && i < tLocals.length; i++) {
            int merged = tLocals[i] | locals[i];
            if (merged != tLocals[i]) {
                tLocals[i] = merged;
                changed = true;
            }
        }
        int[] tStack = inStack[target];
        for (int i = 0; i < sp; i++) {
            int merged = tStack[i] | stack[i];
            if (merged != tStack[i]) {
                tStack[i] = merged;
                changed = true;
            }
        }
        if (changed && !inQueue[target]) {
            worklist.add(Integer.valueOf(target));
            inQueue[target] = true;
        }
        return true;
    }

    private static int pushInt(int[] stack, int sp, int val) {
        if (sp < stack.length) {
            stack[sp] = val;
        }
        return sp + 1;
    }

    private static int applySimpleNumericOp(int op, int[] stack, int sp) {
        switch (op) {
            case Opcodes.IADD:
            case Opcodes.ISUB:
            case Opcodes.IMUL:
            case Opcodes.IDIV:
            case Opcodes.IREM:
            case Opcodes.ISHL:
            case Opcodes.ISHR:
            case Opcodes.IUSHR:
            case Opcodes.IAND:
            case Opcodes.IOR:
            case Opcodes.IXOR:
            case Opcodes.FADD:
            case Opcodes.FSUB:
            case Opcodes.FMUL:
            case Opcodes.FDIV:
            case Opcodes.FREM:
            case Opcodes.FCMPL:
            case Opcodes.FCMPG:
                if (sp < 2) {
                    return -1;
                }
                stack[sp - 2] = THIS_OTHER;
                return sp - 1;
            case Opcodes.LADD:
            case Opcodes.LSUB:
            case Opcodes.LMUL:
            case Opcodes.LDIV:
            case Opcodes.LREM:
            case Opcodes.LAND:
            case Opcodes.LOR:
            case Opcodes.LXOR:
            case Opcodes.DADD:
            case Opcodes.DSUB:
            case Opcodes.DMUL:
            case Opcodes.DDIV:
            case Opcodes.DREM:
                if (sp < 4) {
                    return -1;
                }
                stack[sp - 4] = THIS_OTHER;
                stack[sp - 3] = THIS_OTHER;
                return sp - 2;
            case Opcodes.LSHL:
            case Opcodes.LSHR:
            case Opcodes.LUSHR:
                if (sp < 3) {
                    return -1;
                }
                stack[sp - 3] = THIS_OTHER;
                stack[sp - 2] = THIS_OTHER;
                return sp - 1;
            case Opcodes.LNEG:
            case Opcodes.DNEG:
            case Opcodes.L2D:
            case Opcodes.D2L:
                if (sp < 2) {
                    return -1;
                }
                stack[sp - 2] = THIS_OTHER;
                stack[sp - 1] = THIS_OTHER;
                return sp;
            case Opcodes.I2L:
            case Opcodes.I2D:
            case Opcodes.F2L:
            case Opcodes.F2D:
                if (sp < 1) {
                    return -1;
                }
                stack[sp - 1] = THIS_OTHER;
                if (sp < stack.length) {
                    stack[sp] = THIS_OTHER;
                }
                return sp + 1;
            case Opcodes.L2I:
            case Opcodes.L2F:
            case Opcodes.D2I:
            case Opcodes.D2F:
                if (sp < 2) {
                    return -1;
                }
                stack[sp - 2] = THIS_OTHER;
                return sp - 1;
            case Opcodes.LCMP:
            case Opcodes.DCMPL:
            case Opcodes.DCMPG:
                if (sp < 4) {
                    return -1;
                }
                stack[sp - 4] = THIS_OTHER;
                return sp - 3;
            default:
                return sp;
        }
    }

    private static final class MethodAnalysisResult {
        final MethodAnalysis analysis;
        final boolean canUseComputeMaxsForMethod;

        MethodAnalysisResult(MethodAnalysis analysis, boolean canUseComputeMaxsForMethod) {
            this.analysis = analysis;
            this.canUseComputeMaxsForMethod = canUseComputeMaxsForMethod;
        }
    }

    private static MethodAnalysisResult analyzeMethod(
            ClassNode classNode,
            String className,
            MethodNode m,
            int[] extractedBcis,
            ClassSummaryIndex summaryIndex,
            Set<String> finalFields,
            Set<String> volatileFields,
            Set<String> syntheticFields,
            Set<String> localEfFields,
            boolean syncGranularity,
            boolean staleReadsEnabled,
            boolean lineStepsEnabled,
            boolean jniObserve,
            boolean surgicalMode,
            RewindSurgicalStrategy.TargetSpec surgicalSpec
    ) {
        List<AbstractInsnNode> insns = new ArrayList<>();
        Map<LabelNode, Integer> labelToOrdinal = new HashMap<>();
        boolean hasFrames = false;
        boolean hasArrayAccess = false;
        boolean hasLcmp = false;
        boolean hasTrackedCollectionNew = false;

        if (m.instructions != null) {
            int ord = 0;
            for (AbstractInsnNode insn = m.instructions.getFirst(); insn != null; insn = insn.getNext()) {
                if (insn instanceof LabelNode) {
                    labelToOrdinal.put((LabelNode) insn, Integer.valueOf(ord));
                } else if (insn instanceof FrameNode) {
                    hasFrames = true;
                } else {
                    int op = insn.getOpcode();
                    if (op >= 0) {
                        if (isArrayLoadOpcode(op) || isArrayStoreOpcode(op)) {
                            hasArrayAccess = true;
                        } else if (op == Opcodes.LCMP) {
                            hasLcmp = true;
                        } else if (op == Opcodes.NEW
                                && insn instanceof TypeInsnNode
                                && TRACKED_LOCAL_COLLECTION_TYPES.contains(((TypeInsnNode) insn).desc)) {
                            hasTrackedCollectionNew = true;
                        }
                        insns.add(insn);
                        ord++;
                    }
                }
            }
        }

        int n = insns.size();
        int[] insnBcis;
        if (extractedBcis != null && extractedBcis.length == n) {
            insnBcis = extractedBcis;
        } else if (extractedBcis != null && extractedBcis.length > 0) {
            insnBcis = new int[n];
            Arrays.fill(insnBcis, -1);
            System.arraycopy(extractedBcis, 0, insnBcis, 0, Math.min(n, extractedBcis.length));
        } else {
            insnBcis = new int[0];
        }

        // Pass 2A/2B/2C: Combined dataflow for arrays, collections, and time-tainted LCMP.
        DataflowResult df = (hasLcmp || hasTrackedCollectionNew || (!syncGranularity && !surgicalMode && hasArrayAccess))
                ? runMethodDataflow(m, insns, labelToOrdinal, summaryIndex)
                : new DataflowResult();

        Set<Integer> sharedArrayInsns = new HashSet<>();
        Set<Integer> freshArrayInsns = new HashSet<>();
        for (Map.Entry<Integer, Long> entry : df.arrayAccesses.entrySet()) {
            int ord = entry.getKey().intValue();
            long val = entry.getValue().longValue();
            if (!df.degraded && isFreshArray(val) && !df.escapedAllocIds.contains(Integer.valueOf(allocId(val)))) {
                freshArrayInsns.add(Integer.valueOf(ord));
            } else {
                sharedArrayInsns.add(Integer.valueOf(ord));
            }
        }

        Set<Integer> nonEscapingCollectionInsns = new HashSet<>();
        if (!df.degraded) {
            for (Map.Entry<Integer, Integer> entry : df.collectionCalls.entrySet()) {
                if (!df.escapedAllocIds.contains(entry.getValue())) {
                    nonEscapingCollectionInsns.add(entry.getKey());
                }
            }
        }

        Set<Integer> timeTaintedLcmps = new HashSet<>(df.timeTaintedLcmps);
        if (df.degraded) {
            for (int i = 0; i < n; i++) {
                if (insns.get(i).getOpcode() == Opcodes.LCMP) {
                    timeTaintedLcmps.add(Integer.valueOf(i));
                }
            }
        }

        // Pass 2D: Sync-free loop back-edge detection (O(N) prefix sums; skipped in surgical mode).
        Set<Integer> syncFreeLoopBackEdges = surgicalMode
                ? Collections.<Integer>emptySet()
                : new HashSet<Integer>();
        boolean hasConditionalSyncFreeBackEdge = false;
        if (!surgicalMode) {
            int[] syncPrefix = null;
            for (int j = 0; j < n; j++) {
                AbstractInsnNode insn = insns.get(j);
                if (insn instanceof JumpInsnNode) {
                    int t = backwardTargetOrdinal(((JumpInsnNode) insn).label, j, labelToOrdinal);
                    if (t >= 0) {
                        if (syncPrefix == null) {
                            syncPrefix = buildLoopYieldPrefix(
                                    insns, className, summaryIndex, finalFields, volatileFields,
                                    syntheticFields, localEfFields, sharedArrayInsns, syncGranularity);
                        }
                        if (syncPrefix[j + 1] - syncPrefix[t] == 0) {
                            syncFreeLoopBackEdges.add(Integer.valueOf(j));
                            if (insn.getOpcode() != Opcodes.GOTO) {
                                hasConditionalSyncFreeBackEdge = true;
                            }
                        }
                    }
                } else if (insn instanceof TableSwitchInsnNode || insn instanceof LookupSwitchInsnNode) {
                    LabelNode dflt = insn instanceof TableSwitchInsnNode
                            ? ((TableSwitchInsnNode) insn).dflt
                            : ((LookupSwitchInsnNode) insn).dflt;
                    List<LabelNode> labels = insn instanceof TableSwitchInsnNode
                            ? ((TableSwitchInsnNode) insn).labels
                            : ((LookupSwitchInsnNode) insn).labels;
                    int labelCount = (labels != null ? labels.size() : 0) + 1;
                    for (int li = -1; li < labelCount - 1; li++) {
                        LabelNode lbl = li < 0 ? dflt : labels.get(li);
                        int t = backwardTargetOrdinal(lbl, j, labelToOrdinal);
                        if (t >= 0) {
                            if (syncPrefix == null) {
                                syncPrefix = buildLoopYieldPrefix(
                                        insns, className, summaryIndex, finalFields, volatileFields,
                                        syntheticFields, localEfFields, sharedArrayInsns, syncGranularity);
                            }
                            if (syncPrefix[j + 1] - syncPrefix[t] == 0) {
                                syncFreeLoopBackEdges.add(Integer.valueOf(j));
                                break;
                            }
                        }
                    }
                }
            }
        }

        // Compute method flags and pureCopyEligible + canUseComputeMaxs.
        int flags = 0;
        if (!summaryIndex.isEmpty()) {
            int idxFlags = summaryIndex.getMethodFlags(className, m.name, m.desc);
            if (idxFlags >= 0) {
                flags |= (idxFlags & ClassSummaryIndex.EFFECT_FLAGS_MASK);
            }
        }

        if ((m.access & Opcodes.ACC_SYNCHRONIZED) != 0) {
            flags |= ClassSummaryIndex.FLAG_HAS_SYNC;
        }
        if (!syncFreeLoopBackEdges.isEmpty()) {
            flags |= ClassSummaryIndex.FLAG_HAS_YIELD_FREE_LOOP;
        }
        if (!sharedArrayInsns.isEmpty()) {
            for (Integer ord : sharedArrayInsns) {
                int op = insns.get(ord.intValue()).getOpcode();
                if (isArrayLoadOpcode(op)) {
                    flags |= ClassSummaryIndex.FLAG_READS_SHARED;
                } else {
                    flags |= ClassSummaryIndex.FLAG_WRITES_SHARED;
                }
            }
        }
        if (!timeTaintedLcmps.isEmpty()) {
            flags |= ClassSummaryIndex.FLAG_HAS_ENV_OR_CLOCK;
        }

        boolean hasRewrittenNew = false;
        boolean hasJsrRet = false;
        boolean hasBranches = hasFrames || (m.tryCatchBlocks != null && !m.tryCatchBlocks.isEmpty());
        boolean usesNewLocal = false;
        boolean methodAllowsComputeMaxs = !"<clinit>".equals(m.name);
        if ((m.access & Opcodes.ACC_SYNCHRONIZED) != 0 && n > 0) {
            methodAllowsComputeMaxs = false;
        }
        if ("run".equals(m.name) && "()V".equals(m.desc)
                && classNode.superName != null && !"java/lang/Object".equals(classNode.superName)) {
            methodAllowsComputeMaxs = false;
        }

        for (int i = 0; i < n; i++) {
            AbstractInsnNode insn = insns.get(i);
            int op = insn.getOpcode();

            if (insn instanceof JumpInsnNode
                    || insn instanceof TableSwitchInsnNode
                    || insn instanceof LookupSwitchInsnNode) {
                hasBranches = true;
            }
            if (isArrayStoreOpcode(op) && sharedArrayInsns.contains(Integer.valueOf(i))) {
                usesNewLocal = true;
            }

            if (op == Opcodes.JSR || op == Opcodes.RET) {
                hasJsrRet = true;
                methodAllowsComputeMaxs = false;
            } else if (op == Opcodes.MONITORENTER || op == Opcodes.MONITOREXIT) {
                flags |= ClassSummaryIndex.FLAG_HAS_SYNC;
            } else if (op == Opcodes.NEW && insn instanceof TypeInsnNode) {
                String type = ((TypeInsnNode) insn).desc;
                if (REWRITTEN_TYPES.contains(type) || EXTRA_PURE_EXCLUDED_NEW_TYPES.contains(type)) {
                    hasRewrittenNew = true;
                    methodAllowsComputeMaxs = false;
                }
            } else if (insn instanceof FieldInsnNode) {
                FieldInsnNode fin = (FieldInsnNode) insn;
                boolean isSkippedField = isSkippedNonSharedField(
                        className, fin.owner, fin.name, finalFields, syntheticFields, localEfFields, summaryIndex);
                if (!isSkippedField) {
                    if (op == Opcodes.GETFIELD || op == Opcodes.GETSTATIC) {
                        flags |= ClassSummaryIndex.FLAG_READS_SHARED;
                    } else if (op == Opcodes.PUTFIELD || op == Opcodes.PUTSTATIC) {
                        flags |= ClassSummaryIndex.FLAG_WRITES_SHARED;
                        if (op == Opcodes.PUTFIELD
                                && (!syncGranularity
                                        || staleReadsEnabled
                                        || !className.equals(fin.owner)
                                        || volatileFields.contains(fin.name))) {
                            usesNewLocal = true;
                        }
                    }
                }
            } else if (insn instanceof MethodInsnNode) {
                MethodInsnNode min = (MethodInsnNode) insn;
                if (isSyncCall(min.owner, min.name, min.desc)) {
                    flags |= ClassSummaryIndex.FLAG_HAS_SYNC;
                }
                if (isEnvOrClockCall(min.owner, min.name, min.desc)) {
                    flags |= ClassSummaryIndex.FLAG_HAS_ENV_OR_CLOCK;
                }
                int calleeFlags = summaryIndex.isEmpty()
                        ? -1
                        : summaryIndex.getMethodFlags(min.owner, min.name, min.desc);
                boolean summaryTrustedForDispatch = calleeFlags >= 0
                        && (op == Opcodes.INVOKESTATIC
                                || op == Opcodes.INVOKESPECIAL
                                || (calleeFlags & ClassSummaryIndex.FLAG_IS_EFFECTIVELY_FINAL_CLASS) != 0);
                if (summaryTrustedForDispatch) {
                    flags |= (calleeFlags & ClassSummaryIndex.EFFECT_FLAGS_MASK);
                } else if (!isPureJdkValueMethod(min.owner, min.name, min.desc)
                        && !("java/lang/StringBuilder".equals(min.owner)
                                && ("<init>".equals(min.name)
                                        || nonEscapingCollectionInsns.contains(Integer.valueOf(i))))) {
                    flags |= ClassSummaryIndex.FLAG_READS_SHARED | ClassSummaryIndex.FLAG_WRITES_SHARED;
                }

                if (breaksComputeMaxsForCall(op, min, nonEscapingCollectionInsns.contains(Integer.valueOf(i)))) {
                    methodAllowsComputeMaxs = false;
                }
                if (callMayAllocateLocal(min)) {
                    usesNewLocal = true;
                }
            } else if (insn instanceof InvokeDynamicInsnNode) {
                InvokeDynamicInsnNode indy = (InvokeDynamicInsnNode) insn;
                Handle bsm = indy.bsm;
                boolean isPureStringConcat = bsm != null
                        && "java/lang/invoke/StringConcatFactory".equals(bsm.getOwner())
                        && ("makeConcatWithConstants".equals(bsm.getName()) || "makeConcat".equals(bsm.getName()));
                if (!isPureStringConcat) {
                    flags |= ClassSummaryIndex.FLAG_READS_SHARED | ClassSummaryIndex.FLAG_WRITES_SHARED;
                }
                if (bsm != null && "java/lang/invoke/LambdaMetafactory".equals(bsm.getOwner())) {
                    methodAllowsComputeMaxs = false;
                }
            }
        }
        if (hasBranches && usesNewLocal) {
            methodAllowsComputeMaxs = false;
        }
        if (hasConditionalSyncFreeBackEdge) {
            methodAllowsComputeMaxs = false;
        }

        int classMajorVersion = classNode.version & 0xFFFF;
        boolean pureCopyEligible = classMajorVersion >= Opcodes.V1_7
                && (m.access & (Opcodes.ACC_ABSTRACT | Opcodes.ACC_NATIVE | Opcodes.ACC_SYNCHRONIZED)) == 0
                && !"<clinit>".equals(m.name)
                && !"<init>".equals(m.name)
                && !lineStepsEnabled
                && !jniObserve
                && (surgicalSpec == null || !surgicalSpec.targetsMethod(className, m.name, m.desc))
                && !hasRewrittenNew
                && !hasJsrRet
                && flags == 0;

        if (!pureCopyEligible && lineStepsEnabled && !syncGranularity && hasBranches) {
            methodAllowsComputeMaxs = false;
        }
        if (pureCopyEligible) {
            methodAllowsComputeMaxs = true;
        }

        MethodAnalysis analysis = new MethodAnalysis(
                m.name,
                m.desc,
                flags,
                pureCopyEligible,
                hasBranches,
                insnBcis,
                Collections.unmodifiableSet(sharedArrayInsns),
                Collections.unmodifiableSet(freshArrayInsns),
                Collections.unmodifiableSet(nonEscapingCollectionInsns),
                Collections.unmodifiableSet(timeTaintedLcmps),
                Collections.unmodifiableSet(syncFreeLoopBackEdges)
        );
        analysis.monitorPairing = MonitorPairingAnalyzer.analyze(m, insns, labelToOrdinal);
        return new MethodAnalysisResult(analysis, methodAllowsComputeMaxs);
    }

    private static boolean breaksComputeMaxsForCall(
            int opcode,
            MethodInsnNode min,
            boolean isSkippedNonEscapingCollectionCall
    ) {
        String owner = min.owner;
        String name = min.name;
        String desc = min.desc;
        if (REWRITTEN_TYPES.contains(owner) && "<init>".equals(name)) {
            return true;
        }
        if ("java/util/Date".equals(owner) && "<init>".equals(name)) {
            return true;
        }
        if ("java/util/concurrent/ExecutorCompletionService".equals(owner) && "<init>".equals(name)) {
            return true;
        }
        if ("java/util/concurrent/SubmissionPublisher".equals(owner) && "<init>".equals(name)) {
            return true;
        }
        if (opcode == Opcodes.INVOKEVIRTUAL
                && "java/lang/reflect/Method".equals(owner)
                && "invoke".equals(name)
                && "(Ljava/lang/Object;[Ljava/lang/Object;)Ljava/lang/Object;".equals(desc)) {
            return true;
        }
        if ("java/lang/invoke/VarHandle".equals(owner)) {
            return true;
        }
        if (name != null && name.startsWith("weakCompareAndSet")) {
            return true;
        }
        if (MAP_CHECK_THEN_ACT_METHODS.contains(name)
                && owner != null
                && (owner.endsWith("Map") || owner.endsWith("Hashtable") || owner.endsWith("Properties"))) {
            return true;
        }
        if (!isSkippedNonEscapingCollectionCall && COLLECTION_SHADOW_OWNERS.contains(owner)) {
            return true;
        }
        return false;
    }

    private static boolean callMayAllocateLocal(MethodInsnNode min) {
        String owner = min.owner;
        String name = min.name;
        if (owner == null || name == null) {
            return false;
        }
        if ("java/lang/invoke/VarHandle".equals(owner)) {
            return YIELDING_VARHANDLE_METHODS.contains(name);
        }
        if (owner.startsWith("java/util/concurrent/atomic/")) {
            return true;
        }
        if ("java/lang/reflect/Field".equals(owner) && name.startsWith("set")) {
            return true;
        }
        if ("java/lang/reflect/Method".equals(owner) && "invoke".equals(name)) {
            return true;
        }
        if ("java/lang/invoke/MethodHandles".equals(owner)
                && ("byteArrayViewVarHandle".equals(name) || "byteBufferViewVarHandle".equals(name))) {
            return true;
        }
        if (("java/nio/ByteBuffer".equals(owner) || "java/nio/MappedByteBuffer".equals(owner))
                && ("duplicate".equals(name) || "slice".equals(name)
                        || "asReadOnlyBuffer".equals(name) || "alignedSlice".equals(name))) {
            return true;
        }
        if ("java/lang/invoke/MethodHandles$Lookup".equals(owner)
                && (name.startsWith("find") || name.startsWith("unreflect"))) {
            return true;
        }
        if ("sun/misc/Unsafe".equals(owner) || "jdk/internal/misc/Unsafe".equals(owner)) {
            return true;
        }
        if ("java/util/concurrent/CompletableFuture".equals(owner)
                || "java/util/concurrent/Executor".equals(owner)
                || "java/util/concurrent/ExecutorService".equals(owner)
                || "java/util/concurrent/ScheduledExecutorService".equals(owner)
                || "java/util/concurrent/ForkJoinPool".equals(owner)
                || "java/util/concurrent/ThreadPoolExecutor".equals(owner)
                || "java/util/concurrent/ScheduledThreadPoolExecutor".equals(owner)) {
            return true;
        }
        return false;
    }

    private static int backwardTargetOrdinal(
            LabelNode lbl,
            int backEdgeOrd,
            Map<LabelNode, Integer> labelToOrdinal
    ) {
        if (lbl == null) {
            return -1;
        }
        Integer targetObj = labelToOrdinal.get(lbl);
        if (targetObj == null) {
            return -1;
        }
        int t = targetObj.intValue();
        return (t >= 0 && t <= backEdgeOrd) ? t : -1;
    }

    private static int[] buildLoopYieldPrefix(
            List<AbstractInsnNode> insns,
            String className,
            ClassSummaryIndex summaryIndex,
            Set<String> finalFields,
            Set<String> volatileFields,
            Set<String> syntheticFields,
            Set<String> localEfFields,
            Set<Integer> sharedArrayInsns,
            boolean syncGranularity
    ) {
        int n = insns.size();
        int[] prefix = new int[n + 1];
        for (int k = 0; k < n; k++) {
            int yield = isInsnLoopYieldPoint(
                    k,
                    insns.get(k),
                    className,
                    summaryIndex,
                    finalFields,
                    volatileFields,
                    syntheticFields,
                    localEfFields,
                    sharedArrayInsns,
                    syncGranularity
            ) ? 1 : 0;
            prefix[k + 1] = prefix[k] + yield;
        }
        return prefix;
    }

    private static boolean isInsnLoopYieldPoint(
            int ord,
            AbstractInsnNode insn,
            String className,
            ClassSummaryIndex summaryIndex,
            Set<String> finalFields,
            Set<String> volatileFields,
            Set<String> syntheticFields,
            Set<String> localEfFields,
            Set<Integer> sharedArrayInsns,
            boolean syncGranularity
    ) {
        int op = insn.getOpcode();
        if (op == Opcodes.MONITORENTER || op == Opcodes.MONITOREXIT) {
            return true;
        }
        if (insn instanceof MethodInsnNode) {
            MethodInsnNode min = (MethodInsnNode) insn;
            if (isLoopYieldingCall(min.owner, min.name, min.desc)
                    || (min.owner != null && min.owner.startsWith("dev/rewind/rt/"))) {
                return true;
            }
            if (!summaryIndex.isEmpty()) {
                int cf = summaryIndex.getMethodFlags(min.owner, min.name, min.desc);
                if (cf >= 0) {
                    if ((cf & ClassSummaryIndex.FLAG_HAS_SYNC) != 0) {
                        return true;
                    }
                    if (!syncGranularity
                            && (cf & (ClassSummaryIndex.FLAG_READS_SHARED | ClassSummaryIndex.FLAG_WRITES_SHARED)) != 0) {
                        return true;
                    }
                }
            }
        } else if (insn instanceof FieldInsnNode) {
            FieldInsnNode fin = (FieldInsnNode) insn;
            if (syncGranularity) {
                if (className.equals(fin.owner) && volatileFields.contains(fin.name)) {
                    return true;
                }
            } else {
                if (!isSkippedNonSharedField(
                        className, fin.owner, fin.name, finalFields, syntheticFields, localEfFields, summaryIndex)) {
                    return true;
                }
            }
        } else if (!syncGranularity && (isArrayLoadOpcode(op) || isArrayStoreOpcode(op))) {
            if (sharedArrayInsns.contains(Integer.valueOf(ord))) {
                return true;
            }
        }
        return false;
    }

    private static boolean isLoopYieldingCall(String owner, String name, String desc) {
        if (owner == null || name == null) {
            return false;
        }
        if ("wait".equals(name) && ("()V".equals(desc) || "(J)V".equals(desc) || "(JI)V".equals(desc))) {
            return true;
        }
        if (("notify".equals(name) || "notifyAll".equals(name)) && "()V".equals(desc)) {
            return true;
        }
        if (AqsCallSiteRewriter.entryPointArgKind(name, desc) != 0) {
            return true;
        }
        if ("java/lang/Thread".equals(owner)) {
            return YIELDING_THREAD_METHODS.contains(name);
        }
        if ("java/util/concurrent/locks/LockSupport".equals(owner)) {
            return name.startsWith("park") || "unpark".equals(name);
        }
        if ("java/lang/invoke/VarHandle".equals(owner)) {
            return YIELDING_VARHANDLE_METHODS.contains(name);
        }
        if (owner.startsWith("java/util/concurrent/atomic/")) {
            return YIELDING_ATOMIC_OWNERS.contains(owner)
                    && (YIELDING_ATOMIC_EXACT_METHODS.contains(name)
                            || name.startsWith("weakCompareAndSet")
                            || name.startsWith("compareAndExchange")
                            || name.startsWith("getAnd")
                            || name.endsWith("AndGet"));
        }
        if (owner.startsWith("java/util/concurrent/locks/")) {
            return YIELDING_LOCK_METHODS.contains(name);
        }
        if ("java/util/concurrent/CountDownLatch".equals(owner)) {
            return "await".equals(name) || "countDown".equals(name);
        }
        if ("java/util/concurrent/Semaphore".equals(owner)) {
            return name.startsWith("acquire")
                    || name.startsWith("tryAcquire")
                    || "release".equals(name)
                    || "drainPermits".equals(name);
        }
        if ("java/util/concurrent/CyclicBarrier".equals(owner)) {
            return "await".equals(name) || "reset".equals(name);
        }
        if ("java/util/concurrent/Phaser".equals(owner)) {
            return name.startsWith("arrive")
                    || name.startsWith("await")
                    || "register".equals(name)
                    || "bulkRegister".equals(name)
                    || "forceTermination".equals(name);
        }
        if ("java/util/concurrent/Exchanger".equals(owner)) {
            return "exchange".equals(name);
        }
        if (YIELDING_QUEUE_OWNERS.contains(owner)) {
            return YIELDING_QUEUE_METHODS.contains(name);
        }
        if (YIELDING_FUTURE_OWNERS.contains(owner)) {
            return YIELDING_FUTURE_METHODS.contains(name);
        }
        if (YIELDING_EXECUTOR_OWNERS.contains(owner)) {
            return YIELDING_EXECUTOR_METHODS.contains(name);
        }
        return false;
    }

    private static boolean isSkippedNonSharedField(
            String currentClass,
            String owner,
            String fieldName,
            Set<String> finalFields,
            Set<String> syntheticFields,
            Set<String> localEfFields,
            ClassSummaryIndex summaryIndex
    ) {
        if (fieldName == null || fieldName.startsWith("$")) {
            return true;
        }
        if (currentClass.equals(owner)) {
            if (finalFields.contains(fieldName) || syntheticFields.contains(fieldName)) {
                return true;
            }
            if (localEfFields.contains(fieldName) && !RewindHooks.isFieldInvalidated(currentClass, fieldName)) {
                return true;
            }
        }
        return summaryIndex != null && !summaryIndex.isEmpty() && summaryIndex.isEffectivelyFinalField(owner, fieldName);
    }

    private static boolean isSyncCall(String owner, String name, String desc) {
        if (owner == null || name == null) {
            return false;
        }
        if ("java/lang/Thread".equals(owner)
                || "java/util/concurrent/locks/LockSupport".equals(owner)
                || owner.startsWith("java/util/concurrent/")) {
            return true;
        }
        // F-JVMSEM-09: a possible AQS subclass acquire*/release* call site is rewritten, never raw-copied.
        if (AqsCallSiteRewriter.entryPointArgKind(name, desc) != 0) {
            return true;
        }
        if ("wait".equals(name) && ("()V".equals(desc) || "(J)V".equals(desc) || "(JI)V".equals(desc))) {
            return true;
        }
        return ("notify".equals(name) || "notifyAll".equals(name)) && "()V".equals(desc);
    }

    private static boolean isEnvOrClockCall(String owner, String name, String desc) {
        if (owner == null || name == null) {
            return false;
        }
        if ("java/lang/System".equals(owner)) {
            return "nanoTime".equals(name)
                    || "currentTimeMillis".equals(name)
                    || "getenv".equals(name)
                    || "getProperty".equals(name)
                    || "getProperties".equals(name)
                    || "identityHashCode".equals(name)
                    || "lineSeparator".equals(name)
                    || "console".equals(name)
                    || "getSecurityManager".equals(name);
        }
        if (("java/lang/Boolean".equals(owner) && "getBoolean".equals(name))
                || ("java/lang/Integer".equals(owner) && "getInteger".equals(name))
                || ("java/lang/Long".equals(owner) && "getLong".equals(name))
                || ("java/nio/charset/Charset".equals(owner) && "defaultCharset".equals(name))) {
            return true;
        }
        if (owner.startsWith("java/time/")
                || owner.startsWith("java/net/")
                || owner.startsWith("java/nio/channels/")) {
            return true;
        }
        if ("java/util/TimeZone".equals(owner)
                || "java/util/Locale".equals(owner)
                || "java/util/Calendar".equals(owner)
                || "java/util/Random".equals(owner)
                || "java/util/concurrent/ThreadLocalRandom".equals(owner)
                || "java/security/SecureRandom".equals(owner)
                || "java/nio/file/Files".equals(owner)
                || "java/io/File".equals(owner)
                || "java/lang/ProcessBuilder".equals(owner)) {
            return true;
        }
        if ("java/util/Date".equals(owner) && ("<init>".equals(name) || "getTime".equals(name))) {
            return true;
        }
        if (("java/lang/Math".equals(owner) || "java/lang/StrictMath".equals(owner)) && "random".equals(name)) {
            return true;
        }
        if ("java/util/UUID".equals(owner) && "randomUUID".equals(name)) {
            return true;
        }
        if ("java/lang/Runtime".equals(owner) && ("availableProcessors".equals(name) || "exec".equals(name))) {
            return true;
        }
        if ("java/lang/Object".equals(owner) && "hashCode".equals(name) && "()I".equals(desc)) {
            return true;
        }
        if ("java/util/Objects".equals(owner) && ("hash".equals(name) || "hashCode".equals(name))) {
            return true;
        }
        if ("java/util/Arrays".equals(owner) && name.startsWith("hashCode")) {
            return true;
        }
        if ("java/lang/Class".equals(owner) && name.startsWith("getDeclared")) {
            return true;
        }
        return false;
    }

    private static final int CL_UNINIT = 0;
    private static final int CL_CONST = 1;
    private static final int CL_DYNAMIC = 2;
    private static final int CL_ASSERT_STATUS = 4;
    private static final int CL_ENUM_NEW = 8;

    private static final class ClinitCheckOutcome {
        String retireReason;
        int returnTag = CL_CONST;
    }

    /**
     * N-JVM-02: checks whether {@code <clinit>} (or any same-class helper called by it) reads
     * env/system-property/time/randomness/I-O or dynamically initializes non-constant statics.
     */
    private static String analyzeClinitWarmSafety(ClassNode classNode, String className) {
        if (classNode == null || classNode.methods == null) {
            return null;
        }
        MethodNode clinit = null;
        Map<String, MethodNode> ownMethods = new HashMap<>();
        for (MethodNode m : classNode.methods) {
            if (m != null && m.name != null && m.desc != null) {
                if ("<clinit>".equals(m.name) && "()V".equals(m.desc)) {
                    clinit = m;
                }
                ownMethods.put(m.name + m.desc, m);
            }
        }
        if (clinit == null || clinit.instructions == null) {
            return null;
        }
        boolean ownerIsEnum = (classNode.access & Opcodes.ACC_ENUM) != 0;
        Map<String, FieldNode> ownFields = new HashMap<>();
        if (classNode.fields != null) {
            for (FieldNode fn : classNode.fields) {
                if (fn != null && fn.name != null && fn.desc != null) {
                    ownFields.put(fn.name + ":" + fn.desc, fn);
                }
            }
        }
        Set<String> visiting = new HashSet<>();
        ClinitCheckOutcome out = analyzeClinitMethod(
                className, ownerIsEnum, ownFields, ownMethods, clinit, new int[0], visiting, false);
        return out.retireReason;
    }

    private static ClinitCheckOutcome analyzeClinitMethod(
            String className,
            boolean ownerIsEnum,
            Map<String, FieldNode> ownFields,
            Map<String, MethodNode> ownMethods,
            MethodNode m,
            int[] argTags,
            Set<String> visiting,
            boolean inheritedDynamicFlow
    ) {
        ClinitCheckOutcome out = new ClinitCheckOutcome();
        String key = m.name + m.desc;
        if (!visiting.add(key)) {
            out.returnTag = CL_DYNAMIC;
            return out;
        }
        try {
            if (m.instructions == null) {
                return out;
            }
            List<AbstractInsnNode> insns = new ArrayList<>();
            Map<LabelNode, Integer> labelIndex = new HashMap<>();
            int ord = 0;
            for (AbstractInsnNode insn = m.instructions.getFirst(); insn != null; insn = insn.getNext()) {
                if (insn instanceof LabelNode) {
                    labelIndex.put((LabelNode) insn, Integer.valueOf(ord));
                } else if (insn.getOpcode() >= 0) {
                    insns.add(insn);
                    ord++;
                }
            }
            if (insns.isEmpty()) {
                return out;
            }
            int n = insns.size();
            int maxLocals = Math.max(m.maxLocals, Math.max(argTags.length, computeMinLocals(m)));
            int maxStack = Math.max(m.maxStack + 8, 32);

            int[][] inLocals = new int[n][];
            int[][] inStack = new int[n][];
            int[] inSp = new int[n];
            boolean[] inDynFlow = new boolean[n];
            Arrays.fill(inSp, -1);

            inLocals[0] = new int[maxLocals];
            for (int i = 0; i < argTags.length && i < maxLocals; i++) {
                inLocals[0][i] = argTags[i];
            }
            inStack[0] = new int[maxStack];
            inSp[0] = 0;
            inDynFlow[0] = inheritedDynamicFlow;

            ArrayDeque<Integer> worklist = new ArrayDeque<>();
            boolean[] inQueue = new boolean[n];
            worklist.add(Integer.valueOf(0));
            inQueue[0] = true;
            int returnJoined = CL_UNINIT;

            while (!worklist.isEmpty()) {
                int idx = worklist.poll().intValue();
                inQueue[idx] = false;
                AbstractInsnNode insn = insns.get(idx);
                int op = insn.getOpcode();

                int[] locals = inLocals[idx].clone();
                int[] stack = inStack[idx].clone();
                int sp = inSp[idx];
                boolean dynFlow = inDynFlow[idx];
                boolean fallsThrough = true;

                switch (op) {
                    case Opcodes.NOP:
                        break;
                    case Opcodes.ACONST_NULL:
                    case Opcodes.ICONST_M1:
                    case Opcodes.ICONST_0:
                    case Opcodes.ICONST_1:
                    case Opcodes.ICONST_2:
                    case Opcodes.ICONST_3:
                    case Opcodes.ICONST_4:
                    case Opcodes.ICONST_5:
                    case Opcodes.BIPUSH:
                    case Opcodes.SIPUSH:
                    case Opcodes.FCONST_0:
                    case Opcodes.FCONST_1:
                    case Opcodes.FCONST_2:
                        sp = pushInt(stack, sp, CL_CONST);
                        break;
                    case Opcodes.LCONST_0:
                    case Opcodes.LCONST_1:
                    case Opcodes.DCONST_0:
                    case Opcodes.DCONST_1:
                        sp = pushInt(stack, sp, CL_CONST);
                        sp = pushInt(stack, sp, CL_CONST);
                        break;
                    case Opcodes.LDC: {
                        Object cst = ((LdcInsnNode) insn).cst;
                        Handle putStatic = findNonSkippedPutStaticHandle(cst);
                        if (putStatic != null) {
                            out.retireReason = "clinit_methodhandle_static_setter:"
                                    + putStatic.getOwner() + "." + putStatic.getName();
                            return out;
                        }
                        int tag = (cst instanceof ConstantDynamic) ? CL_DYNAMIC : CL_CONST;
                        int slots = (cst instanceof Long || cst instanceof Double) ? 2 : 1;
                        sp = pushInt(stack, sp, tag);
                        if (slots == 2) {
                            sp = pushInt(stack, sp, tag);
                        }
                        break;
                    }
                    case Opcodes.ILOAD:
                    case Opcodes.FLOAD:
                    case Opcodes.ALOAD: {
                        int var = ((VarInsnNode) insn).var;
                        int v = (var >= 0 && var < locals.length) ? locals[var] : CL_DYNAMIC;
                        sp = pushInt(stack, sp, v == CL_UNINIT ? CL_DYNAMIC : v);
                        break;
                    }
                    case Opcodes.LLOAD:
                    case Opcodes.DLOAD: {
                        int var = ((VarInsnNode) insn).var;
                        int v = (var >= 0 && var + 1 < locals.length) ? (locals[var] | locals[var + 1]) : CL_DYNAMIC;
                        int t = (v == CL_UNINIT) ? CL_DYNAMIC : v;
                        sp = pushInt(stack, sp, t);
                        sp = pushInt(stack, sp, t);
                        break;
                    }
                    case Opcodes.ISTORE:
                    case Opcodes.FSTORE:
                    case Opcodes.ASTORE: {
                        if (sp < 1) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        int var = ((VarInsnNode) insn).var;
                        if (var >= 0 && var < locals.length) {
                            locals[var] = stack[sp - 1];
                        }
                        sp -= 1;
                        break;
                    }
                    case Opcodes.LSTORE:
                    case Opcodes.DSTORE: {
                        if (sp < 2) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        int var = ((VarInsnNode) insn).var;
                        if (var >= 0 && var + 1 < locals.length) {
                            locals[var] = stack[sp - 2];
                            locals[var + 1] = stack[sp - 1];
                        }
                        sp -= 2;
                        break;
                    }
                    case Opcodes.POP:
                        if (sp < 1) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        sp -= 1;
                        break;
                    case Opcodes.POP2:
                        if (sp < 2) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        sp -= 2;
                        break;
                    case Opcodes.DUP:
                        if (sp < 1) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        sp = pushInt(stack, sp, stack[sp - 1]);
                        break;
                    case Opcodes.DUP_X1:
                        if (sp < 2) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        if (sp < stack.length) {
                            int v1 = stack[sp - 1];
                            int v2 = stack[sp - 2];
                            stack[sp - 2] = v1;
                            stack[sp - 1] = v2;
                            stack[sp] = v1;
                        }
                        sp += 1;
                        break;
                    case Opcodes.DUP_X2:
                        if (sp < 3) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        if (sp < stack.length) {
                            int v1 = stack[sp - 1];
                            stack[sp] = v1;
                            stack[sp - 1] = stack[sp - 2];
                            stack[sp - 2] = stack[sp - 3];
                            stack[sp - 3] = v1;
                        }
                        sp += 1;
                        break;
                    case Opcodes.DUP2:
                        if (sp < 2) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        if (sp + 1 < stack.length) {
                            stack[sp] = stack[sp - 2];
                            stack[sp + 1] = stack[sp - 1];
                        }
                        sp += 2;
                        break;
                    case Opcodes.DUP2_X1:
                        if (sp < 3) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        if (sp + 1 < stack.length) {
                            int v1 = stack[sp - 1];
                            int v2 = stack[sp - 2];
                            int v3 = stack[sp - 3];
                            stack[sp + 1] = v1;
                            stack[sp] = v2;
                            stack[sp - 1] = v3;
                            stack[sp - 2] = v1;
                            stack[sp - 3] = v2;
                        }
                        sp += 2;
                        break;
                    case Opcodes.DUP2_X2:
                        if (sp < 4) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        if (sp + 1 < stack.length) {
                            int v1 = stack[sp - 1];
                            int v2 = stack[sp - 2];
                            stack[sp + 1] = v1;
                            stack[sp] = v2;
                            stack[sp - 1] = stack[sp - 3];
                            stack[sp - 2] = stack[sp - 4];
                            stack[sp - 3] = v1;
                            stack[sp - 4] = v2;
                        }
                        sp += 2;
                        break;
                    case Opcodes.SWAP:
                        if (sp < 2) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        int sw = stack[sp - 1];
                        stack[sp - 1] = stack[sp - 2];
                        stack[sp - 2] = sw;
                        break;
                    case Opcodes.GETSTATIC: {
                        FieldInsnNode fin = (FieldInsnNode) insn;
                        int fSlots = Type.getType(fin.desc).getSize();
                        int tag = (ownerIsEnum && className.equals(fin.owner) && ("L" + className + ";").equals(fin.desc))
                                ? CL_CONST
                                : CL_DYNAMIC;
                        sp = pushInt(stack, sp, tag);
                        if (fSlots == 2) {
                            sp = pushInt(stack, sp, tag);
                        }
                        break;
                    }
                    case Opcodes.PUTSTATIC: {
                        FieldInsnNode fin = (FieldInsnNode) insn;
                        int fSlots = Type.getType(fin.desc).getSize();
                        if (sp < fSlots) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        int valTag = stack[sp - fSlots];
                        if (fSlots == 2) {
                            valTag |= stack[sp - 1];
                        }
                        sp -= fSlots;
                        boolean verifiedSafeSynth = fin.owner.equals(className)
                                && isVerifiedSafeSyntheticClinitField(ownerIsEnum, fin.name, fin.desc, ownFields);
                        boolean knownImmutableOrSelf = dev.rewind.rt.RewindStaticUndoLog.isKnownImmutableDescriptor(fin.desc);
                        if (!verifiedSafeSynth && (dynFlow || valTag != CL_CONST) && knownImmutableOrSelf) {
                            out.retireReason = "clinit_dynamic_putstatic:" + fin.owner + "." + fin.name;
                            return out;
                        }
                        break;
                    }
                    case Opcodes.GETFIELD: {
                        FieldInsnNode fin = (FieldInsnNode) insn;
                        if (sp < 1) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        sp -= 1;
                        int fSlots = Type.getType(fin.desc).getSize();
                        sp = pushInt(stack, sp, CL_DYNAMIC);
                        if (fSlots == 2) {
                            sp = pushInt(stack, sp, CL_DYNAMIC);
                        }
                        break;
                    }
                    case Opcodes.PUTFIELD: {
                        FieldInsnNode fin = (FieldInsnNode) insn;
                        int fSlots = Type.getType(fin.desc).getSize();
                        if (sp < 1 + fSlots) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        sp -= (1 + fSlots);
                        break;
                    }
                    case Opcodes.NEW: {
                        String desc = ((TypeInsnNode) insn).desc;
                        int tag = (ownerIsEnum && className.equals(desc)) ? CL_ENUM_NEW : CL_DYNAMIC;
                        sp = pushInt(stack, sp, tag);
                        break;
                    }
                    case Opcodes.NEWARRAY:
                    case Opcodes.ANEWARRAY:
                    case Opcodes.ARRAYLENGTH:
                        if (sp < 1) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        stack[sp - 1] = CL_DYNAMIC;
                        break;
                    case Opcodes.MULTIANEWARRAY: {
                        int dims = ((MultiANewArrayInsnNode) insn).dims;
                        if (sp < dims) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        sp -= dims;
                        sp = pushInt(stack, sp, CL_DYNAMIC);
                        break;
                    }
                    case Opcodes.IALOAD:
                    case Opcodes.FALOAD:
                    case Opcodes.AALOAD:
                    case Opcodes.BALOAD:
                    case Opcodes.CALOAD:
                    case Opcodes.SALOAD:
                        if (sp < 2) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        stack[sp - 2] = CL_DYNAMIC;
                        sp -= 1;
                        break;
                    case Opcodes.LALOAD:
                    case Opcodes.DALOAD:
                        if (sp < 2) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        stack[sp - 2] = CL_DYNAMIC;
                        stack[sp - 1] = CL_DYNAMIC;
                        break;
                    case Opcodes.IASTORE:
                    case Opcodes.FASTORE:
                    case Opcodes.AASTORE:
                    case Opcodes.BASTORE:
                    case Opcodes.CASTORE:
                    case Opcodes.SASTORE:
                        if (sp < 3) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        sp -= 3;
                        break;
                    case Opcodes.LASTORE:
                    case Opcodes.DASTORE:
                        if (sp < 4) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        sp -= 4;
                        break;
                    case Opcodes.CHECKCAST:
                    case Opcodes.INEG:
                    case Opcodes.FNEG:
                    case Opcodes.I2B:
                    case Opcodes.I2C:
                    case Opcodes.I2S:
                        if (sp < 1) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        if (stack[sp - 1] != CL_CONST) {
                            stack[sp - 1] = CL_DYNAMIC;
                        }
                        break;
                    case Opcodes.INSTANCEOF:
                        if (sp < 1) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        stack[sp - 1] = (stack[sp - 1] == CL_CONST) ? CL_CONST : CL_DYNAMIC;
                        break;
                    case Opcodes.I2F:
                        if (sp < 1) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        stack[sp - 1] = (stack[sp - 1] == CL_CONST) ? CL_CONST : CL_DYNAMIC;
                        break;
                    case Opcodes.F2I:
                        if (sp < 1) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        stack[sp - 1] = (stack[sp - 1] == CL_CONST) ? CL_CONST : CL_DYNAMIC;
                        break;
                    case Opcodes.INVOKEVIRTUAL:
                    case Opcodes.INVOKESPECIAL:
                    case Opcodes.INVOKESTATIC:
                    case Opcodes.INVOKEINTERFACE: {
                        MethodInsnNode min = (MethodInsnNode) insn;
                        if (isClinitEnvOrNondetCall(min.owner, min.name, min.desc)) {
                            out.retireReason = "clinit_env:" + min.owner + "." + min.name;
                            return out;
                        }
                        Type[] paramTypes = Type.getArgumentTypes(min.desc);
                        Type retType = Type.getReturnType(min.desc);
                        int argSlots = 0;
                        for (Type pt : paramTypes) {
                            argSlots += pt.getSize();
                        }
                        int totalPop = argSlots + (op == Opcodes.INVOKESTATIC ? 0 : 1);
                        if (sp < totalPop) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        int base = sp - totalPop;
                        boolean allArgsConst = true;
                        int[] helperArgs = null;
                        int cursor = base;
                        if (op != Opcodes.INVOKESTATIC) {
                            cursor++;
                        }
                        if (min.owner.equals(className)) {
                            helperArgs = new int[totalPop];
                            for (int k = 0; k < totalPop; k++) {
                                helperArgs[k] = stack[base + k];
                            }
                        }
                        for (Type pt : paramTypes) {
                            int t = stack[cursor];
                            if (pt.getSize() == 2) {
                                t |= stack[cursor + 1];
                            }
                            if (t != CL_CONST) {
                                allArgsConst = false;
                            }
                            cursor += pt.getSize();
                        }
                        int recvTag = (op != Opcodes.INVOKESTATIC) ? stack[base] : CL_CONST;
                        sp = base;

                        if (op == Opcodes.INVOKESPECIAL && "<init>".equals(min.name)
                                && ownerIsEnum && className.equals(min.owner)) {
                            MethodNode ctor = ownMethods.get(min.name + min.desc);
                            if (ctor != null) {
                                if (helperArgs != null && helperArgs.length > 0) {
                                    helperArgs[0] = CL_CONST;
                                }
                                ClinitCheckOutcome sub = analyzeClinitMethod(
                                        className, true, ownFields, ownMethods, ctor, helperArgs, visiting, dynFlow);
                                if (sub.retireReason != null) {
                                    out.retireReason = sub.retireReason;
                                    return out;
                                }
                            }
                            if (allArgsConst && (recvTag & CL_ENUM_NEW) != 0) {
                                for (int k = sp - 1; k >= 0; k--) {
                                    if ((stack[k] & CL_ENUM_NEW) != 0) {
                                        stack[k] = CL_CONST;
                                    }
                                }
                            }
                        } else if ((op == Opcodes.INVOKESTATIC || op == Opcodes.INVOKESPECIAL)
                                && min.owner.equals(className)) {
                            MethodNode helper = ownMethods.get(min.name + min.desc);
                            if (helper != null) {
                                ClinitCheckOutcome sub = analyzeClinitMethod(
                                        className, ownerIsEnum, ownFields, ownMethods, helper, helperArgs, visiting, dynFlow);
                                if (sub.retireReason != null) {
                                    out.retireReason = sub.retireReason;
                                    return out;
                                }
                                if (retType.getSort() != Type.VOID) {
                                    int rTag = (sub.returnTag == CL_CONST) ? CL_CONST : CL_DYNAMIC;
                                    sp = pushInt(stack, sp, rTag);
                                    if (retType.getSize() == 2) {
                                        sp = pushInt(stack, sp, rTag);
                                    }
                                }
                            } else if (retType.getSort() != Type.VOID) {
                                sp = pushInt(stack, sp, CL_DYNAMIC);
                                if (retType.getSize() == 2) {
                                    sp = pushInt(stack, sp, CL_DYNAMIC);
                                }
                            }
                        } else if (retType.getSort() != Type.VOID) {
                            int resTag = CL_DYNAMIC;
                            if ("java/lang/Class".equals(min.owner) && "desiredAssertionStatus".equals(min.name)
                                    && "()Z".equals(min.desc)) {
                                resTag = CL_ASSERT_STATUS;
                            } else if (op == Opcodes.INVOKESTATIC
                                    && BOXED_PRIMITIVE_OWNERS.contains(min.owner)
                                    && ("valueOf".equals(min.name) || isPureJdkValueMethod(min.owner, min.name, min.desc))
                                    && allArgsConst) {
                                resTag = CL_CONST;
                            } else if (op == Opcodes.INVOKESTATIC
                                    && isPureJdkValueMethod(min.owner, min.name, min.desc)
                                    && allArgsConst) {
                                resTag = CL_CONST;
                            } else if (op != Opcodes.INVOKESTATIC && recvTag == CL_CONST && allArgsConst
                                    && isPureJdkValueMethod(min.owner, min.name, min.desc)) {
                                resTag = CL_CONST;
                            }
                            sp = pushInt(stack, sp, resTag);
                            if (retType.getSize() == 2) {
                                sp = pushInt(stack, sp, resTag);
                            }
                        }
                        break;
                    }
                    case Opcodes.INVOKEDYNAMIC: {
                        InvokeDynamicInsnNode indy = (InvokeDynamicInsnNode) insn;
                        Handle putStatic = findNonSkippedPutStaticHandle(indy.bsm);
                        if (putStatic == null && indy.bsmArgs != null) {
                            for (Object arg : indy.bsmArgs) {
                                putStatic = findNonSkippedPutStaticHandle(arg);
                                if (putStatic != null) {
                                    break;
                                }
                            }
                        }
                        if (putStatic != null) {
                            out.retireReason = "clinit_methodhandle_static_setter:"
                                    + putStatic.getOwner() + "." + putStatic.getName();
                            return out;
                        }
                        Type[] paramTypes = Type.getArgumentTypes(indy.desc);
                        Type retType = Type.getReturnType(indy.desc);
                        int argSlots = 0;
                        for (Type pt : paramTypes) {
                            argSlots += pt.getSize();
                        }
                        if (sp < argSlots) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        int base = sp - argSlots;
                        boolean allArgsConst = true;
                        int cursor = base;
                        for (Type pt : paramTypes) {
                            int t = stack[cursor];
                            if (pt.getSize() == 2) {
                                t |= stack[cursor + 1];
                            }
                            if (t != CL_CONST) {
                                allArgsConst = false;
                            }
                            cursor += pt.getSize();
                        }
                        sp = base;
                        boolean pureConcat = indy.bsm != null
                                && "java/lang/invoke/StringConcatFactory".equals(indy.bsm.getOwner())
                                && allArgsConst;
                        if (retType.getSort() != Type.VOID) {
                            int rTag = pureConcat ? CL_CONST : CL_DYNAMIC;
                            sp = pushInt(stack, sp, rTag);
                            if (retType.getSize() == 2) {
                                sp = pushInt(stack, sp, rTag);
                            }
                        }
                        break;
                    }
                    case Opcodes.GOTO: {
                        fallsThrough = false;
                        LabelNode lbl = ((JumpInsnNode) insn).label;
                        Integer t = lbl != null ? labelIndex.get(lbl) : null;
                        if (t != null && t.intValue() < n) {
                            if (!mergeClinitState(t.intValue(), locals, stack, sp, dynFlow,
                                    inLocals, inStack, inSp, inDynFlow, worklist, inQueue)) {
                                out.retireReason = "clinit_dynamic:" + className;
                                return out;
                            }
                        }
                        break;
                    }
                    case Opcodes.IFEQ:
                    case Opcodes.IFNE:
                    case Opcodes.IFLT:
                    case Opcodes.IFGE:
                    case Opcodes.IFGT:
                    case Opcodes.IFLE:
                    case Opcodes.IFNULL:
                    case Opcodes.IFNONNULL: {
                        if (sp < 1) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        int condTag = stack[sp - 1];
                        sp -= 1;
                        boolean branchDyn = dynFlow || ((condTag & CL_ASSERT_STATUS) == 0 && condTag != CL_CONST);
                        LabelNode lbl = ((JumpInsnNode) insn).label;
                        Integer t = lbl != null ? labelIndex.get(lbl) : null;
                        if (t != null && t.intValue() < n) {
                            if (!mergeClinitState(t.intValue(), locals, stack, sp, branchDyn,
                                    inLocals, inStack, inSp, inDynFlow, worklist, inQueue)) {
                                out.retireReason = "clinit_dynamic:" + className;
                                return out;
                            }
                        }
                        if (idx + 1 < n) {
                            if (!mergeClinitState(idx + 1, locals, stack, sp, branchDyn,
                                    inLocals, inStack, inSp, inDynFlow, worklist, inQueue)) {
                                out.retireReason = "clinit_dynamic:" + className;
                                return out;
                            }
                        }
                        fallsThrough = false;
                        break;
                    }
                    case Opcodes.IF_ICMPEQ:
                    case Opcodes.IF_ICMPNE:
                    case Opcodes.IF_ICMPLT:
                    case Opcodes.IF_ICMPGE:
                    case Opcodes.IF_ICMPGT:
                    case Opcodes.IF_ICMPLE:
                    case Opcodes.IF_ACMPEQ:
                    case Opcodes.IF_ACMPNE: {
                        if (sp < 2) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        int t1 = stack[sp - 1];
                        int t2 = stack[sp - 2];
                        sp -= 2;
                        boolean branchDyn = dynFlow || (t1 != CL_CONST || t2 != CL_CONST);
                        LabelNode lbl = ((JumpInsnNode) insn).label;
                        Integer t = lbl != null ? labelIndex.get(lbl) : null;
                        if (t != null && t.intValue() < n) {
                            if (!mergeClinitState(t.intValue(), locals, stack, sp, branchDyn,
                                    inLocals, inStack, inSp, inDynFlow, worklist, inQueue)) {
                                out.retireReason = "clinit_dynamic:" + className;
                                return out;
                            }
                        }
                        if (idx + 1 < n) {
                            if (!mergeClinitState(idx + 1, locals, stack, sp, branchDyn,
                                    inLocals, inStack, inSp, inDynFlow, worklist, inQueue)) {
                                out.retireReason = "clinit_dynamic:" + className;
                                return out;
                            }
                        }
                        fallsThrough = false;
                        break;
                    }
                    case Opcodes.TABLESWITCH: {
                        if (sp < 1) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        int condTag = stack[sp - 1];
                        sp -= 1;
                        boolean branchDyn = dynFlow || condTag != CL_CONST;
                        TableSwitchInsnNode tsin = (TableSwitchInsnNode) insn;
                        fallsThrough = false;
                        if (!propagateClinitSwitch(tsin.dflt, tsin.labels, labelIndex, n, locals, stack, sp, branchDyn,
                                inLocals, inStack, inSp, inDynFlow, worklist, inQueue)) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        break;
                    }
                    case Opcodes.LOOKUPSWITCH: {
                        if (sp < 1) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        int condTag = stack[sp - 1];
                        sp -= 1;
                        boolean branchDyn = dynFlow || condTag != CL_CONST;
                        LookupSwitchInsnNode lsin = (LookupSwitchInsnNode) insn;
                        fallsThrough = false;
                        if (!propagateClinitSwitch(lsin.dflt, lsin.labels, labelIndex, n, locals, stack, sp, branchDyn,
                                inLocals, inStack, inSp, inDynFlow, worklist, inQueue)) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        break;
                    }
                    case Opcodes.IRETURN:
                    case Opcodes.FRETURN:
                    case Opcodes.ARETURN:
                        fallsThrough = false;
                        if (sp < 1) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        returnJoined |= (dynFlow ? CL_DYNAMIC : stack[sp - 1]);
                        sp -= 1;
                        break;
                    case Opcodes.LRETURN:
                    case Opcodes.DRETURN:
                        fallsThrough = false;
                        if (sp < 2) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        returnJoined |= (dynFlow ? CL_DYNAMIC : (stack[sp - 2] | stack[sp - 1]));
                        sp -= 2;
                        break;
                    case Opcodes.RETURN:
                    case Opcodes.ATHROW:
                        fallsThrough = false;
                        break;
                    case Opcodes.IINC:
                        break;
                    default:
                        sp = applyClinitNumericOp(op, stack, sp);
                        if (sp < 0) {
                            out.retireReason = "clinit_dynamic:" + className;
                            return out;
                        }
                        break;
                }

                if (m.tryCatchBlocks != null && !m.tryCatchBlocks.isEmpty()) {
                    for (TryCatchBlockNode tcb : m.tryCatchBlocks) {
                        if (tcb == null || tcb.start == null || tcb.end == null || tcb.handler == null) {
                            continue;
                        }
                        Integer startOrd = labelIndex.get(tcb.start);
                        Integer endOrd = labelIndex.get(tcb.end);
                        Integer handlerOrd = labelIndex.get(tcb.handler);
                        if (startOrd != null && endOrd != null && handlerOrd != null
                                && idx >= startOrd.intValue() && idx < endOrd.intValue()
                                && handlerOrd.intValue() < n) {
                            int[] exStack = new int[maxStack];
                            exStack[0] = CL_DYNAMIC;
                            if (!mergeClinitState(handlerOrd.intValue(), locals, exStack, 1, true,
                                    inLocals, inStack, inSp, inDynFlow, worklist, inQueue)) {
                                out.retireReason = "clinit_dynamic:" + className;
                                return out;
                            }
                        }
                    }
                }

                if (fallsThrough && idx + 1 < n) {
                    if (!mergeClinitState(idx + 1, locals, stack, sp, dynFlow,
                            inLocals, inStack, inSp, inDynFlow, worklist, inQueue)) {
                        out.retireReason = "clinit_dynamic:" + className;
                        return out;
                    }
                }
            }
            out.returnTag = (returnJoined == CL_CONST) ? CL_CONST : CL_DYNAMIC;
            return out;
        } finally {
            visiting.remove(key);
        }
    }

    private static boolean isVerifiedSafeSyntheticClinitField(
            boolean ownerIsEnum, String name, String desc, Map<String, FieldNode> ownFields) {
        FieldNode fn = ownFields.get(name + ":" + desc);
        if (fn == null) {
            return false;
        }
        boolean isSynth = (fn.access & Opcodes.ACC_SYNTHETIC) != 0;
        boolean isFinal = (fn.access & Opcodes.ACC_FINAL) != 0;
        if ("$assertionsDisabled".equals(name) && "Z".equals(desc)) {
            return isSynth && isFinal;
        }
        if (("$VALUES".equals(name) || "ENUM$VALUES".equals(name)) && ownerIsEnum && isFinal) {
            return isSynth || desc.startsWith("[L");
        }
        if ((name.startsWith("$SwitchMap$") || name.startsWith("$SWITCH_TABLE$")) && "[I".equals(desc)) {
            return isSynth;
        }
        if ("$jacocoData".equals(name) && "[Z".equals(desc)) {
            return isSynth;
        }
        return false;
    }

    private static boolean isClinitEnvOrNondetCall(String owner, String name, String desc) {
        if (owner == null || name == null) {
            return false;
        }
        if (isEnvOrClockCall(owner, name, desc)) {
            if ("java/time/Clock".equals(owner) && "systemUTC".equals(name)) {
                return false;
            }
            if ("java/lang/Object".equals(owner) && "hashCode".equals(name)) {
                return false;
            }
            if ("java/util/Objects".equals(owner) && ("hash".equals(name) || "hashCode".equals(name))) {
                return false;
            }
            if ("java/util/Arrays".equals(owner) && name.startsWith("hashCode")) {
                return false;
            }
            if ("java/lang/Class".equals(owner) && name.startsWith("getDeclared")) {
                return false;
            }
            return true;
        }
        if ("java/lang/Runtime".equals(owner)
                && ("freeMemory".equals(name) || "totalMemory".equals(name) || "maxMemory".equals(name))) {
            return true;
        }
        if ("java/util/SplittableRandom".equals(owner)
                || "java/util/ResourceBundle".equals(owner)
                || "java/util/ServiceLoader".equals(owner)
                || owner.startsWith("java/util/prefs/")
                || owner.startsWith("java/lang/management/")
                || "java/io/FileInputStream".equals(owner)
                || "java/io/FileReader".equals(owner)
                || "java/io/FileOutputStream".equals(owner)
                || "java/io/FileWriter".equals(owner)
                || "java/nio/file/Path".equals(owner)
                || "java/nio/file/Paths".equals(owner)
                || "java/lang/ClassLoader".equals(owner)
                || "sun/misc/Unsafe".equals(owner)
                || "jdk/internal/misc/Unsafe".equals(owner)) {
            return true;
        }
        if ("java/lang/Class".equals(owner)
                && ("forName".equals(name) || "getResource".equals(name)
                || "getResourceAsStream".equals(name) || "getClassLoader".equals(name))) {
            return true;
        }
        return false;
    }

    private static Handle findNonSkippedPutStaticHandle(Object cst) {
        if (cst instanceof Handle) {
            Handle h = (Handle) cst;
            if (h.getTag() == Opcodes.H_PUTSTATIC) {
                String owner = h.getOwner();
                if (owner != null && !owner.isEmpty()
                        && !owner.startsWith("java/")
                        && !owner.startsWith("javax/")
                        && !owner.startsWith("jdk/")
                        && !owner.startsWith("sun/")
                        && !owner.startsWith("com/sun/")
                        && !owner.startsWith("org/jacoco/")
                        && !owner.startsWith("dev/rewind/")) {
                    return h;
                }
            }
            return null;
        }
        if (cst instanceof ConstantDynamic) {
            ConstantDynamic condy = (ConstantDynamic) cst;
            Handle h = findNonSkippedPutStaticHandle(condy.getBootstrapMethod());
            if (h != null) {
                return h;
            }
            int count = condy.getBootstrapMethodArgumentCount();
            for (int i = 0; i < count; i++) {
                h = findNonSkippedPutStaticHandle(condy.getBootstrapMethodArgument(i));
                if (h != null) {
                    return h;
                }
            }
        }
        return null;
    }

    private static boolean mergeClinitState(
            int target,
            int[] locals,
            int[] stack,
            int sp,
            boolean dynFlow,
            int[][] inLocals,
            int[][] inStack,
            int[] inSp,
            boolean[] inDynFlow,
            ArrayDeque<Integer> worklist,
            boolean[] inQueue
    ) {
        if (inSp[target] < 0) {
            inLocals[target] = locals.clone();
            inStack[target] = stack.clone();
            inSp[target] = sp;
            inDynFlow[target] = dynFlow;
            if (!inQueue[target]) {
                worklist.add(Integer.valueOf(target));
                inQueue[target] = true;
            }
            return true;
        }
        if (inSp[target] != sp) {
            return false;
        }
        boolean changed = false;
        if (dynFlow && !inDynFlow[target]) {
            inDynFlow[target] = true;
            changed = true;
        }
        int[] tLocals = inLocals[target];
        for (int i = 0; i < locals.length && i < tLocals.length; i++) {
            int merged = tLocals[i] | locals[i];
            if (merged != tLocals[i]) {
                tLocals[i] = merged;
                changed = true;
            }
        }
        int[] tStack = inStack[target];
        for (int i = 0; i < sp; i++) {
            int merged = tStack[i] | stack[i];
            if (merged != tStack[i]) {
                tStack[i] = merged;
                changed = true;
            }
        }
        if (changed && !inQueue[target]) {
            worklist.add(Integer.valueOf(target));
            inQueue[target] = true;
        }
        return true;
    }

    private static boolean propagateClinitSwitch(
            LabelNode dflt,
            List<LabelNode> labels,
            Map<LabelNode, Integer> labelIndex,
            int n,
            int[] locals,
            int[] stack,
            int sp,
            boolean dynFlow,
            int[][] inLocals,
            int[][] inStack,
            int[] inSp,
            boolean[] inDynFlow,
            ArrayDeque<Integer> worklist,
            boolean[] inQueue
    ) {
        if (dflt != null) {
            Integer t = labelIndex.get(dflt);
            if (t != null && t.intValue() < n && !mergeClinitState(
                    t.intValue(), locals, stack, sp, dynFlow, inLocals, inStack, inSp, inDynFlow, worklist, inQueue)) {
                return false;
            }
        }
        if (labels != null) {
            for (LabelNode lbl : labels) {
                if (lbl == null) {
                    continue;
                }
                Integer t = labelIndex.get(lbl);
                if (t != null && t.intValue() < n && !mergeClinitState(
                        t.intValue(), locals, stack, sp, dynFlow, inLocals, inStack, inSp, inDynFlow, worklist, inQueue)) {
                    return false;
                }
            }
        }
        return true;
    }

    private static int applyClinitNumericOp(int op, int[] stack, int sp) {
        switch (op) {
            case Opcodes.IADD:
            case Opcodes.ISUB:
            case Opcodes.IMUL:
            case Opcodes.IDIV:
            case Opcodes.IREM:
            case Opcodes.ISHL:
            case Opcodes.ISHR:
            case Opcodes.IUSHR:
            case Opcodes.IAND:
            case Opcodes.IOR:
            case Opcodes.IXOR:
            case Opcodes.FADD:
            case Opcodes.FSUB:
            case Opcodes.FMUL:
            case Opcodes.FDIV:
            case Opcodes.FREM:
            case Opcodes.FCMPL:
            case Opcodes.FCMPG:
                if (sp < 2) return -1;
                stack[sp - 2] = (stack[sp - 2] == CL_CONST && stack[sp - 1] == CL_CONST) ? CL_CONST : CL_DYNAMIC;
                return sp - 1;
            case Opcodes.LADD:
            case Opcodes.LSUB:
            case Opcodes.LMUL:
            case Opcodes.LDIV:
            case Opcodes.LREM:
            case Opcodes.LAND:
            case Opcodes.LOR:
            case Opcodes.LXOR:
            case Opcodes.DADD:
            case Opcodes.DSUB:
            case Opcodes.DMUL:
            case Opcodes.DDIV:
            case Opcodes.DREM: {
                if (sp < 4) return -1;
                int t = (stack[sp - 4] == CL_CONST && stack[sp - 3] == CL_CONST
                        && stack[sp - 2] == CL_CONST && stack[sp - 1] == CL_CONST) ? CL_CONST : CL_DYNAMIC;
                stack[sp - 4] = t;
                stack[sp - 3] = t;
                return sp - 2;
            }
            case Opcodes.LSHL:
            case Opcodes.LSHR:
            case Opcodes.LUSHR: {
                if (sp < 3) return -1;
                int t = (stack[sp - 3] == CL_CONST && stack[sp - 2] == CL_CONST && stack[sp - 1] == CL_CONST)
                        ? CL_CONST : CL_DYNAMIC;
                stack[sp - 3] = t;
                stack[sp - 2] = t;
                return sp - 1;
            }
            case Opcodes.LNEG:
            case Opcodes.DNEG:
            case Opcodes.L2D:
            case Opcodes.D2L: {
                if (sp < 2) return -1;
                int t = (stack[sp - 2] == CL_CONST && stack[sp - 1] == CL_CONST) ? CL_CONST : CL_DYNAMIC;
                stack[sp - 2] = t;
                stack[sp - 1] = t;
                return sp;
            }
            case Opcodes.I2L:
            case Opcodes.I2D:
            case Opcodes.F2L:
            case Opcodes.F2D: {
                if (sp < 1) return -1;
                int t = stack[sp - 1] == CL_CONST ? CL_CONST : CL_DYNAMIC;
                stack[sp - 1] = t;
                if (sp < stack.length) stack[sp] = t;
                return sp + 1;
            }
            case Opcodes.L2I:
            case Opcodes.L2F:
            case Opcodes.D2I:
            case Opcodes.D2F: {
                if (sp < 2) return -1;
                int t = (stack[sp - 2] == CL_CONST && stack[sp - 1] == CL_CONST) ? CL_CONST : CL_DYNAMIC;
                stack[sp - 2] = t;
                return sp - 1;
            }
            case Opcodes.LCMP:
            case Opcodes.DCMPL:
            case Opcodes.DCMPG: {
                if (sp < 4) return -1;
                int t = (stack[sp - 4] == CL_CONST && stack[sp - 3] == CL_CONST
                        && stack[sp - 2] == CL_CONST && stack[sp - 1] == CL_CONST) ? CL_CONST : CL_DYNAMIC;
                stack[sp - 4] = t;
                return sp - 3;
            }
            default:
                return sp;
        }
    }

    private static boolean isPureJdkValueMethod(String owner, String name, String desc) {
        if (owner == null || name == null) {
            return false;
        }
        if ("java/lang/Math".equals(owner) || "java/lang/StrictMath".equals(owner)) {
            return !"random".equals(name);
        }
        if (BOXED_PRIMITIVE_OWNERS.contains(owner)) {
            return "valueOf".equals(name)
                    || name.endsWith("Value")
                    || "compare".equals(name)
                    || "compareUnsigned".equals(name)
                    || "compareTo".equals(name)
                    || name.startsWith("parse")
                    || "toString".equals(name)
                    || "toHexString".equals(name)
                    || "toBinaryString".equals(name)
                    || "toOctalString".equals(name)
                    || "bitCount".equals(name)
                    || "numberOfLeadingZeros".equals(name)
                    || "numberOfTrailingZeros".equals(name)
                    || "highestOneBit".equals(name)
                    || "lowestOneBit".equals(name)
                    || "reverse".equals(name)
                    || "reverseBytes".equals(name)
                    || "rotateLeft".equals(name)
                    || "rotateRight".equals(name)
                    || "signum".equals(name)
                    || "sum".equals(name)
                    || "max".equals(name)
                    || "min".equals(name)
                    || "equals".equals(name)
                    || "hashCode".equals(name);
        }
        if ("java/lang/String".equals(owner)) {
            return !"intern".equals(name) && !"format".equals(name);
        }
        if ("java/lang/Objects".equals(owner)) {
            return "equals".equals(name)
                    || "deepEquals".equals(name)
                    || "requireNonNull".equals(name)
                    || "nonNull".equals(name)
                    || "isNull".equals(name);
        }
        return false;
    }

    private static final class DataflowResult {
        boolean degraded;
        final Map<Integer, Long> arrayAccesses = new HashMap<>();
        final Map<Integer, Integer> collectionCalls = new HashMap<>();
        final Set<Integer> escapedAllocIds = new HashSet<>();
        final Set<Integer> timeTaintedLcmps = new HashSet<>();
    }

    private static DataflowResult runMethodDataflow(
            MethodNode m,
            List<AbstractInsnNode> insns,
            Map<LabelNode, Integer> labelToOrdinal,
            ClassSummaryIndex summaryIndex
    ) {
        DataflowResult out = new DataflowResult();
        int n = insns.size();
        if (n == 0) {
            return out;
        }

        int maxLocals = Math.max(m.maxLocals, Math.max(1, computeMinLocals(m)));
        int maxStack = Math.max(m.maxStack + 16, 48);

        long[][] inLocals = new long[n][];
        long[][] inStack = new long[n][];
        boolean[][] inTimeLocals = new boolean[n][];
        boolean[][] inTimeStack = new boolean[n][];
        int[] inSp = new int[n];
        Arrays.fill(inSp, -1);

        long[] initLocals = new long[maxLocals];
        initMethodLocals(m, initLocals);
        inLocals[0] = initLocals;
        inStack[0] = new long[maxStack];
        inTimeLocals[0] = new boolean[maxLocals];
        inTimeStack[0] = new boolean[maxStack];
        inSp[0] = 0;

        ArrayDeque<Integer> worklist = new ArrayDeque<>();
        boolean[] inQueue = new boolean[n];
        int[] visits = new int[n];
        worklist.add(Integer.valueOf(0));
        inQueue[0] = true;

        int totalSteps = 0;
        int maxSteps = n * 24 + 512;

        while (!worklist.isEmpty()) {
            if (++totalSteps > maxSteps) {
                out.degraded = true;
                return out;
            }
            int idx = worklist.removeFirst().intValue();
            inQueue[idx] = false;
            if (++visits[idx] > 32) {
                out.degraded = true;
                return out;
            }

            long[] locals = inLocals[idx].clone();
            long[] stack = inStack[idx].clone();
            boolean[] tLocals = inTimeLocals[idx].clone();
            boolean[] tStack = inTimeStack[idx].clone();
            int sp = inSp[idx];

            AbstractInsnNode insn = insns.get(idx);
            int op = insn.getOpcode();
            boolean fallsThrough = true;

            switch (op) {
                case Opcodes.NOP:
                    break;
                case Opcodes.ACONST_NULL:
                    sp = pushSlot(stack, tStack, sp, VAL_NULL, false);
                    break;
                case Opcodes.ICONST_M1:
                case Opcodes.ICONST_0:
                case Opcodes.ICONST_1:
                case Opcodes.ICONST_2:
                case Opcodes.ICONST_3:
                case Opcodes.ICONST_4:
                case Opcodes.ICONST_5:
                case Opcodes.FCONST_0:
                case Opcodes.FCONST_1:
                case Opcodes.FCONST_2:
                case Opcodes.BIPUSH:
                case Opcodes.SIPUSH:
                    sp = pushSlot(stack, tStack, sp, VAL_NONE, false);
                    break;
                case Opcodes.LCONST_0:
                case Opcodes.LCONST_1:
                case Opcodes.DCONST_0:
                case Opcodes.DCONST_1:
                    sp = pushSlot(stack, tStack, sp, VAL_NONE, false);
                    sp = pushSlot(stack, tStack, sp, VAL_NONE, false);
                    break;
                case Opcodes.LDC: {
                    Object cst = ((LdcInsnNode) insn).cst;
                    sp = pushSlot(stack, tStack, sp, VAL_NONE, false);
                    if (cst instanceof Long
                            || cst instanceof Double
                            || (cst instanceof ConstantDynamic && ((ConstantDynamic) cst).getSize() == 2)) {
                        sp = pushSlot(stack, tStack, sp, VAL_NONE, false);
                    }
                    break;
                }
                case Opcodes.ILOAD:
                case Opcodes.FLOAD:
                case Opcodes.ALOAD: {
                    int var = ((VarInsnNode) insn).var;
                    long v = (var >= 0 && var < locals.length) ? locals[var] : VAL_SHARED;
                    sp = pushSlot(stack, tStack, sp, op == Opcodes.ALOAD ? v : VAL_NONE, false);
                    break;
                }
                case Opcodes.LLOAD:
                case Opcodes.DLOAD: {
                    int var = ((VarInsnNode) insn).var;
                    boolean t0 = op == Opcodes.LLOAD && var >= 0 && var < tLocals.length && tLocals[var];
                    boolean t1 = op == Opcodes.LLOAD && var >= 0 && var + 1 < tLocals.length && tLocals[var + 1];
                    sp = pushSlot(stack, tStack, sp, VAL_NONE, t0);
                    sp = pushSlot(stack, tStack, sp, VAL_NONE, t1);
                    break;
                }
                case Opcodes.ISTORE:
                case Opcodes.FSTORE:
                case Opcodes.ASTORE: {
                    if (sp < 1) {
                        out.degraded = true;
                        return out;
                    }
                    long v = stack[--sp];
                    int var = ((VarInsnNode) insn).var;
                    if (var >= 0 && var < locals.length) {
                        locals[var] = op == Opcodes.ASTORE ? v : VAL_NONE;
                        tLocals[var] = false;
                    }
                    break;
                }
                case Opcodes.LSTORE:
                case Opcodes.DSTORE: {
                    if (sp < 2) {
                        out.degraded = true;
                        return out;
                    }
                    boolean t1 = op == Opcodes.LSTORE && tStack[sp - 1];
                    boolean t0 = op == Opcodes.LSTORE && tStack[sp - 2];
                    sp -= 2;
                    int var = ((VarInsnNode) insn).var;
                    if (var >= 0 && var + 1 < locals.length) {
                        locals[var] = VAL_NONE;
                        locals[var + 1] = VAL_NONE;
                        tLocals[var] = t0;
                        tLocals[var + 1] = t1;
                    }
                    break;
                }
                case Opcodes.IALOAD:
                case Opcodes.FALOAD:
                case Opcodes.BALOAD:
                case Opcodes.CALOAD:
                case Opcodes.SALOAD:
                case Opcodes.AALOAD: {
                    if (sp < 2) {
                        out.degraded = true;
                        return out;
                    }
                    long arrRef = stack[sp - 2];
                    recordArrayAccess(out.arrayAccesses, idx, arrRef);
                    sp -= 2;
                    sp = pushSlot(stack, tStack, sp, op == Opcodes.AALOAD ? VAL_SHARED : VAL_NONE, false);
                    break;
                }
                case Opcodes.LALOAD:
                case Opcodes.DALOAD: {
                    if (sp < 2) {
                        out.degraded = true;
                        return out;
                    }
                    long arrRef = stack[sp - 2];
                    recordArrayAccess(out.arrayAccesses, idx, arrRef);
                    sp -= 2;
                    sp = pushSlot(stack, tStack, sp, VAL_NONE, false);
                    sp = pushSlot(stack, tStack, sp, VAL_NONE, false);
                    break;
                }
                case Opcodes.IASTORE:
                case Opcodes.FASTORE:
                case Opcodes.BASTORE:
                case Opcodes.CASTORE:
                case Opcodes.SASTORE:
                case Opcodes.AASTORE: {
                    if (sp < 3) {
                        out.degraded = true;
                        return out;
                    }
                    long val = stack[sp - 1];
                    long arrRef = stack[sp - 3];
                    recordArrayAccess(out.arrayAccesses, idx, arrRef);
                    if (op == Opcodes.AASTORE) {
                        markEscapedIfFresh(out.escapedAllocIds, val);
                    }
                    sp -= 3;
                    break;
                }
                case Opcodes.LASTORE:
                case Opcodes.DASTORE: {
                    if (sp < 4) {
                        out.degraded = true;
                        return out;
                    }
                    long arrRef = stack[sp - 4];
                    recordArrayAccess(out.arrayAccesses, idx, arrRef);
                    sp -= 4;
                    break;
                }
                case Opcodes.POP:
                    if (sp < 1) {
                        out.degraded = true;
                        return out;
                    }
                    sp -= 1;
                    break;
                case Opcodes.POP2:
                    if (sp < 2) {
                        out.degraded = true;
                        return out;
                    }
                    sp -= 2;
                    break;
                case Opcodes.DUP:
                    if (sp < 1) {
                        out.degraded = true;
                        return out;
                    }
                    sp = pushSlot(stack, tStack, sp, stack[sp - 1], tStack[sp - 1]);
                    break;
                case Opcodes.DUP_X1: {
                    if (sp < 2) {
                        out.degraded = true;
                        return out;
                    }
                    long v1 = stack[sp - 1];
                    long v2 = stack[sp - 2];
                    boolean t1 = tStack[sp - 1];
                    boolean t2 = tStack[sp - 2];
                    sp -= 2;
                    sp = pushSlot(stack, tStack, sp, v1, t1);
                    sp = pushSlot(stack, tStack, sp, v2, t2);
                    sp = pushSlot(stack, tStack, sp, v1, t1);
                    break;
                }
                case Opcodes.DUP_X2: {
                    if (sp < 3) {
                        out.degraded = true;
                        return out;
                    }
                    long v1 = stack[sp - 1];
                    long v2 = stack[sp - 2];
                    long v3 = stack[sp - 3];
                    boolean t1 = tStack[sp - 1];
                    boolean t2 = tStack[sp - 2];
                    boolean t3 = tStack[sp - 3];
                    sp -= 3;
                    sp = pushSlot(stack, tStack, sp, v1, t1);
                    sp = pushSlot(stack, tStack, sp, v3, t3);
                    sp = pushSlot(stack, tStack, sp, v2, t2);
                    sp = pushSlot(stack, tStack, sp, v1, t1);
                    break;
                }
                case Opcodes.DUP2: {
                    if (sp < 2) {
                        out.degraded = true;
                        return out;
                    }
                    long v1 = stack[sp - 1];
                    long v2 = stack[sp - 2];
                    boolean t1 = tStack[sp - 1];
                    boolean t2 = tStack[sp - 2];
                    sp = pushSlot(stack, tStack, sp, v2, t2);
                    sp = pushSlot(stack, tStack, sp, v1, t1);
                    break;
                }
                case Opcodes.DUP2_X1: {
                    if (sp < 3) {
                        out.degraded = true;
                        return out;
                    }
                    long v1 = stack[sp - 1];
                    long v2 = stack[sp - 2];
                    long v3 = stack[sp - 3];
                    boolean t1 = tStack[sp - 1];
                    boolean t2 = tStack[sp - 2];
                    boolean t3 = tStack[sp - 3];
                    sp -= 3;
                    sp = pushSlot(stack, tStack, sp, v2, t2);
                    sp = pushSlot(stack, tStack, sp, v1, t1);
                    sp = pushSlot(stack, tStack, sp, v3, t3);
                    sp = pushSlot(stack, tStack, sp, v2, t2);
                    sp = pushSlot(stack, tStack, sp, v1, t1);
                    break;
                }
                case Opcodes.DUP2_X2: {
                    if (sp < 4) {
                        out.degraded = true;
                        return out;
                    }
                    long v1 = stack[sp - 1];
                    long v2 = stack[sp - 2];
                    long v3 = stack[sp - 3];
                    long v4 = stack[sp - 4];
                    boolean t1 = tStack[sp - 1];
                    boolean t2 = tStack[sp - 2];
                    boolean t3 = tStack[sp - 3];
                    boolean t4 = tStack[sp - 4];
                    sp -= 4;
                    sp = pushSlot(stack, tStack, sp, v2, t2);
                    sp = pushSlot(stack, tStack, sp, v1, t1);
                    sp = pushSlot(stack, tStack, sp, v4, t4);
                    sp = pushSlot(stack, tStack, sp, v3, t3);
                    sp = pushSlot(stack, tStack, sp, v2, t2);
                    sp = pushSlot(stack, tStack, sp, v1, t1);
                    break;
                }
                case Opcodes.SWAP: {
                    if (sp < 2) {
                        out.degraded = true;
                        return out;
                    }
                    long tmpV = stack[sp - 1];
                    stack[sp - 1] = stack[sp - 2];
                    stack[sp - 2] = tmpV;
                    boolean tmpT = tStack[sp - 1];
                    tStack[sp - 1] = tStack[sp - 2];
                    tStack[sp - 2] = tmpT;
                    break;
                }
                case Opcodes.NEW: {
                    String type = ((TypeInsnNode) insn).desc;
                    long val = TRACKED_LOCAL_COLLECTION_TYPES.contains(type)
                            ? makeFreshCollection(idx)
                            : VAL_SHARED;
                    sp = pushSlot(stack, tStack, sp, val, false);
                    break;
                }
                case Opcodes.NEWARRAY:
                case Opcodes.ANEWARRAY:
                    if (sp < 1) {
                        out.degraded = true;
                        return out;
                    }
                    sp -= 1;
                    sp = pushSlot(stack, tStack, sp, makeFreshArray(idx), false);
                    break;
                case Opcodes.MULTIANEWARRAY: {
                    int dims = ((MultiANewArrayInsnNode) insn).dims;
                    if (sp < dims) {
                        out.degraded = true;
                        return out;
                    }
                    sp -= dims;
                    sp = pushSlot(stack, tStack, sp, makeFreshArray(idx), false);
                    break;
                }
                case Opcodes.CHECKCAST:
                    if (sp < 1) {
                        out.degraded = true;
                        return out;
                    }
                    break;
                case Opcodes.ARRAYLENGTH:
                case Opcodes.INSTANCEOF:
                    if (sp < 1) {
                        out.degraded = true;
                        return out;
                    }
                    stack[sp - 1] = VAL_NONE;
                    tStack[sp - 1] = false;
                    break;
                case Opcodes.GETSTATIC: {
                    FieldInsnNode fin = (FieldInsnNode) insn;
                    Type ft = Type.getType(fin.desc);
                    long fv = isRefType(ft) ? VAL_SHARED : VAL_NONE;
                    for (int s = 0; s < ft.getSize(); s++) {
                        sp = pushSlot(stack, tStack, sp, fv, false);
                    }
                    break;
                }
                case Opcodes.PUTSTATIC: {
                    FieldInsnNode fin = (FieldInsnNode) insn;
                    int sz = Type.getType(fin.desc).getSize();
                    if (sp < sz) {
                        out.degraded = true;
                        return out;
                    }
                    if (sz == 1) {
                        markEscapedIfFresh(out.escapedAllocIds, stack[sp - 1]);
                    }
                    sp -= sz;
                    break;
                }
                case Opcodes.GETFIELD: {
                    if (sp < 1) {
                        out.degraded = true;
                        return out;
                    }
                    sp -= 1;
                    FieldInsnNode fin = (FieldInsnNode) insn;
                    Type ft = Type.getType(fin.desc);
                    long fv = isRefType(ft) ? VAL_SHARED : VAL_NONE;
                    for (int s = 0; s < ft.getSize(); s++) {
                        sp = pushSlot(stack, tStack, sp, fv, false);
                    }
                    break;
                }
                case Opcodes.PUTFIELD: {
                    FieldInsnNode fin = (FieldInsnNode) insn;
                    int sz = Type.getType(fin.desc).getSize();
                    if (sp < sz + 1) {
                        out.degraded = true;
                        return out;
                    }
                    if (sz == 1) {
                        markEscapedIfFresh(out.escapedAllocIds, stack[sp - 1]);
                    }
                    sp -= sz + 1;
                    break;
                }
                case Opcodes.INVOKEVIRTUAL:
                case Opcodes.INVOKESPECIAL:
                case Opcodes.INVOKESTATIC:
                case Opcodes.INVOKEINTERFACE: {
                    MethodInsnNode min = (MethodInsnNode) insn;
                    Type[] argTypes = Type.getArgumentTypes(min.desc);
                    int argWords = wordsForTypes(argTypes);
                    int needed = argWords + (op == Opcodes.INVOKESTATIC ? 0 : 1);
                    if (sp < needed) {
                        out.degraded = true;
                        return out;
                    }
                    int argStart = sp - argWords;
                    int wordCursor = argStart;
                    for (int a = 0; a < argTypes.length; a++) {
                        int sz = argTypes[a].getSize();
                        if (sz == 1) {
                            long argVal = stack[wordCursor];
                            if (isFreshCollection(argVal)) {
                                out.escapedAllocIds.add(Integer.valueOf(allocId(argVal)));
                            } else if (isFreshArray(argVal)) {
                                if (!isNonEscapingArrayArg(min.owner, min.name, min.desc, a)) {
                                    out.escapedAllocIds.add(Integer.valueOf(allocId(argVal)));
                                }
                            }
                        }
                        wordCursor += sz;
                    }
                    sp = argStart;
                    long recvVal = VAL_SHARED;
                    if (op != Opcodes.INVOKESTATIC) {
                        long recv = stack[--sp];
                        recvVal = recv;
                        if (isFreshCollection(recv)) {
                            if ((op == Opcodes.INVOKEVIRTUAL || op == Opcodes.INVOKEINTERFACE)
                                    && isTrackableCollectionCall(min.name)) {
                                out.collectionCalls.put(Integer.valueOf(idx), Integer.valueOf(allocId(recv)));
                            } else if (COLLECTION_VIEW_ESCAPE_METHODS.contains(min.name)
                                    || (op == Opcodes.INVOKEVIRTUAL
                                            && ("wait".equals(min.name) || "notify".equals(min.name) || "notifyAll".equals(min.name)))) {
                                out.escapedAllocIds.add(Integer.valueOf(allocId(recv)));
                            }
                        } else if (isFreshArray(recv)) {
                            if (!"clone".equals(min.name)) {
                                out.escapedAllocIds.add(Integer.valueOf(allocId(recv)));
                            }
                        }
                    }

                    Type retType = Type.getReturnType(min.desc);
                    if (retType.getSort() != Type.VOID) {
                        boolean isTimeSeed = isTimeSourceMethod(op, min.owner, min.name, min.desc);
                        long retVal = VAL_NONE;
                        if (isRefType(retType)) {
                            if (op == Opcodes.INVOKEVIRTUAL
                                    && "java/lang/StringBuilder".equals(min.owner)
                                    && isFreshCollection(recvVal)
                                    && "Ljava/lang/StringBuilder;".equals(retType.getDescriptor())) {
                                retVal = recvVal;
                            } else if (retType.getSort() == Type.ARRAY
                                    && summaryIndex != null
                                    && !summaryIndex.isEmpty()) {
                                int retCalleeFlags = summaryIndex.getMethodFlags(min.owner, min.name, min.desc);
                                boolean dispatchSafe = retCalleeFlags >= 0
                                        && (op == Opcodes.INVOKESTATIC
                                                || op == Opcodes.INVOKESPECIAL
                                                || (retCalleeFlags & ClassSummaryIndex.FLAG_IS_EFFECTIVELY_FINAL_CLASS) != 0);
                                if (dispatchSafe && (retCalleeFlags & ClassSummaryIndex.FLAG_RETURNS_FRESH) != 0) {
                                    retVal = makeFreshArray(idx);
                                } else {
                                    retVal = VAL_SHARED;
                                }
                            } else {
                                retVal = VAL_SHARED;
                            }
                        }
                        for (int s = 0; s < retType.getSize(); s++) {
                            sp = pushSlot(stack, tStack, sp, retVal, isTimeSeed);
                        }
                    }
                    break;
                }
                case Opcodes.INVOKEDYNAMIC: {
                    InvokeDynamicInsnNode indy = (InvokeDynamicInsnNode) insn;
                    int argWords = wordsForTypes(Type.getArgumentTypes(indy.desc));
                    if (sp < argWords) {
                        out.degraded = true;
                        return out;
                    }
                    for (int k = 0; k < argWords; k++) {
                        markEscapedIfFresh(out.escapedAllocIds, stack[sp - 1 - k]);
                    }
                    sp -= argWords;
                    Type retType = Type.getReturnType(indy.desc);
                    long retVal = isRefType(retType) ? VAL_SHARED : VAL_NONE;
                    for (int s = 0; s < retType.getSize(); s++) {
                        sp = pushSlot(stack, tStack, sp, retVal, false);
                    }
                    break;
                }
                case Opcodes.MONITORENTER:
                case Opcodes.MONITOREXIT:
                    if (sp < 1) {
                        out.degraded = true;
                        return out;
                    }
                    sp -= 1;
                    break;
                case Opcodes.LADD:
                case Opcodes.LSUB:
                case Opcodes.LMUL:
                case Opcodes.LDIV:
                case Opcodes.LREM:
                case Opcodes.LAND:
                case Opcodes.LOR:
                case Opcodes.LXOR: {
                    if (sp < 4) {
                        out.degraded = true;
                        return out;
                    }
                    boolean tainted = tStack[sp - 1] || tStack[sp - 2] || tStack[sp - 3] || tStack[sp - 4];
                    sp -= 4;
                    sp = pushSlot(stack, tStack, sp, VAL_NONE, tainted);
                    sp = pushSlot(stack, tStack, sp, VAL_NONE, tainted);
                    break;
                }
                case Opcodes.LSHL:
                case Opcodes.LSHR:
                case Opcodes.LUSHR: {
                    if (sp < 3) {
                        out.degraded = true;
                        return out;
                    }
                    boolean tainted = tStack[sp - 2] || tStack[sp - 3];
                    sp -= 3;
                    sp = pushSlot(stack, tStack, sp, VAL_NONE, tainted);
                    sp = pushSlot(stack, tStack, sp, VAL_NONE, tainted);
                    break;
                }
                case Opcodes.LNEG: {
                    if (sp < 2) {
                        out.degraded = true;
                        return out;
                    }
                    boolean tainted = tStack[sp - 1] || tStack[sp - 2];
                    stack[sp - 1] = VAL_NONE;
                    stack[sp - 2] = VAL_NONE;
                    tStack[sp - 1] = tainted;
                    tStack[sp - 2] = tainted;
                    break;
                }
                case Opcodes.LCMP: {
                    if (sp < 4) {
                        out.degraded = true;
                        return out;
                    }
                    boolean tainted = tStack[sp - 1] || tStack[sp - 2] || tStack[sp - 3] || tStack[sp - 4];
                    if (tainted) {
                        out.timeTaintedLcmps.add(Integer.valueOf(idx));
                    }
                    sp -= 4;
                    sp = pushSlot(stack, tStack, sp, VAL_NONE, false);
                    break;
                }
                case Opcodes.IADD:
                case Opcodes.ISUB:
                case Opcodes.IMUL:
                case Opcodes.IDIV:
                case Opcodes.IREM:
                case Opcodes.ISHL:
                case Opcodes.ISHR:
                case Opcodes.IUSHR:
                case Opcodes.IAND:
                case Opcodes.IOR:
                case Opcodes.IXOR:
                case Opcodes.FADD:
                case Opcodes.FSUB:
                case Opcodes.FMUL:
                case Opcodes.FDIV:
                case Opcodes.FREM:
                case Opcodes.FCMPL:
                case Opcodes.FCMPG:
                    if (sp < 2) {
                        out.degraded = true;
                        return out;
                    }
                    sp -= 2;
                    sp = pushSlot(stack, tStack, sp, VAL_NONE, false);
                    break;
                case Opcodes.DADD:
                case Opcodes.DSUB:
                case Opcodes.DMUL:
                case Opcodes.DDIV:
                case Opcodes.DREM:
                    if (sp < 4) {
                        out.degraded = true;
                        return out;
                    }
                    sp -= 4;
                    sp = pushSlot(stack, tStack, sp, VAL_NONE, false);
                    sp = pushSlot(stack, tStack, sp, VAL_NONE, false);
                    break;
                case Opcodes.DCMPL:
                case Opcodes.DCMPG:
                    if (sp < 4) {
                        out.degraded = true;
                        return out;
                    }
                    sp -= 4;
                    sp = pushSlot(stack, tStack, sp, VAL_NONE, false);
                    break;
                case Opcodes.I2F:
                case Opcodes.F2I:
                case Opcodes.I2B:
                case Opcodes.I2C:
                case Opcodes.I2S:
                case Opcodes.INEG:
                case Opcodes.FNEG:
                    if (sp < 1) {
                        out.degraded = true;
                        return out;
                    }
                    stack[sp - 1] = VAL_NONE;
                    tStack[sp - 1] = false;
                    break;
                case Opcodes.DNEG:
                case Opcodes.L2D:
                case Opcodes.D2L:
                    if (sp < 2) {
                        out.degraded = true;
                        return out;
                    }
                    stack[sp - 1] = VAL_NONE;
                    stack[sp - 2] = VAL_NONE;
                    tStack[sp - 1] = false;
                    tStack[sp - 2] = false;
                    break;
                case Opcodes.I2L:
                case Opcodes.I2D:
                case Opcodes.F2L:
                case Opcodes.F2D:
                    if (sp < 1) {
                        out.degraded = true;
                        return out;
                    }
                    sp -= 1;
                    sp = pushSlot(stack, tStack, sp, VAL_NONE, false);
                    sp = pushSlot(stack, tStack, sp, VAL_NONE, false);
                    break;
                case Opcodes.L2I:
                case Opcodes.L2F:
                case Opcodes.D2I:
                case Opcodes.D2F:
                    if (sp < 2) {
                        out.degraded = true;
                        return out;
                    }
                    sp -= 2;
                    sp = pushSlot(stack, tStack, sp, VAL_NONE, false);
                    break;
                case Opcodes.IFEQ:
                case Opcodes.IFNE:
                case Opcodes.IFLT:
                case Opcodes.IFGE:
                case Opcodes.IFGT:
                case Opcodes.IFLE:
                case Opcodes.IFNULL:
                case Opcodes.IFNONNULL: {
                    if (sp < 1) {
                        out.degraded = true;
                        return out;
                    }
                    sp -= 1;
                    Integer target = labelToOrdinal.get(((JumpInsnNode) insn).label);
                    if (target != null && target.intValue() < n) {
                        if (!mergeDataflowState(
                                target.intValue(), locals, stack, tLocals, tStack, sp,
                                inLocals, inStack, inTimeLocals, inTimeStack, inSp, worklist, inQueue,
                                out.escapedAllocIds)) {
                            out.degraded = true;
                            return out;
                        }
                    }
                    break;
                }
                case Opcodes.IF_ICMPEQ:
                case Opcodes.IF_ICMPNE:
                case Opcodes.IF_ICMPLT:
                case Opcodes.IF_ICMPGE:
                case Opcodes.IF_ICMPGT:
                case Opcodes.IF_ICMPLE:
                case Opcodes.IF_ACMPEQ:
                case Opcodes.IF_ACMPNE: {
                    if (sp < 2) {
                        out.degraded = true;
                        return out;
                    }
                    sp -= 2;
                    Integer target = labelToOrdinal.get(((JumpInsnNode) insn).label);
                    if (target != null && target.intValue() < n) {
                        if (!mergeDataflowState(
                                target.intValue(), locals, stack, tLocals, tStack, sp,
                                inLocals, inStack, inTimeLocals, inTimeStack, inSp, worklist, inQueue,
                                out.escapedAllocIds)) {
                            out.degraded = true;
                            return out;
                        }
                    }
                    break;
                }
                case Opcodes.GOTO: {
                    fallsThrough = false;
                    Integer target = labelToOrdinal.get(((JumpInsnNode) insn).label);
                    if (target != null && target.intValue() < n) {
                        if (!mergeDataflowState(
                                target.intValue(), locals, stack, tLocals, tStack, sp,
                                inLocals, inStack, inTimeLocals, inTimeStack, inSp, worklist, inQueue,
                                out.escapedAllocIds)) {
                            out.degraded = true;
                            return out;
                        }
                    }
                    break;
                }
                case Opcodes.JSR: {
                    sp = pushSlot(stack, tStack, sp, VAL_NONE, false);
                    Integer target = labelToOrdinal.get(((JumpInsnNode) insn).label);
                    if (target != null && target.intValue() < n) {
                        if (!mergeDataflowState(
                                target.intValue(), locals, stack, tLocals, tStack, sp,
                                inLocals, inStack, inTimeLocals, inTimeStack, inSp, worklist, inQueue,
                                out.escapedAllocIds)) {
                            out.degraded = true;
                            return out;
                        }
                    }
                    break;
                }
                case Opcodes.RET:
                    fallsThrough = false;
                    break;
                case Opcodes.TABLESWITCH: {
                    fallsThrough = false;
                    if (sp < 1) {
                        out.degraded = true;
                        return out;
                    }
                    sp -= 1;
                    TableSwitchInsnNode ts = (TableSwitchInsnNode) insn;
                    if (!propagateDfSwitchTargets(
                            ts.dflt, ts.labels, labelToOrdinal, n,
                            locals, stack, tLocals, tStack, sp,
                            inLocals, inStack, inTimeLocals, inTimeStack, inSp, worklist, inQueue,
                            out.escapedAllocIds)) {
                        out.degraded = true;
                        return out;
                    }
                    break;
                }
                case Opcodes.LOOKUPSWITCH: {
                    fallsThrough = false;
                    if (sp < 1) {
                        out.degraded = true;
                        return out;
                    }
                    sp -= 1;
                    LookupSwitchInsnNode ls = (LookupSwitchInsnNode) insn;
                    if (!propagateDfSwitchTargets(
                            ls.dflt, ls.labels, labelToOrdinal, n,
                            locals, stack, tLocals, tStack, sp,
                            inLocals, inStack, inTimeLocals, inTimeStack, inSp, worklist, inQueue,
                            out.escapedAllocIds)) {
                        out.degraded = true;
                        return out;
                    }
                    break;
                }
                case Opcodes.IRETURN:
                case Opcodes.FRETURN:
                    fallsThrough = false;
                    if (sp < 1) {
                        out.degraded = true;
                        return out;
                    }
                    sp -= 1;
                    break;
                case Opcodes.ARETURN:
                case Opcodes.ATHROW:
                    fallsThrough = false;
                    if (sp < 1) {
                        out.degraded = true;
                        return out;
                    }
                    markEscapedIfFresh(out.escapedAllocIds, stack[sp - 1]);
                    sp -= 1;
                    break;
                case Opcodes.LRETURN:
                case Opcodes.DRETURN:
                    fallsThrough = false;
                    if (sp < 2) {
                        out.degraded = true;
                        return out;
                    }
                    sp -= 2;
                    break;
                case Opcodes.RETURN:
                    fallsThrough = false;
                    break;
                case Opcodes.IINC:
                    break;
                default:
                    break;
            }

            if (m.tryCatchBlocks != null && !m.tryCatchBlocks.isEmpty()) {
                for (TryCatchBlockNode tcb : m.tryCatchBlocks) {
                    if (tcb == null || tcb.start == null || tcb.end == null || tcb.handler == null) {
                        continue;
                    }
                    Integer startOrd = labelToOrdinal.get(tcb.start);
                    Integer endOrd = labelToOrdinal.get(tcb.end);
                    Integer handlerOrd = labelToOrdinal.get(tcb.handler);
                    if (startOrd != null && endOrd != null && handlerOrd != null
                            && idx >= startOrd.intValue() && idx < endOrd.intValue()
                            && handlerOrd.intValue() < n) {
                        long[] exStack = new long[maxStack];
                        exStack[0] = VAL_SHARED;
                        boolean[] exTimeStack = new boolean[maxStack];
                        if (!mergeDataflowState(
                                handlerOrd.intValue(), locals, exStack, tLocals, exTimeStack, 1,
                                inLocals, inStack, inTimeLocals, inTimeStack, inSp, worklist, inQueue,
                                out.escapedAllocIds)) {
                            out.degraded = true;
                            return out;
                        }
                    }
                }
            }

            if (fallsThrough && idx + 1 < n) {
                if (!mergeDataflowState(
                        idx + 1, locals, stack, tLocals, tStack, sp,
                        inLocals, inStack, inTimeLocals, inTimeStack, inSp, worklist, inQueue,
                        out.escapedAllocIds)) {
                    out.degraded = true;
                    return out;
                }
            }
        }

        return out;
    }

    private static boolean propagateDfSwitchTargets(
            LabelNode dflt,
            List<LabelNode> labels,
            Map<LabelNode, Integer> labelToOrdinal,
            int n,
            long[] locals,
            long[] stack,
            boolean[] tLocals,
            boolean[] tStack,
            int sp,
            long[][] inLocals,
            long[][] inStack,
            boolean[][] inTimeLocals,
            boolean[][] inTimeStack,
            int[] inSp,
            ArrayDeque<Integer> worklist,
            boolean[] inQueue,
            Set<Integer> escapedAllocIds
    ) {
        if (dflt != null) {
            Integer t = labelToOrdinal.get(dflt);
            if (t != null && t.intValue() < n) {
                if (!mergeDataflowState(
                        t.intValue(), locals, stack, tLocals, tStack, sp,
                        inLocals, inStack, inTimeLocals, inTimeStack, inSp, worklist, inQueue,
                        escapedAllocIds)) {
                    return false;
                }
            }
        }
        if (labels != null) {
            for (LabelNode lbl : labels) {
                if (lbl == null) {
                    continue;
                }
                Integer t = labelToOrdinal.get(lbl);
                if (t != null && t.intValue() < n) {
                    if (!mergeDataflowState(
                            t.intValue(), locals, stack, tLocals, tStack, sp,
                            inLocals, inStack, inTimeLocals, inTimeStack, inSp, worklist, inQueue,
                            escapedAllocIds)) {
                        return false;
                    }
                }
            }
        }
        return true;
    }

    private static boolean mergeDataflowState(
            int target,
            long[] locals,
            long[] stack,
            boolean[] tLocals,
            boolean[] tStack,
            int sp,
            long[][] inLocals,
            long[][] inStack,
            boolean[][] inTimeLocals,
            boolean[][] inTimeStack,
            int[] inSp,
            ArrayDeque<Integer> worklist,
            boolean[] inQueue,
            Set<Integer> escapedAllocIds
    ) {
        if (inSp[target] < 0) {
            inLocals[target] = locals.clone();
            inStack[target] = stack.clone();
            inTimeLocals[target] = tLocals.clone();
            inTimeStack[target] = tStack.clone();
            inSp[target] = sp;
            if (!inQueue[target]) {
                worklist.add(Integer.valueOf(target));
                inQueue[target] = true;
            }
            return true;
        }
        if (inSp[target] != sp) {
            return false;
        }
        boolean changed = false;
        long[] targetLocals = inLocals[target];
        boolean[] targetTimeLocals = inTimeLocals[target];
        for (int i = 0; i < locals.length && i < targetLocals.length; i++) {
            long prev = targetLocals[i];
            long incoming = locals[i];
            long joined = joinVal(prev, incoming);
            if (joined == VAL_SHARED
                    && (isFreshArray(prev) || isFreshCollection(prev)
                            || isFreshArray(incoming) || isFreshCollection(incoming))) {
                markEscapedIfFresh(escapedAllocIds, prev);
                markEscapedIfFresh(escapedAllocIds, incoming);
            }
            if (joined != prev) {
                targetLocals[i] = joined;
                changed = true;
            }
            if (tLocals[i] && !targetTimeLocals[i]) {
                targetTimeLocals[i] = true;
                changed = true;
            }
        }
        long[] targetStack = inStack[target];
        boolean[] targetTimeStack = inTimeStack[target];
        for (int i = 0; i < sp; i++) {
            long prev = targetStack[i];
            long incoming = stack[i];
            long joined = joinVal(prev, incoming);
            if (joined == VAL_SHARED
                    && (isFreshArray(prev) || isFreshCollection(prev)
                            || isFreshArray(incoming) || isFreshCollection(incoming))) {
                markEscapedIfFresh(escapedAllocIds, prev);
                markEscapedIfFresh(escapedAllocIds, incoming);
            }
            if (joined != prev) {
                targetStack[i] = joined;
                changed = true;
            }
            if (tStack[i] && !targetTimeStack[i]) {
                targetTimeStack[i] = true;
                changed = true;
            }
        }
        if (changed && !inQueue[target]) {
            worklist.add(Integer.valueOf(target));
            inQueue[target] = true;
        }
        return true;
    }

    private static long joinVal(long a, long b) {
        if (a == b) {
            return a;
        }
        if (a == VAL_UNINIT) {
            return b;
        }
        if (b == VAL_UNINIT) {
            return a;
        }
        if (a == VAL_SHARED || b == VAL_SHARED) {
            return VAL_SHARED;
        }
        if (a == VAL_NULL && (isFreshArray(b) || isFreshCollection(b))) {
            return b;
        }
        if (b == VAL_NULL && (isFreshArray(a) || isFreshCollection(a))) {
            return a;
        }
        if ((a == VAL_NULL || a == VAL_NONE) && (b == VAL_NULL || b == VAL_NONE)) {
            return a == VAL_NONE ? VAL_NONE : b;
        }
        return VAL_SHARED;
    }

    private static int pushSlot(long[] stack, boolean[] tStack, int sp, long val, boolean tainted) {
        if (sp < stack.length) {
            stack[sp] = val;
            tStack[sp] = tainted;
        }
        return sp + 1;
    }

    private static void recordArrayAccess(Map<Integer, Long> accesses, int insnOrd, long arrayRefVal) {
        Integer key = Integer.valueOf(insnOrd);
        Long prev = accesses.get(key);
        long merged = prev == null ? arrayRefVal : joinVal(prev.longValue(), arrayRefVal);
        accesses.put(key, Long.valueOf(merged));
    }

    private static void markEscapedIfFresh(Set<Integer> escapedAllocIds, long val) {
        if (isFreshArray(val) || isFreshCollection(val)) {
            escapedAllocIds.add(Integer.valueOf(allocId(val)));
        }
    }

    private static boolean isNonEscapingArrayArg(String owner, String name, String desc, int argIndex) {
        if ("java/util/Arrays".equals(owner)) {
            if ("fill".equals(name) && argIndex == 0) {
                return desc != null && !desc.startsWith("([Ljava/lang/Object;");
            }
            if ("sort".equals(name) && argIndex == 0) {
                return desc != null
                        && (desc.startsWith("([I")
                                || desc.startsWith("([J")
                                || desc.startsWith("([D")
                                || desc.startsWith("([F")
                                || desc.startsWith("([B")
                                || desc.startsWith("([C")
                                || desc.startsWith("([S"));
            }
            if (("copyOf".equals(name) || "copyOfRange".equals(name)) && argIndex == 0) {
                return true;
            }
        }
        if ("java/lang/String".equals(owner) && "<init>".equals(name) && argIndex == 0) {
            return desc != null && (desc.startsWith("([B") || desc.startsWith("([C"));
        }
        return false;
    }

    private static boolean isTrackableCollectionCall(String name) {
        if (name == null || "<init>".equals(name)) {
            return false;
        }
        return !COLLECTION_ITERATION_OR_VIEW_METHODS.contains(name);
    }

    private static boolean isTimeSourceMethod(int opcode, String owner, String name, String desc) {
        if (!"J".equals(Type.getReturnType(desc).getDescriptor())) {
            return false;
        }
        if (opcode == Opcodes.INVOKESTATIC && "java/lang/System".equals(owner)) {
            return "nanoTime".equals(name) || "currentTimeMillis".equals(name);
        }
        if (opcode == Opcodes.INVOKEVIRTUAL) {
            if ("java/time/Clock".equals(owner) && "millis".equals(name) && "()J".equals(desc)) {
                return true;
            }
            if ("java/time/Instant".equals(owner) && "toEpochMilli".equals(name) && "()J".equals(desc)) {
                return true;
            }
            if ("java/time/Duration".equals(owner)
                    && ("toNanos".equals(name) || "toMillis".equals(name))
                    && "()J".equals(desc)) {
                return true;
            }
            return "java/util/Date".equals(owner) && "getTime".equals(name) && "()J".equals(desc);
        }
        return false;
    }

    private static void initMethodLocals(MethodNode m, long[] locals) {
        int slot = 0;
        if ((m.access & Opcodes.ACC_STATIC) == 0 && slot < locals.length) {
            locals[slot++] = VAL_SHARED;
        }
        Type[] args = Type.getArgumentTypes(m.desc);
        for (Type arg : args) {
            int sz = arg.getSize();
            if (sz == 2) {
                if (slot < locals.length) {
                    locals[slot] = VAL_NONE;
                }
                if (slot + 1 < locals.length) {
                    locals[slot + 1] = VAL_NONE;
                }
                slot += 2;
            } else {
                if (slot < locals.length) {
                    locals[slot] = isRefType(arg) ? VAL_SHARED : VAL_NONE;
                }
                slot += 1;
            }
        }
    }

    private static int computeMinLocals(MethodNode m) {
        int slot = (m.access & Opcodes.ACC_STATIC) == 0 ? 1 : 0;
        for (Type arg : Type.getArgumentTypes(m.desc)) {
            slot += arg.getSize();
        }
        if (m.instructions != null) {
            for (AbstractInsnNode insn = m.instructions.getFirst(); insn != null; insn = insn.getNext()) {
                if (insn instanceof VarInsnNode) {
                    int op = insn.getOpcode();
                    int extra = (op == Opcodes.LLOAD || op == Opcodes.DLOAD
                            || op == Opcodes.LSTORE || op == Opcodes.DSTORE) ? 2 : 1;
                    slot = Math.max(slot, ((VarInsnNode) insn).var + extra);
                }
            }
        }
        return slot;
    }

    private static int wordsForTypes(Type[] types) {
        int words = 0;
        for (Type t : types) {
            words += t.getSize();
        }
        return words;
    }

    private static boolean isRefType(Type t) {
        int sort = t.getSort();
        return sort == Type.OBJECT || sort == Type.ARRAY;
    }

    private static long makeFreshArray(int allocId) {
        return (TAG_FRESH_ARRAY << TAG_SHIFT) | (allocId & PAYLOAD_MASK);
    }

    private static long makeFreshCollection(int allocId) {
        return (TAG_FRESH_COLLECTION << TAG_SHIFT) | (allocId & PAYLOAD_MASK);
    }

    private static boolean isFreshArray(long val) {
        return (val >>> TAG_SHIFT) == TAG_FRESH_ARRAY;
    }

    private static boolean isFreshCollection(long val) {
        return (val >>> TAG_SHIFT) == TAG_FRESH_COLLECTION;
    }

    private static int allocId(long val) {
        return (int) (val & PAYLOAD_MASK);
    }

    private static boolean isArrayLoadOpcode(int op) {
        return op >= Opcodes.IALOAD && op <= Opcodes.SALOAD;
    }

    private static boolean isArrayStoreOpcode(int op) {
        return op >= Opcodes.IASTORE && op <= Opcodes.SASTORE;
    }

    /**
     * Parses the raw JVMS ClassFile constant pool and method {@code Code} attributes to extract
     * the exact byte offset (BCI) of every real JVM bytecode instruction in each method.
     */
    public static Map<String, int[]> extractMethodBcis(byte[] classfileBuffer) {
        if (classfileBuffer == null || classfileBuffer.length < 10) {
            return Collections.emptyMap();
        }
        try {
            ClassByteReader r = new ClassByteReader(classfileBuffer);
            if (r.readInt() != 0xCAFEBABE) {
                return Collections.emptyMap();
            }
            r.skip(4); // minor_version, major_version
            int cpCount = r.readU2();
            if (cpCount <= 0) {
                return Collections.emptyMap();
            }
            String[] utf8Cp = new String[cpCount];
            for (int i = 1; i < cpCount; i++) {
                int tag = r.readU1();
                switch (tag) {
                    case 1: { // CONSTANT_Utf8
                        int len = r.readU2();
                        utf8Cp[i] = r.readUtf8(len);
                        break;
                    }
                    case 3: // CONSTANT_Integer
                    case 4: // CONSTANT_Float
                        r.skip(4);
                        break;
                    case 5: // CONSTANT_Long
                    case 6: // CONSTANT_Double
                        r.skip(8);
                        i++;
                        break;
                    case 7: // CONSTANT_Class
                    case 8: // CONSTANT_String
                    case 16: // CONSTANT_MethodType
                    case 19: // CONSTANT_Module
                    case 20: // CONSTANT_Package
                        r.skip(2);
                        break;
                    case 9: // CONSTANT_Fieldref
                    case 10: // CONSTANT_Methodref
                    case 11: // CONSTANT_InterfaceMethodref
                    case 12: // CONSTANT_NameAndType
                    case 17: // CONSTANT_Dynamic
                    case 18: // CONSTANT_InvokeDynamic
                        r.skip(4);
                        break;
                    case 15: // CONSTANT_MethodHandle
                        r.skip(3);
                        break;
                    default:
                        return Collections.emptyMap();
                }
            }

            r.skip(6); // access_flags, this_class, super_class
            int interfacesCount = r.readU2();
            r.skip(interfacesCount * 2);

            int fieldsCount = r.readU2();
            for (int i = 0; i < fieldsCount; i++) {
                r.skip(6); // access_flags, name_index, descriptor_index
                int attrCount = r.readU2();
                for (int a = 0; a < attrCount; a++) {
                    r.skip(2);
                    int attrLen = r.readInt();
                    if (attrLen < 0) {
                        return Collections.emptyMap();
                    }
                    r.skip(attrLen);
                }
            }

            int methodsCount = r.readU2();
            Map<String, int[]> out = new HashMap<>(methodsCount * 2);
            for (int i = 0; i < methodsCount; i++) {
                r.skip(2); // access_flags
                int nameIdx = r.readU2();
                int descIdx = r.readU2();
                String mName = (nameIdx > 0 && nameIdx < cpCount) ? utf8Cp[nameIdx] : null;
                String mDesc = (descIdx > 0 && descIdx < cpCount) ? utf8Cp[descIdx] : null;
                int attrCount = r.readU2();
                for (int a = 0; a < attrCount; a++) {
                    int attrNameIdx = r.readU2();
                    int attrLen = r.readInt();
                    if (attrLen < 0 || r.pos + attrLen > r.buf.length) {
                        return Collections.emptyMap();
                    }
                    int attrEnd = r.pos + attrLen;
                    String attrName = (attrNameIdx > 0 && attrNameIdx < cpCount) ? utf8Cp[attrNameIdx] : null;
                    if ("Code".equals(attrName) && mName != null && mDesc != null && attrLen >= 8) {
                        r.skip(4); // max_stack, max_locals
                        int codeLen = r.readInt();
                        if (codeLen >= 0 && r.pos + codeLen <= attrEnd) {
                            int[] bcis = scanCodeBcis(r.buf, r.pos, codeLen);
                            out.put(mName + mDesc, bcis);
                        }
                    }
                    r.pos = attrEnd;
                }
            }
            return out;
        } catch (RuntimeException ignored) {
            return Collections.emptyMap();
        }
    }

    private static int[] scanCodeBcis(byte[] buf, int codeStart, int codeLen) {
        int[] bcis = new int[Math.min(codeLen, 64)];
        int count = 0;
        int pc = 0;
        while (pc < codeLen) {
            if (count == bcis.length) {
                bcis = Arrays.copyOf(bcis, bcis.length * 2);
            }
            bcis[count++] = pc;
            int op = buf[codeStart + pc] & 0xFF;
            int nextPc = nextInstructionPc(buf, codeStart, codeLen, pc, op);
            if (nextPc <= pc) {
                return new int[0];
            }
            pc = nextPc;
        }
        return Arrays.copyOf(bcis, count);
    }

    private static int nextInstructionPc(byte[] buf, int codeStart, int codeLen, int pc, int op) {
        switch (op) {
            case 16: // BIPUSH
            case 18: // LDC
            case 21: // ILOAD
            case 22: // LLOAD
            case 23: // FLOAD
            case 24: // DLOAD
            case 25: // ALOAD
            case 54: // ISTORE
            case 55: // LSTORE
            case 56: // FSTORE
            case 57: // DSTORE
            case 58: // ASTORE
            case 169: // RET
            case 188: // NEWARRAY
                return pc + 2;
            case 17: // SIPUSH
            case 19: // LDC_W
            case 20: // LDC2_W
            case 132: // IINC
            case 153: // IFEQ
            case 154: // IFNE
            case 155: // IFLT
            case 156: // IFGE
            case 157: // IFGT
            case 158: // IFLE
            case 159: // IF_ICMPEQ
            case 160: // IF_ICMPNE
            case 161: // IF_ICMPLT
            case 162: // IF_ICMPGE
            case 163: // IF_ICMPGT
            case 164: // IF_ICMPLE
            case 165: // IF_ACMPEQ
            case 166: // IF_ACMPNE
            case 167: // GOTO
            case 168: // JSR
            case 178: // GETSTATIC
            case 179: // PUTSTATIC
            case 180: // GETFIELD
            case 181: // PUTFIELD
            case 182: // INVOKEVIRTUAL
            case 183: // INVOKESPECIAL
            case 184: // INVOKESTATIC
            case 187: // NEW
            case 189: // ANEWARRAY
            case 192: // CHECKCAST
            case 193: // INSTANCEOF
            case 198: // IFNULL
            case 199: // IFNONNULL
                return pc + 3;
            case 197: // MULTIANEWARRAY
                return pc + 4;
            case 185: // INVOKEINTERFACE
            case 186: // INVOKEDYNAMIC
            case 200: // GOTO_W
            case 201: // JSR_W
                return pc + 5;
            case 196: { // WIDE
                if (pc + 1 >= codeLen) {
                    return -1;
                }
                int subOp = buf[codeStart + pc + 1] & 0xFF;
                return subOp == 132 ? pc + 6 : pc + 4;
            }
            case 170: { // TABLESWITCH
                int aligned = (pc + 4) & ~3;
                if (aligned + 12 > codeLen) {
                    return -1;
                }
                int low = readS4(buf, codeStart + aligned + 4);
                int high = readS4(buf, codeStart + aligned + 8);
                if (high < low) {
                    return -1;
                }
                long jumpCount = (long) high - (long) low + 1L;
                long end = (long) aligned + 12L + jumpCount * 4L;
                return end <= codeLen ? (int) end : -1;
            }
            case 171: { // LOOKUPSWITCH
                int aligned = (pc + 4) & ~3;
                if (aligned + 8 > codeLen) {
                    return -1;
                }
                int npairs = readS4(buf, codeStart + aligned + 4);
                if (npairs < 0) {
                    return -1;
                }
                long end = (long) aligned + 8L + (long) npairs * 8L;
                return end <= codeLen ? (int) end : -1;
            }
            default:
                return pc + 1;
        }
    }

    private static int readS4(byte[] buf, int off) {
        return ((buf[off] & 0xFF) << 24)
                | ((buf[off + 1] & 0xFF) << 16)
                | ((buf[off + 2] & 0xFF) << 8)
                | (buf[off + 3] & 0xFF);
    }

    private static final class ClassByteReader {
        final byte[] buf;
        int pos;

        ClassByteReader(byte[] buf) {
            this.buf = buf;
        }

        int readU1() {
            if (pos >= buf.length) {
                throw new IndexOutOfBoundsException("EOF");
            }
            return buf[pos++] & 0xFF;
        }

        int readU2() {
            if (pos + 2 > buf.length) {
                throw new IndexOutOfBoundsException("EOF");
            }
            int v = ((buf[pos] & 0xFF) << 8) | (buf[pos + 1] & 0xFF);
            pos += 2;
            return v;
        }

        int readInt() {
            if (pos + 4 > buf.length) {
                throw new IndexOutOfBoundsException("EOF");
            }
            int v = readS4(buf, pos);
            pos += 4;
            return v;
        }

        void skip(int n) {
            if (n < 0 || pos + n > buf.length) {
                throw new IndexOutOfBoundsException("EOF");
            }
            pos += n;
        }

        String readUtf8(int len) {
            String s = decodeModifiedUtf8(buf, pos, len);
            pos += len;
            return s;
        }
    }

    /** Decodes JVM Modified UTF-8 (JVMS §4.4.7) from {@code buf[offset .. offset + len)}. */
    static String decodeModifiedUtf8(byte[] buf, int offset, int len) {
        if (buf == null || len < 0 || offset < 0 || offset + len > buf.length) {
            throw new IndexOutOfBoundsException("EOF");
        }
        int end = offset + len;
        char[] chars = new char[len];
        int charIdx = 0;
        int p = offset;
        while (p < end) {
            int b1 = buf[p] & 0xFF;
            if ((b1 & 0x80) == 0) {
                chars[charIdx++] = (char) b1;
                p++;
            } else if ((b1 & 0xE0) == 0xC0) {
                if (p + 1 >= end) {
                    chars[charIdx++] = '\uFFFD';
                    p++;
                } else {
                    int b2 = buf[p + 1] & 0xFF;
                    if ((b2 & 0xC0) != 0x80) {
                        chars[charIdx++] = '\uFFFD';
                        p++;
                    } else {
                        chars[charIdx++] = (char) (((b1 & 0x1F) << 6) | (b2 & 0x3F));
                        p += 2;
                    }
                }
            } else if ((b1 & 0xF0) == 0xE0) {
                if (p + 2 >= end) {
                    chars[charIdx++] = '\uFFFD';
                    p++;
                } else {
                    int b2 = buf[p + 1] & 0xFF;
                    int b3 = buf[p + 2] & 0xFF;
                    if ((b2 & 0xC0) != 0x80 || (b3 & 0xC0) != 0x80) {
                        chars[charIdx++] = '\uFFFD';
                        p++;
                    } else {
                        chars[charIdx++] = (char) (((b1 & 0x0F) << 12) | ((b2 & 0x3F) << 6) | (b3 & 0x3F));
                        p += 3;
                    }
                }
            } else {
                chars[charIdx++] = '\uFFFD';
                p++;
            }
        }
        return new String(chars, 0, charIdx);
    }

    private static Set<String> unmodifiableSet(String... values) {
        return Collections.unmodifiableSet(new HashSet<>(Arrays.asList(values)));
    }
}
