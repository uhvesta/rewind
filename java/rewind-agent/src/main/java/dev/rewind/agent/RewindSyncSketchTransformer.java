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
import java.util.HashSet;
import java.util.List;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;

/**
 * Lightweight Tier 2 bytecode transformer ({@code mode=profile,tier=tier2}).
 *
 * <p>Emits pure record-only {@code INVOKESTATIC} hooks into
 * {@code dev/rewind/rt/RewindSyncSketchRecorder} using {@link ClassWriter#COMPUTE_MAXS}
 * without adding local variables, labels, or branches so {@code StackMapTable} stays intact
 * and program semantics are never altered.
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
            ClassReader cr = new ClassReader(classfileBuffer);
            ClassWriter cw = new ClassWriter(cr, ClassWriter.COMPUTE_MAXS);
            SketchClassVisitor cv = new SketchClassVisitor(cw, loader);
            cr.accept(cv, 0);
            return cv.modified ? cw.toByteArray() : null;
        } catch (Throwable ignored) {
            return null;
        } finally {
            IN_TRANSFORM.set(Boolean.FALSE);
        }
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
        boolean modified = false;

        SketchClassVisitor(ClassVisitor cv, ClassLoader loader) {
            super(Opcodes.ASM9, cv);
            this.loader = loader;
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
            RewindTypeFilter.cacheTypeInfo(name, superName, interfaces, this.isInterface);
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
                    loader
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
                ClassLoader loader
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
        }

        @Override
        public void visitInsn(int opcode) {
            if (opcode == Opcodes.MONITORENTER) {
                mv.visitInsn(Opcodes.DUP);
                mv.visitLdcInsn(currentLoc());
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onMonitorEnter", HOOK_DESC, false);
                ownerVisitor.modified = true;
                super.visitInsn(opcode);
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
            if (isMethodExitOpcode(opcode)) {
                if (hookSynchronized) {
                    pushSynchronizedMonitor();
                    mv.visitLdcInsn(currentLoc());
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onMonitorExit", HOOK_DESC, false);
                    ownerVisitor.modified = true;
                }
                if (hookTask) {
                    mv.visitVarInsn(Opcodes.ALOAD, 0);
                    mv.visitLdcInsn(currentLoc());
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onTaskExit", HOOK_DESC, false);
                    ownerVisitor.modified = true;
                }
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

            // 1. java.util.concurrent.locks.Lock lock() / lockInterruptibly() / unlock()
            if ((opcode == Opcodes.INVOKEINTERFACE
                    || opcode == Opcodes.INVOKEVIRTUAL
                    || opcode == Opcodes.INVOKESPECIAL)
                    && "()V".equals(descriptor)
                    && isLockOwner(owner)) {
                if ("lock".equals(name) || "lockInterruptibly".equals(name)) {
                    mv.visitInsn(Opcodes.DUP);
                    mv.visitLdcInsn(loc);
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onLockAcquire", HOOK_DESC, false);
                    ownerVisitor.modified = true;
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                    return;
                }
                if ("unlock".equals(name)) {
                    mv.visitInsn(Opcodes.DUP);
                    mv.visitLdcInsn(loc);
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onLockRelease", HOOK_DESC, false);
                    ownerVisitor.modified = true;
                    super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                    return;
                }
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
                        mv.visitInsn(Opcodes.DUP2);
                        mv.visitInsn(Opcodes.POP);
                        mv.visitLdcInsn(loc);
                        mv.visitMethodInsn(Opcodes.INVOKESTATIC, RECORDER, "onFutureComplete", HOOK_DESC, false);
                        ownerVisitor.modified = true;
                        super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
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

        private boolean isLockOwner(String owner) {
            if (LOCK_OWNERS.contains(owner)) {
                return true;
            }
            if (owner.startsWith("java/") || owner.startsWith("javax/") || owner.startsWith("jdk/")) {
                return false;
            }
            return RewindTypeFilter.isAssignableType(loader, owner, "java/util/concurrent/locks/Lock");
        }

        private static boolean isMethodExitOpcode(int opcode) {
            return (opcode >= Opcodes.IRETURN && opcode <= Opcodes.RETURN) || opcode == Opcodes.ATHROW;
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
