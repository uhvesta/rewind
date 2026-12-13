package dev.rewind.agent;

import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassVisitor;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Label;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.Type;

import java.lang.instrument.ClassFileTransformer;
import java.security.ProtectionDomain;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;

/**
 * Lightweight Tier 2 bytecode transformer ({@code mode=profile,tier=tier2}).
 *
 * <p>Emits pure record-only {@code INVOKESTATIC} hooks into
 * {@code dev/rewind/rt/RewindSyncSketchRecorder} using {@link ClassWriter#COMPUTE_MAXS}
 * without adding branches, so the existing {@code StackMapTable} stays valid and program semantics are
 * never altered. Observation only: acquisitions are recorded after the operation succeeded, releases
 * before it runs; arguments that must be inspected below the top of the stack are spilled to locals
 * above the method's {@code max_locals} (never live across a frame); synchronized / task methods get one
 * rethrowing catch-all handler (with its own full frame) to record exceptional exits.
 *
 * <p>Completely decoupled from {@link RewindClassTransformer} and lazily loads
 * {@link ExecutorDescriptorRegistry} only when custom or third-party async APIs are seen.
 */
public final class RewindSyncSketchTransformer implements ClassFileTransformer {

    private static final String RECORDER = "dev/rewind/rt/RewindSyncSketchRecorder";
    private static final String HOOK_DESC = "(Ljava/lang/Object;Ljava/lang/String;)V";

    private static final Set<String> LOCK_OWNERS = Collections.unmodifiableSet(new HashSet<String>(Arrays.asList(
            "java/util/concurrent/locks/Lock",
            "java/util/concurrent/locks/ReentrantLock",
            "java/util/concurrent/locks/ReentrantReadWriteLock$ReadLock",
            "java/util/concurrent/locks/ReentrantReadWriteLock$WriteLock"
    )));

    private static final Set<String> FUTURE_RETURN_TYPES = Collections.unmodifiableSet(new HashSet<String>(Arrays.asList(
            "java/util/concurrent/Future",
            "java/util/concurrent/ScheduledFuture",
            "java/util/concurrent/RunnableFuture",
            "java/util/concurrent/RunnableScheduledFuture",
            "java/util/concurrent/ForkJoinTask",
            "java/util/concurrent/CompletableFuture",
            "java/util/concurrent/CompletionStage"
    )));

    private static final Set<String> JDK_EXECUTOR_OWNERS = Collections.unmodifiableSet(new HashSet<String>(Arrays.asList(
            "java/util/concurrent/Executor",
            "java/util/concurrent/ExecutorService",
            "java/util/concurrent/ScheduledExecutorService",
            "java/util/concurrent/AbstractExecutorService",
            "java/util/concurrent/ThreadPoolExecutor",
            "java/util/concurrent/ScheduledThreadPoolExecutor",
            "java/util/concurrent/ForkJoinPool"
    )));

    private static final Set<String> JDK_EXECUTOR_SUBMIT_METHODS = Collections.unmodifiableSet(new HashSet<String>(Arrays.asList(
            "execute",
            "submit",
            "schedule",
            "scheduleAtFixedRate",
            "scheduleWithFixedDelay"
    )));

    private static final Set<String> COMPLETION_STAGE_CALLBACK_METHODS = Collections.unmodifiableSet(new HashSet<String>(Arrays.asList(
            "thenApply", "thenApplyAsync",
            "thenAccept", "thenAcceptAsync",
            "thenRun", "thenRunAsync",
            "whenComplete", "whenCompleteAsync",
            "handle", "handleAsync",
            "thenCompose", "thenComposeAsync",
            "thenCombine", "thenCombineAsync",
            "thenAcceptBoth", "thenAcceptBothAsync",
            "runAfterBoth", "runAfterBothAsync",
            "applyToEither", "applyToEitherAsync",
            "acceptEither", "acceptEitherAsync",
            "runAfterEither", "runAfterEitherAsync",
            "exceptionally"
    )));

    private static final Set<String> THIRD_PARTY_DESCRIPTOR_METHODS = Collections.unmodifiableSet(new HashSet<String>(Arrays.asList(
            "execute", "submit", "schedule", "scheduleAtFixedRate", "scheduleWithFixedDelay",
            "addListener", "addListeners", "addCallback",
            "scheduleDirect", "schedulePeriodicallyDirect", "schedulePeriodically",
            "submitListenable", "runOnContext", "executeBlocking", "setTimer", "setPeriodic",
            "subscribe", "doOnSuccess", "doOnError", "doOnNext", "doOnComplete",
            "onComplete", "onSuccess", "onFailure", "compose", "map"
    )));

    private static final ThreadLocal<Boolean> IN_TRANSFORM = new ThreadLocal<Boolean>() {
        @Override
        protected Boolean initialValue() {
            return Boolean.FALSE;
        }
    };

    private final Set<String> foreignAgentLocations;
    private final List<String> agentExcludePrefixes;
    private final List<String> agentIncludePrefixes;
    private final ConcurrentHashMap<String, Boolean> foreignLocationCache =
            new ConcurrentHashMap<String, Boolean>();

    public RewindSyncSketchTransformer() {
        this(
                RewindAgent.getForeignAgentLocations(),
                RewindAgent.getAgentExcludeArg(),
                RewindAgent.getAgentIncludeArg()
        );
    }

    public RewindSyncSketchTransformer(
            Set<String> foreignAgentLocations,
            String agentExcludeArg,
            String agentIncludeArg
    ) {
        this.foreignAgentLocations = (foreignAgentLocations == null || foreignAgentLocations.isEmpty())
                ? Collections.<String>emptySet()
                : Collections.unmodifiableSet(new HashSet<String>(foreignAgentLocations));
        this.agentExcludePrefixes = RewindTypeFilter.parsePrefixList(agentExcludeArg);
        this.agentIncludePrefixes = RewindTypeFilter.parsePrefixList(agentIncludeArg);
    }

    void warmUp() {
        IN_TRANSFORM.get();
    }

    @Override
    public byte[] transform(
            ClassLoader loader,
            String className,
            Class<?> classBeingRedefined,
            ProtectionDomain protectionDomain,
            byte[] classfileBuffer
    ) {
        if (Boolean.TRUE.equals(IN_TRANSFORM.get())) {
            return null;
        }
        if (className == null || !dev.rewind.rt.RewindSyncSketchRecorder.isEnabled()) {
            return null;
        }
        if (RewindTypeFilter.isExcludedWithRules(
                className,
                protectionDomain,
                foreignAgentLocations,
                foreignLocationCache,
                agentIncludePrefixes,
                agentExcludePrefixes
        )) {
            return null;
        }
        IN_TRANSFORM.set(Boolean.TRUE);
        try {
            String unsupportedVersion =
                    dev.rewind.rt.RewindInstrumentationCoverage.unsupportedClassVersionReason(classfileBuffer);
            if (unsupportedVersion != null) {
                dev.rewind.rt.RewindInstrumentationCoverage.record(
                        className,
                        dev.rewind.rt.RewindInstrumentationCoverage.KIND_UNINSTRUMENTED,
                        unsupportedVersion,
                        protectionDomain != null && protectionDomain.getCodeSource() != null
                                && protectionDomain.getCodeSource().getLocation() != null
                                ? protectionDomain.getCodeSource().getLocation().toString()
                                : "");
                return null;
            }
            ClassReader cr = new ClassReader(classfileBuffer);
            Map<String, Integer> maxLocals = (hasCustomExecutorsConfigured()
                    || constantPoolMentions(cr, SPILL_TRIGGER_NAMES)) ? collectMaxLocals(cr) : null;
            ClassWriter cw = new ClassWriter(cr, ClassWriter.COMPUTE_MAXS);
            SketchClassVisitor cv = new SketchClassVisitor(cw, loader, maxLocals);
            cr.accept(cv, 0);
            return cv.modified ? cw.toByteArray() : null;
        } catch (Throwable ignored) {
            return null;
        } finally {
            IN_TRANSFORM.set(Boolean.FALSE);
        }
    }

    /**
     * Method names whose call sites may need their arguments spilled to fresh locals (timed {@code tryLock}; a task
     * argument that is neither last nor first of two, e.g. {@code schedule(task, delay, unit)}). Only classes whose
     * constant pool mentions one of them pay for the {@code max_locals} pre-pass.
     */
    private static final byte[][] SPILL_TRIGGER_NAMES = spillTriggerNames();

    private static byte[][] spillTriggerNames() {
        Set<String> names = new HashSet<String>(JDK_EXECUTOR_SUBMIT_METHODS);
        names.addAll(THIRD_PARTY_DESCRIPTOR_METHODS);
        // Very common names that only match vert.x callbacks (never a SUBMIT rule) would make most classes pay.
        names.remove("map");
        names.remove("compose");
        names.add("tryLock");
        byte[][] out = new byte[names.size()][];
        int i = 0;
        for (String n : names) {
            out[i++] = n.getBytes(java.nio.charset.StandardCharsets.US_ASCII);
        }
        return out;
    }

    /** True when a CONSTANT_Utf8 entry of the class equals one of {@code names} (ASCII). */
    static boolean constantPoolMentions(ClassReader cr, byte[][] names) {
        int count = cr.getItemCount();
        for (int i = 1; i < count; i++) {
            int off = cr.getItem(i);
            if (off <= 0 || cr.readByte(off - 1) != 1) {
                continue;
            }
            int len = cr.readUnsignedShort(off);
            for (byte[] name : names) {
                if (name.length != len) {
                    continue;
                }
                int k = 0;
                while (k < len && cr.readByte(off + 2 + k) == (name[k] & 0xFF)) {
                    k++;
                }
                if (k == len) {
                    return true;
                }
            }
        }
        return false;
    }

    /** {@code name + descriptor -> max_locals} of every method with code, read from the class file. */
    static Map<String, Integer> collectMaxLocals(ClassReader cr) {
        final Map<String, Integer> out = new HashMap<String, Integer>();
        cr.accept(new ClassVisitor(Opcodes.ASM9) {
            @Override
            public MethodVisitor visitMethod(
                    int access, final String name, final String descriptor, String signature, String[] exceptions) {
                return new MethodVisitor(Opcodes.ASM9) {
                    @Override
                    public void visitMaxs(int maxStack, int maxLocals) {
                        out.put(name + descriptor, Integer.valueOf(maxLocals));
                    }
                };
            }
        }, ClassReader.SKIP_DEBUG | ClassReader.SKIP_FRAMES);
        return out;
    }

    private static boolean hasCustomExecutorsConfigured() {
        String prop = System.getProperty(ExecutorDescriptorRegistry.PROP_EXECUTORS);
        if (prop != null && !prop.trim().isEmpty()) {
            return true;
        }
        String env = System.getenv(ExecutorDescriptorRegistry.ENV_EXECUTORS);
        return env != null && !env.trim().isEmpty();
    }

    private static final class SketchClassVisitor extends ClassVisitor {
        private final ClassLoader loader;
        private ExecutorDescriptorRegistry descriptorRegistry;
        private ExecutorDescriptorRegistry.HierarchyLookup hierarchyLookup;
        private int classVersion = Opcodes.V1_8;
        private String className = "";
        private String superName = "";
        private boolean isInterface = false;
        private String sourceFile = "";
        private Boolean cachedThreadSubclass;
        private Boolean cachedRunnable;
        private Boolean cachedCallable;
        private Boolean cachedSupplier;
        private final Map<String, Integer> maxLocals;
        boolean modified = false;

        SketchClassVisitor(ClassVisitor cv, ClassLoader loader, Map<String, Integer> maxLocals) {
            super(Opcodes.ASM9, cv);
            this.loader = loader;
            this.maxLocals = maxLocals;
        }

        ExecutorDescriptorRegistry getDescriptorRegistryLazy() {
            ExecutorDescriptorRegistry reg = descriptorRegistry;
            if (reg == null) {
                reg = ExecutorDescriptorRegistry.getCurrent();
                descriptorRegistry = reg;
            }
            return reg;
        }

        ExecutorDescriptorRegistry.HierarchyLookup getHierarchyLookupLazy() {
            ExecutorDescriptorRegistry.HierarchyLookup lookup = hierarchyLookup;
            if (lookup == null) {
                lookup = new ExecutorDescriptorRegistry.HierarchyLookup() {
                    @Override
                    public boolean isAssignable(String candidateInternalName, String targetInternalName) {
                        return RewindTypeFilter.isAssignableType(
                                SketchClassVisitor.this.loader, candidateInternalName, targetInternalName);
                    }
                };
                hierarchyLookup = lookup;
            }
            return lookup;
        }

        @Override
        public void visit(
                int version,
                int access,
                String name,
                String signature,
                String superName,
                String[] interfaces
        ) {
            this.classVersion = version;
            this.className = name != null ? name : "";
            this.superName = superName;
            this.isInterface = (access & Opcodes.ACC_INTERFACE) != 0;
            // A1:SK-03: metadata of the class being defined belongs to its defining loader's cache.
            RewindTypeFilter.cacheTypeInfo(loader, name, superName, interfaces, this.isInterface);
            super.visit(version, access, name, signature, superName, interfaces);
        }

        @Override
        public void visitSource(String source, String debug) {
            this.sourceFile = source != null ? source : "";
            super.visitSource(source, debug);
        }

        @Override
        public MethodVisitor visitMethod(
                int access,
                String name,
                String descriptor,
                String signature,
                String[] exceptions
        ) {
            MethodVisitor mv = super.visitMethod(access, name, descriptor, signature, exceptions);
            if (mv == null) {
                return null;
            }
            if ("$jacocoInit".equals(name) || name.startsWith("$jacoco")) {
                return mv;
            }
            boolean hasBody = (access & (Opcodes.ACC_ABSTRACT | Opcodes.ACC_NATIVE)) == 0;
            if (!hasBody) {
                return mv;
            }
            boolean isInit = "<init>".equals(name);
            boolean isClinit = "<clinit>".equals(name);
            boolean isStatic = (access & Opcodes.ACC_STATIC) != 0;
            boolean hookSynchronized = !isInit && !isClinit && (access & Opcodes.ACC_SYNCHRONIZED) != 0;
            boolean hookTask = !isStatic && !isInit && !isClinit && isTaskEntryMethod(name, descriptor);
            Integer ml = maxLocals != null ? maxLocals.get(name + descriptor) : null;

            return new SketchMethodVisitor(
                    mv,
                    this,
                    classVersion,
                    className,
                    sourceFile,
                    name,
                    isStatic,
                    hookSynchronized,
                    hookTask,
                    loader,
                    ml != null ? ml.intValue() : -1
            );
        }

        private boolean isThreadSubclassLazy() {
            if (cachedThreadSubclass == null) {
                cachedThreadSubclass = Boolean.valueOf(
                        !isInterface && RewindTypeFilter.isThreadSubclass(loader, superName));
            }
            return cachedThreadSubclass.booleanValue();
        }

        private boolean isRunnableLazy() {
            if (cachedRunnable == null) {
                cachedRunnable = Boolean.valueOf(
                        !isInterface && RewindTypeFilter.isAssignableType(loader, className, "java/lang/Runnable"));
            }
            return cachedRunnable.booleanValue();
        }

        private boolean isCallableLazy() {
            if (cachedCallable == null) {
                cachedCallable = Boolean.valueOf(
                        !isInterface && RewindTypeFilter.isAssignableType(
                                loader, className, "java/util/concurrent/Callable"));
            }
            return cachedCallable.booleanValue();
        }

        private boolean isSupplierLazy() {
            if (cachedSupplier == null) {
                cachedSupplier = Boolean.valueOf(
                        !isInterface && RewindTypeFilter.isAssignableType(
                                loader, className, "java/util/function/Supplier"));
            }
            return cachedSupplier.booleanValue();
        }

        private boolean isTaskEntryMethod(String name, String descriptor) {
            if ("run".equals(name) && "()V".equals(descriptor) && (isThreadSubclassLazy() || isRunnableLazy())) {
                return true;
            }
            if ("call".equals(name) && "()Ljava/lang/Object;".equals(descriptor) && isCallableLazy()) {
                return true;
            }
            if ("get".equals(name) && "()Ljava/lang/Object;".equals(descriptor) && isSupplierLazy()) {
                return true;
            }
            if (hasCustomExecutorsConfigured()) {
                return getDescriptorRegistryLazy().matchMethodEntry(
                        className, name, descriptor, getHierarchyLookupLazy()) != null;
            }
            return false;
        }
    }

    private static final class SketchMethodVisitor extends MethodVisitor {
        private final SketchClassVisitor ownerVisitor;
        private final int classVersion;
        private final String className;
        private final String sourceFile;
        private final String methodName;
        private final boolean isStatic;
        private final boolean hookSynchronized;
        private final boolean hookTask;
        private final ClassLoader loader;
        /** First local slot above the method's own {@code max_locals} (spill area), or -1 when unknown. */
        private final int firstFreeLocal;
        /** Start of the catch-all range that records exits of synchronized / task methods (A1:SK-02). */
        private final Label bodyStart = new Label();
        private boolean slot0Written = false;

        private int currentLine = 0;

        SketchMethodVisitor(
                MethodVisitor mv,
                SketchClassVisitor ownerVisitor,
                int classVersion,
                String className,
                String sourceFile,
                String methodName,
                boolean isStatic,
                boolean hookSynchronized,
                boolean hookTask,
                ClassLoader loader,
                int firstFreeLocal
        ) {
            super(Opcodes.ASM9, mv);
            this.ownerVisitor = ownerVisitor;
            this.classVersion = classVersion;
            this.className = className;
            this.sourceFile = sourceFile;
            this.methodName = methodName;
            this.isStatic = isStatic;
            this.hookSynchronized = hookSynchronized;
            this.hookTask = hookTask;
            this.loader = loader;
            this.firstFreeLocal = firstFreeLocal;
        }

        private String entryLoc() {
            String base = (sourceFile != null && !sourceFile.isEmpty()) ? sourceFile : className;
            return base + "#" + methodName;
        }

        private String currentLoc() {
            if (sourceFile != null && !sourceFile.isEmpty()) {
                return currentLine > 0 ? (sourceFile + ":" + currentLine) : (sourceFile + "#" + methodName);
            }
            return currentLine > 0 ? (className + ":" + currentLine) : (className + "#" + methodName);
        }

        @Override
        public void visitLineNumber(int line, Label start) {
            this.currentLine = line;
            super.visitLineNumber(line, start);
        }

        @Override
        public void visitCode() {
            super.visitCode();
            if (hookTask) {
                mv.visitVarInsn(Opcodes.ALOAD, 0);
                mv.visitLdcInsn(entryLoc());
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onTaskEntry", HOOK_DESC, false);
                ownerVisitor.modified = true;
            }
            if (hookSynchronized) {
                pushSynchronizedMonitor();
                mv.visitLdcInsn(entryLoc());
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onMonitorEnter", HOOK_DESC, false);
                ownerVisitor.modified = true;
            }
            if (hookSynchronized || hookTask) {
                mv.visitLabel(bodyStart);
            }
        }

        @Override
        public void visitVarInsn(int opcode, int var) {
            if (var == 0 && opcode >= Opcodes.ISTORE && opcode <= Opcodes.ASTORE) {
                slot0Written = true;
            }
            super.visitVarInsn(opcode, var);
        }

        @Override
        public void visitIincInsn(int var, int increment) {
            if (var == 0) {
                slot0Written = true;
            }
            super.visitIincInsn(var, increment);
        }

        /**
         * A1:SK-02: exits of synchronized / task methods by ANY exception (thrown here or by a callee) are recorded
         * by a catch-all handler that runs the exit hooks and rethrows the same Throwable; it is the last entry of
         * the exception table, so the method's own handlers still see their exceptions first. Normal exits are
         * recorded before each return opcode.
         */
        @Override
        public void visitMaxs(int maxStack, int maxLocals) {
            if (hookSynchronized || hookTask) {
                if (!isStatic && slot0Written) {
                    // The handler frame needs `this` in slot 0; leave the whole class untransformed.
                    throw new IllegalStateException("sketch: slot 0 reassigned in " + className + "." + methodName);
                }
                Label bodyEnd = new Label();
                Label handler = new Label();
                mv.visitLabel(bodyEnd);
                mv.visitTryCatchBlock(bodyStart, bodyEnd, handler, null);
                mv.visitLabel(handler);
                if (classVersion >= Opcodes.V1_6) {
                    Object[] locals = isStatic ? new Object[0] : new Object[]{className};
                    mv.visitFrame(Opcodes.F_FULL, locals.length, locals, 1, new Object[]{"java/lang/Throwable"});
                }
                emitExitHooks(entryLoc());
                mv.visitInsn(Opcodes.ATHROW);
            }
            super.visitMaxs(maxStack, maxLocals);
        }

        private void emitExitHooks(String loc) {
            if (hookSynchronized) {
                pushSynchronizedMonitor();
                mv.visitLdcInsn(loc);
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onMonitorExit", HOOK_DESC, false);
                ownerVisitor.modified = true;
            }
            if (hookTask) {
                mv.visitVarInsn(Opcodes.ALOAD, 0);
                mv.visitLdcInsn(loc);
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onTaskExit", HOOK_DESC, false);
                ownerVisitor.modified = true;
            }
        }

        @Override
        public void visitInsn(int opcode) {
            if (opcode == Opcodes.MONITORENTER) {
                // A1:SK-01: record the acquisition after MONITORENTER succeeded (a blocked thread does not hold it).
                mv.visitInsn(Opcodes.DUP);
                super.visitInsn(opcode);
                mv.visitLdcInsn(currentLoc());
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onMonitorEnter", HOOK_DESC, false);
                ownerVisitor.modified = true;
                return;
            }
            if (opcode == Opcodes.MONITOREXIT) {
                mv.visitInsn(Opcodes.DUP);
                mv.visitLdcInsn(currentLoc());
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onMonitorExit", HOOK_DESC, false);
                ownerVisitor.modified = true;
                super.visitInsn(opcode);
                return;
            }
            if (isReturnOpcode(opcode)) {
                emitExitHooks(currentLoc());
            }
            super.visitInsn(opcode);
        }

        @Override
        public void visitMethodInsn(
                int opcode,
                String owner,
                String name,
                String descriptor,
                boolean isInterface
        ) {
            if (owner == null
                    || "<init>".equals(name)
                    || "<clinit>".equals(name)
                    || owner.startsWith("dev/rewind/")) {
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                return;
            }

            String loc = currentLoc();

            // 1. java.util.concurrent.locks.Lock lock() / lockInterruptibly() / tryLock(..) / unlock()
            //    A1:SK-01: acquisitions are recorded after the call returned normally (tryLock: only when it
            //    returned true); the release is recorded before unlock() runs. The receiver is DUPed below the
            //    original call, whose operands are untouched.
            if ((opcode == Opcodes.INVOKEINTERFACE
                    || opcode == Opcodes.INVOKEVIRTUAL
                    || opcode == Opcodes.INVOKESPECIAL)
                    && isLockMethod(name, descriptor)
                    && isLockOwner(owner)) {
                if ("()V".equals(descriptor) && ("lock".equals(name) || "lockInterruptibly".equals(name))) {
                    mv.visitInsn(Opcodes.DUP);
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                    mv.visitLdcInsn(loc);
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onLockAcquire", HOOK_DESC, false);
                    ownerVisitor.modified = true;
                    return;
                }
                if ("()V".equals(descriptor) && "unlock".equals(name)) {
                    mv.visitInsn(Opcodes.DUP);
                    mv.visitLdcInsn(loc);
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onLockRelease", HOOK_DESC, false);
                    ownerVisitor.modified = true;
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                    return;
                }
                if ("()Z".equals(descriptor)) {
                    mv.visitInsn(Opcodes.DUP);
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                    emitTryAcquireHook(loc);
                    return;
                }
                if (firstFreeLocal >= 0) {
                    // tryLock(long, TimeUnit): spill the arguments to reach the receiver.
                    Type[] args = Type.getArgumentTypes(descriptor);
                    int[] slots = spillArgs(args);
                    mv.visitInsn(Opcodes.DUP);
                    reloadArgs(args, slots);
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                    emitTryAcquireHook(loc);
                    return;
                }
                // max_locals unknown: leave the call as is and record nothing for it.
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                return;
            }

            // 2. Thread.start()
            if ((opcode == Opcodes.INVOKEVIRTUAL || opcode == Opcodes.INVOKESPECIAL)
                    && "start".equals(name)
                    && "()V".equals(descriptor)
                    && ("java/lang/Thread".equals(owner)
                    || (!owner.startsWith("java/") && RewindTypeFilter.isThreadSubclass(loader, owner)))) {
                mv.visitInsn(Opcodes.DUP);
                mv.visitLdcInsn(loc);
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onThreadStart", HOOK_DESC, false);
                ownerVisitor.modified = true;
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                return;
            }

            // 3. CompletableFuture async factories, combinators, and completion
            if ("java/util/concurrent/CompletableFuture".equals(owner)) {
                if (opcode == Opcodes.INVOKESTATIC) {
                    if ("runAsync".equals(name) || "supplyAsync".equals(name)) {
                        Type[] args = Type.getArgumentTypes(descriptor);
                        if (args.length == 1 && isReferenceType(args[0])) {
                            mv.visitInsn(Opcodes.DUP);
                            mv.visitLdcInsn(loc);
                            mv.visitMethodInsn(
                                    Opcodes.INVOKESTATIC, RECORDER, "onExecutorEnqueue", HOOK_DESC, false);
                            ownerVisitor.modified = true;
                        } else if (args.length == 2 && isReferenceType(args[0]) && isSingleSlotType(args[1])) {
                            mv.visitInsn(Opcodes.DUP2);
                            mv.visitInsn(Opcodes.POP);
                            mv.visitLdcInsn(loc);
                            mv.visitMethodInsn(
                                    Opcodes.INVOKESTATIC, RECORDER, "onExecutorEnqueue", HOOK_DESC, false);
                            ownerVisitor.modified = true;
                        }
                        super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                        if (isFutureReturnType(Type.getReturnType(descriptor))) {
                            mv.visitInsn(Opcodes.DUP);
                            mv.visitLdcInsn(loc);
                            mv.visitMethodInsn(
                                    Opcodes.INVOKESTATIC, RECORDER, "onFutureRegister", HOOK_DESC, false);
                            ownerVisitor.modified = true;
                        }
                        return;
                    }
                    if (("allOf".equals(name)
                            || "anyOf".equals(name)
                            || "completedFuture".equals(name)
                            || "failedFuture".equals(name))
                            && isFutureReturnType(Type.getReturnType(descriptor))) {
                        super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                        mv.visitInsn(Opcodes.DUP);
                        mv.visitLdcInsn(loc);
                        mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onFutureRegister", HOOK_DESC, false);
                        ownerVisitor.modified = true;
                        return;
                    }
                } else if (opcode == Opcodes.INVOKEVIRTUAL) {
                    if (("complete".equals(name) && "(Ljava/lang/Object;)Z".equals(descriptor))
                            || ("completeExceptionally".equals(name)
                            && "(Ljava/lang/Throwable;)Z".equals(descriptor))) {
                        // A1:SK-01: [f v] -> [f v f v] -> call -> [f v Z] -> hook(f, v, Z, loc) -> [Z]; the
                        // completion is recorded only when this call completed the future.
                        mv.visitInsn(Opcodes.DUP2);
                        super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                        mv.visitLdcInsn(loc);
                        mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onFutureCompleteResult",
                                "(Ljava/lang/Object;Ljava/lang/Object;ZLjava/lang/String;)Z", false);
                        ownerVisitor.modified = true;
                        return;
                    }
                }
            }

            // 4. Fast JDK Executor / ExecutorService / ForkJoinPool / CompletionStage handling
            //    (avoids loading ExecutorDescriptorRegistry / parsing JSON for standard JDK code).
            if (opcode != Opcodes.INVOKESTATIC
                    && JDK_EXECUTOR_SUBMIT_METHODS.contains(name)
                    && isJdkExecutorOwner(owner)) {
                emitSubmitHooksAndInvoke(opcode, owner, name, descriptor, isInterface, -1, loc);
                return;
            }
            if (opcode != Opcodes.INVOKESTATIC
                    && COMPLETION_STAGE_CALLBACK_METHODS.contains(name)
                    && isCompletionStageOwner(owner)
                    && isFutureReturnType(Type.getReturnType(descriptor))) {
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                mv.visitInsn(Opcodes.DUP);
                mv.visitLdcInsn(loc);
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onFutureRegister", HOOK_DESC, false);
                ownerVisitor.modified = true;
                return;
            }

            // 5. Lazy ExecutorDescriptorRegistry fallback only when custom descriptors are configured
            //    or a non-JDK owner matches a known third-party async/executor method name.
            if (shouldCheckDescriptorRegistry(owner, name)) {
                ExecutorDescriptorRegistry.MatchedCall matched = ownerVisitor.getDescriptorRegistryLazy()
                        .matchCallSite(owner, name, descriptor, ownerVisitor.getHierarchyLookupLazy());
                if (matched != null) {
                    ExecutorDescriptorRegistry.MethodKind kind = matched.rule.kind;
                    if (kind == ExecutorDescriptorRegistry.MethodKind.SUBMIT
                            && !"invokeAll".equals(name)
                            && !"invokeAny".equals(name)) {
                        emitSubmitHooksAndInvoke(
                                opcode, owner, name, descriptor, isInterface, matched.rule.taskParam, loc);
                        return;
                    }
                    if (kind == ExecutorDescriptorRegistry.MethodKind.CALLBACK
                            && isFutureReturnType(Type.getReturnType(descriptor))) {
                        super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                        mv.visitInsn(Opcodes.DUP);
                        mv.visitLdcInsn(loc);
                        mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onFutureRegister", HOOK_DESC, false);
                        ownerVisitor.modified = true;
                        return;
                    }
                }
            }

            super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
        }

        private void emitSubmitHooksAndInvoke(
                int opcode,
                String owner,
                String name,
                String descriptor,
                boolean isInterface,
                int ruleTaskParam,
                String loc
        ) {
            Type[] argTypes = Type.getArgumentTypes(descriptor);
            int taskIdx = selectTaskArgIndex(ruleTaskParam, argTypes);
            if (taskIdx >= 0 && isReferenceType(argTypes[taskIdx])) {
                if (taskIdx == argTypes.length - 1) {
                    mv.visitInsn(Opcodes.DUP);
                    mv.visitLdcInsn(loc);
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onExecutorEnqueue", HOOK_DESC, false);
                    ownerVisitor.modified = true;
                } else if (argTypes.length == 2 && taskIdx == 0 && isSingleSlotType(argTypes[1])) {
                    mv.visitInsn(Opcodes.DUP2);
                    mv.visitInsn(Opcodes.POP);
                    mv.visitLdcInsn(loc);
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onExecutorEnqueue", HOOK_DESC, false);
                    ownerVisitor.modified = true;
                } else if (firstFreeLocal >= 0) {
                    // A1:SK-04: e.g. schedule(task, long, TimeUnit): spill the arguments, record the task, reload.
                    int[] slots = spillArgs(argTypes);
                    mv.visitVarInsn(Opcodes.ALOAD, slots[taskIdx]);
                    mv.visitLdcInsn(loc);
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onExecutorEnqueue", HOOK_DESC, false);
                    reloadArgs(argTypes, slots);
                    ownerVisitor.modified = true;
                }
            }
            super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
            if (isFutureReturnType(Type.getReturnType(descriptor))) {
                mv.visitInsn(Opcodes.DUP);
                mv.visitLdcInsn(loc);
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onFutureRegister", HOOK_DESC, false);
                ownerVisitor.modified = true;
            }
        }

        private boolean isJdkExecutorOwner(String owner) {
            if (JDK_EXECUTOR_OWNERS.contains(owner)) {
                return true;
            }
            if (owner.startsWith("java/") || owner.startsWith("javax/") || owner.startsWith("jdk/")) {
                return false;
            }
            return RewindTypeFilter.isAssignableType(loader, owner, "java/util/concurrent/Executor");
        }

        private static boolean isCompletionStageOwner(String owner) {
            return "java/util/concurrent/CompletableFuture".equals(owner)
                    || "java/util/concurrent/CompletionStage".equals(owner);
        }

        private static boolean shouldCheckDescriptorRegistry(String owner, String name) {
            if (hasCustomExecutorsConfigured()) {
                return true;
            }
            if (owner.startsWith("java/") || owner.startsWith("javax/") || owner.startsWith("jdk/")) {
                return false;
            }
            if (!THIRD_PARTY_DESCRIPTOR_METHODS.contains(name)) {
                return false;
            }
            if ("map".equals(name) || "compose".equals(name)) {
                return owner.startsWith("io/vertx/");
            }
            return true;
        }

        private void pushSynchronizedMonitor() {
            if (isStatic) {
                if (classVersion >= Opcodes.V1_5) {
                    mv.visitLdcInsn(Type.getObjectType(className));
                } else {
                    mv.visitLdcInsn(className);
                }
            } else {
                mv.visitVarInsn(Opcodes.ALOAD, 0);
            }
        }

        /** [.. lock Z] -> onLockTryAcquire(lock, Z, loc) -> [.. Z] */
        private void emitTryAcquireHook(String loc) {
            mv.visitLdcInsn(loc);
            mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onLockTryAcquire",
                    "(Ljava/lang/Object;ZLjava/lang/String;)Z", false);
            ownerVisitor.modified = true;
        }

        /**
         * Stores the top {@code args.length} operands (args[0] deepest) into fresh locals above the method's own
         * {@code max_locals}; returns each argument's slot. The slots are dead right after {@link #reloadArgs}, so
         * every call site reuses the same area and no stack map frame ever has to describe them.
         */
        private int[] spillArgs(Type[] args) {
            int[] slots = new int[args.length];
            int next = firstFreeLocal;
            for (int i = 0; i < args.length; i++) {
                slots[i] = next;
                next += args[i].getSize();
            }
            for (int i = args.length - 1; i >= 0; i--) {
                mv.visitVarInsn(args[i].getOpcode(Opcodes.ISTORE), slots[i]);
            }
            return slots;
        }

        private void reloadArgs(Type[] args, int[] slots) {
            for (int i = 0; i < args.length; i++) {
                mv.visitVarInsn(args[i].getOpcode(Opcodes.ILOAD), slots[i]);
            }
        }

        private static boolean isLockMethod(String name, String descriptor) {
            if ("()V".equals(descriptor)) {
                return "lock".equals(name) || "lockInterruptibly".equals(name) || "unlock".equals(name);
            }
            return "tryLock".equals(name)
                    && ("()Z".equals(descriptor) || "(JLjava/util/concurrent/TimeUnit;)Z".equals(descriptor));
        }

        private boolean isLockOwner(String owner) {
            if (LOCK_OWNERS.contains(owner)) {
                return true;
            }
            if (owner.startsWith("java/") || owner.startsWith("javax/") || owner.startsWith("jdk/")) {
                return false;
            }
            return RewindTypeFilter.isAssignableType(loader, owner, "java/util/concurrent/locks/Lock");
        }

        private static boolean isReturnOpcode(int opcode) {
            return opcode >= Opcodes.IRETURN && opcode <= Opcodes.RETURN;
        }

        private static boolean isReferenceType(Type t) {
            int sort = t.getSort();
            return sort == Type.OBJECT || sort == Type.ARRAY;
        }

        private static boolean isSingleSlotType(Type t) {
            int sort = t.getSort();
            return sort != Type.LONG && sort != Type.DOUBLE && sort != Type.VOID;
        }

        private static boolean isFutureReturnType(Type ret) {
            if (ret == null || ret.getSort() != Type.OBJECT) {
                return false;
            }
            return FUTURE_RETURN_TYPES.contains(ret.getInternalName());
        }

        private static int selectTaskArgIndex(int ruleTaskParam, Type[] argTypes) {
            if (argTypes.length == 0) {
                return -1;
            }
            if (ruleTaskParam >= 0 && ruleTaskParam < argTypes.length) {
                return ruleTaskParam;
            }
            for (int i = 0; i < argTypes.length; i++) {
                String d = argTypes[i].getDescriptor();
                if ("Ljava/lang/Runnable;".equals(d)
                        || "Ljava/util/concurrent/Callable;".equals(d)
                        || "Ljava/util/concurrent/ForkJoinTask;".equals(d)) {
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
    }
}
