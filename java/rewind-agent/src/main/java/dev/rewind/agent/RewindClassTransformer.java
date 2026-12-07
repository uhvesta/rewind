package dev.rewind.agent;

import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassVisitor;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Label;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.Type;
import org.objectweb.asm.commons.AdviceAdapter;

import java.lang.instrument.ClassFileTransformer;
import java.security.ProtectionDomain;
import java.util.Set;

/**
 * ASM 9.7 bytecode transformer implementing section 4.3 instrumentation rules.
 */
public final class RewindClassTransformer implements ClassFileTransformer {
    private static final String HOOKS = "dev/rewind/rt/RewindHooks";
    private static final String REWIND_THREAD = "dev/rewind/rt/RewindThread";
    private static final String REWIND_LOCK = "dev/rewind/rt/RewindReentrantLock";
    private static final String REWIND_RANDOM = "dev/rewind/rt/RewindRandom";
    private static final String REWIND_SEMAPHORE = "dev/rewind/rt/RewindSemaphore";
    private static final String REWIND_LATCH = "dev/rewind/rt/RewindCountDownLatch";
    private static final String REWIND_TPE = "dev/rewind/rt/RewindThreadPoolExecutor";
    private static final String REWIND_STPE = "dev/rewind/rt/RewindScheduledThreadPoolExecutor";
    private static final String REWIND_ABQ = "dev/rewind/rt/RewindArrayBlockingQueue";
    private static final String REWIND_LBQ = "dev/rewind/rt/RewindLinkedBlockingQueue";
    private static final String REWIND_SQ = "dev/rewind/rt/RewindSynchronousQueue";

    private static final java.util.Map<String, String> TYPE_REWRITES = java.util.Map.of(
            "java/lang/Thread", REWIND_THREAD,
            "java/util/concurrent/locks/ReentrantLock", REWIND_LOCK,
            "java/util/concurrent/Semaphore", REWIND_SEMAPHORE,
            "java/util/concurrent/CountDownLatch", REWIND_LATCH,
            "java/util/concurrent/ThreadPoolExecutor", REWIND_TPE,
            "java/util/concurrent/ScheduledThreadPoolExecutor", REWIND_STPE,
            "java/util/concurrent/ArrayBlockingQueue", REWIND_ABQ,
            "java/util/concurrent/LinkedBlockingQueue", REWIND_LBQ,
            "java/util/concurrent/SynchronousQueue", REWIND_SQ
    );

    private static final java.util.Map<String, String> REVERSE_TYPE_REWRITES = java.util.Map.of(
            REWIND_THREAD, "java/lang/Thread",
            REWIND_LOCK, "java/util/concurrent/locks/ReentrantLock",
            REWIND_RANDOM, "java/util/Random",
            REWIND_SEMAPHORE, "java/util/concurrent/Semaphore",
            REWIND_LATCH, "java/util/concurrent/CountDownLatch",
            REWIND_TPE, "java/util/concurrent/ThreadPoolExecutor",
            REWIND_STPE, "java/util/concurrent/ScheduledThreadPoolExecutor",
            REWIND_ABQ, "java/util/concurrent/ArrayBlockingQueue",
            REWIND_LBQ, "java/util/concurrent/LinkedBlockingQueue",
            REWIND_SQ, "java/util/concurrent/SynchronousQueue"
    );

    private static final String[] EXCLUDED_PREFIXES = {
            "dev/rewind/rt/",
            "dev/rewind/agent/",
            "dev/rewind/junit/",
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
            "kotlin/"
    };

    private static final Set<String> ATOMIC_OWNERS = Set.of(
            "java/util/concurrent/atomic/AtomicInteger",
            "java/util/concurrent/atomic/AtomicLong",
            "java/util/concurrent/atomic/AtomicBoolean",
            "java/util/concurrent/atomic/AtomicReference"
    );

    private static final Set<String> ATOMIC_METHODS = Set.of(
            "get", "set", "lazySet", "getAndSet",
            "compareAndSet", "weakCompareAndSet",
            "weakCompareAndSetPlain", "weakCompareAndSetAcquire",
            "weakCompareAndSetRelease", "weakCompareAndSetVolatile",
            "getAndIncrement", "incrementAndGet",
            "getAndDecrement", "decrementAndGet",
            "getAndAdd", "addAndGet",
            "updateAndGet", "getAndUpdate"
    );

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
            ClassReader cr = new ClassReader(classfileBuffer);
            ClassWriter cw = new LoaderAwareClassWriter(cr, ClassWriter.COMPUTE_FRAMES, loader);
            RewindClassVisitor cv = new RewindClassVisitor(cw, loader, fieldMetaCache);
            cr.accept(cv, ClassReader.EXPAND_FRAMES);
            return cw.toByteArray();
        } catch (Throwable t) {
            System.err.println("[rewind-agent] Warning: failed to transform " + className + ": " + t);
            return null;
        } finally {
            dev.rewind.rt.RewindScheduler.touchHeartbeat();
        }
    }

    private static boolean isRewindInternal(String internalName) {
        return internalName.startsWith("dev/rewind/rt/")
                || internalName.startsWith("dev/rewind/agent/")
                || internalName.startsWith("dev/rewind/junit/")
                || internalName.startsWith("dev/rewind/shaded/")
                || internalName.startsWith("dev/rewind/gradle/");
    }

    private static boolean isExcluded(String internalName) {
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

    private static boolean needsComputeFrames(ClassReader cr) {
        final boolean[] needed = {false};
        cr.accept(new ClassVisitor(Opcodes.ASM9) {
            @Override
            public void visit(int version, int access, String name, String signature, String superName, String[] interfaces) {
                if ("java/lang/Thread".equals(superName) || "java/util/concurrent/locks/ReentrantLock".equals(superName)) {
                    needed[0] = true;
                }
            }

            @Override
            public MethodVisitor visitMethod(int access, String name, String descriptor, String signature, String[] exceptions) {
                if ((access & Opcodes.ACC_SYNCHRONIZED) != 0) {
                    needed[0] = true;
                }
                if (needed[0]) {
                    return null;
                }
                return new MethodVisitor(Opcodes.ASM9) {
                    @Override
                    public void visitTypeInsn(int opcode, String type) {
                        if (opcode == Opcodes.NEW && ("java/lang/Thread".equals(type)
                                || "java/util/concurrent/locks/ReentrantLock".equals(type))) {
                            needed[0] = true;
                        }
                    }
                };
            }
        }, ClassReader.SKIP_DEBUG | ClassReader.SKIP_FRAMES);
        return needed[0];
    }

    private static final class TypeInfo {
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

    private static final class LoaderAwareClassWriter extends ClassWriter {
        private final ClassLoader loader;

        LoaderAwareClassWriter(ClassReader cr, int flags, ClassLoader loader) {
            super(cr, flags);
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
            if (internalName == null) {
                return null;
            }
            TypeInfo cached = TYPE_INFO_CACHE.get(internalName);
            if (cached != null) {
                return cached;
            }
            ClassLoader cl = loader != null ? loader : ClassLoader.getSystemClassLoader();
            String resource = internalName + ".class";
            try (java.io.InputStream in = cl.getResourceAsStream(resource)) {
                if (in == null) {
                    return null;
                }
                ClassReader reader = new ClassReader(in);
                TypeInfo info = new TypeInfo(
                        reader.getSuperName(),
                        reader.getInterfaces(),
                        (reader.getAccess() & Opcodes.ACC_INTERFACE) != 0
                );
                TYPE_INFO_CACHE.put(internalName, info);
                return info;
            } catch (Throwable ignored) {
                return null;
            }
        }

        private static String mapInternal(String internalName) {
            String mapped = REVERSE_TYPE_REWRITES.get(internalName);
            return mapped != null ? mapped : internalName;
        }
    }

    private static final class RewindClassVisitor extends ClassVisitor {
        private final ClassLoader loader;
        private final FieldMetaCache fieldMetaCache;
        private String className = "";
        private String sourceFile = "";
        private boolean isThreadSubclass = false;
        private boolean isLockSubclass = false;
        private boolean isInterface = false;

        RewindClassVisitor(ClassVisitor cv, ClassLoader loader, FieldMetaCache fieldMetaCache) {
            super(Opcodes.ASM9, cv);
            this.loader = loader;
            this.fieldMetaCache = fieldMetaCache;
        }

        @Override
        public void visit(int version, int access, String name, String signature, String superName, String[] interfaces) {
            this.className = name;
            this.isInterface = (access & Opcodes.ACC_INTERFACE) != 0;
            String rewrittenSuper = TYPE_REWRITES.get(superName);
            String actualSuper = rewrittenSuper != null ? rewrittenSuper : superName;
            if ("java/lang/Thread".equals(superName)) {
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
        public MethodVisitor visitMethod(int access, String name, String descriptor, String signature, String[] exceptions) {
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
                    className, sourceFile, isStatic, isClinit, isInit, isInterface,
                    isThreadSubclass, isLockSubclass, wrapSynchronized, isThreadRun,
                    loader, fieldMetaCache
            );
        }
    }

    private static final class RewindMethodVisitor extends AdviceAdapter {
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
                ClassLoader loader,
                FieldMetaCache fieldMetaCache
        ) {
            super(Opcodes.ASM9, mv, access, name, descriptor);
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
                pushInt(currentLine);
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "monitorEnter", "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
            }
            if (wrapSynchronized || isThreadRun || isClinit) {
                tryStart = new Label();
                tryEnd = new Label();
                catchHandler = new Label();
                mv.visitTryCatchBlock(tryStart, tryEnd, catchHandler, null);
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
                pushInt(currentLine);
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "monitorExit", "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
            }
            if (isThreadRun) {
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onThreadBodyExit", "()V", false);
            }
            if (isClinit) {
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
                    pushInt(currentLine);
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "monitorExit", "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
                }
                if (isThreadRun) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onThreadBodyExit", "()V", false);
                }
                if (isClinit) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onClinitExit", "()V", false);
                }
                mv.visitInsn(Opcodes.ATHROW);
            }
            super.visitMaxs(maxStack, maxLocals);
        }

        @Override
        public void visitLineNumber(int line, Label start) {
            this.currentLine = line;
            super.visitLineNumber(line, start);
            if (!isClinit && (!isInit || methodEntered)) {
                mv.visitLdcInsn(className);
                mv.visitLdcInsn(sourceFile);
                pushInt(line);
                mv.visitLdcInsn("line");
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onStep", "(Ljava/lang/String;Ljava/lang/String;ILjava/lang/String;)V", false);
            }
        }

        @Override
        public void visitFieldInsn(int opcode, String owner, String name, String descriptor) {
            if (!isClinit && !isInit && !isInterface
                    && !owner.startsWith("java/") && !owner.startsWith("javax/")
                    && !isRewindInternal(owner)
                    && !fieldMetaCache.shouldSkipField(loader, owner, name)) {
                boolean isWrite = (opcode == Opcodes.PUTFIELD || opcode == Opcodes.PUTSTATIC);
                mv.visitLdcInsn(owner);
                mv.visitLdcInsn(name);
                mv.visitInsn(isWrite ? Opcodes.ICONST_1 : Opcodes.ICONST_0);
                mv.visitLdcInsn(sourceFile);
                pushInt(currentLine);
                mv.visitMethodInsn(
                        Opcodes.INVOKESTATIC,
                        HOOKS,
                        "onFieldAccess",
                        "(Ljava/lang/String;Ljava/lang/String;ZLjava/lang/String;I)V",
                        false
                );
            }
            super.visitFieldInsn(opcode, owner, name, descriptor);
        }

        @Override
        public void visitInsn(int opcode) {
            if (!isClinit && opcode == Opcodes.MONITORENTER) {
                mv.visitLdcInsn(sourceFile);
                pushInt(currentLine);
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "monitorEnter", "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
                return;
            }
            if (!isClinit && opcode == Opcodes.MONITOREXIT) {
                mv.visitLdcInsn(sourceFile);
                pushInt(currentLine);
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "monitorExit", "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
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
        public void visitMethodInsn(int opcode, String owner, String name, String descriptor, boolean isInterface) {
            // Constructor rewrites (also active in <clinit> and <init>)
            if (opcode == Opcodes.INVOKESPECIAL && "<init>".equals(name)) {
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
                if ("newFixedThreadPool".equals(name) && "(I)Ljava/util/concurrent/ExecutorService;".equals(descriptor)) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "newFixedThreadPool", descriptor, false);
                    return;
                }
                if ("newFixedThreadPool".equals(name) && "(ILjava/util/concurrent/ThreadFactory;)Ljava/util/concurrent/ExecutorService;".equals(descriptor)) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "newFixedThreadPool", descriptor, false);
                    return;
                }
                if ("newCachedThreadPool".equals(name) && "()Ljava/util/concurrent/ExecutorService;".equals(descriptor)) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "newCachedThreadPool", descriptor, false);
                    return;
                }
                if ("newCachedThreadPool".equals(name) && "(Ljava/util/concurrent/ThreadFactory;)Ljava/util/concurrent/ExecutorService;".equals(descriptor)) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "newCachedThreadPool", descriptor, false);
                    return;
                }
                if ("newSingleThreadExecutor".equals(name) && "()Ljava/util/concurrent/ExecutorService;".equals(descriptor)) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "newSingleThreadExecutor", descriptor, false);
                    return;
                }
                if ("newSingleThreadExecutor".equals(name) && "(Ljava/util/concurrent/ThreadFactory;)Ljava/util/concurrent/ExecutorService;".equals(descriptor)) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "newSingleThreadExecutor", descriptor, false);
                    return;
                }
                if ("newVirtualThreadPerTaskExecutor".equals(name) && "()Ljava/util/concurrent/ExecutorService;".equals(descriptor)) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "newVirtualThreadPerTaskExecutor", descriptor, false);
                    return;
                }
                if ("newScheduledThreadPool".equals(name) && "(I)Ljava/util/concurrent/ScheduledExecutorService;".equals(descriptor)) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "newScheduledThreadPool", descriptor, false);
                    return;
                }
                if ("newScheduledThreadPool".equals(name) && "(ILjava/util/concurrent/ThreadFactory;)Ljava/util/concurrent/ScheduledExecutorService;".equals(descriptor)) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "newScheduledThreadPool", descriptor, false);
                    return;
                }
                if ("newSingleThreadScheduledExecutor".equals(name) && "()Ljava/util/concurrent/ScheduledExecutorService;".equals(descriptor)) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "newSingleThreadScheduledExecutor", descriptor, false);
                    return;
                }
                if ("newSingleThreadScheduledExecutor".equals(name) && "(Ljava/util/concurrent/ThreadFactory;)Ljava/util/concurrent/ScheduledExecutorService;".equals(descriptor)) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "newSingleThreadScheduledExecutor", descriptor, false);
                    return;
                }
            }

            // CompletableFuture.runAsync(Runnable) / supplyAsync(Supplier) -> cooperative commonPool
            if (opcode == Opcodes.INVOKESTATIC && "java/util/concurrent/CompletableFuture".equals(owner)) {
                if ("runAsync".equals(name) && "(Ljava/lang/Runnable;)Ljava/util/concurrent/CompletableFuture;".equals(descriptor)) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "cfRunAsync", descriptor, false);
                    return;
                }
                if ("supplyAsync".equals(name) && "(Ljava/util/function/Supplier;)Ljava/util/concurrent/CompletableFuture;".equals(descriptor)) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "cfSupplyAsync", descriptor, false);
                    return;
                }
            }

            if (isClinit) {
                // External-boundary auditing & deterministic fault injection (network + subprocess)
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/net/Socket".equals(owner) && "connect".equals(name)) {
                if ("(Ljava/net/SocketAddress;)V".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketConnect",
                            "(Ljava/net/Socket;Ljava/net/SocketAddress;Ljava/lang/String;I)V", false);
                    return;
                }
                if ("(Ljava/net/SocketAddress;I)V".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketConnect",
                            "(Ljava/net/Socket;Ljava/net/SocketAddress;ILjava/lang/String;I)V", false);
                    return;
                }
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/net/URL".equals(owner) && "openConnection".equals(name)) {
                if ("()Ljava/net/URLConnection;".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "urlOpenConnection",
                            "(Ljava/net/URL;Ljava/lang/String;I)Ljava/net/URLConnection;", false);
                    return;
                }
                if ("(Ljava/net/Proxy;)Ljava/net/URLConnection;".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "urlOpenConnection",
                            "(Ljava/net/URL;Ljava/net/Proxy;Ljava/lang/String;I)Ljava/net/URLConnection;", false);
                    return;
                }
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/net/http/HttpClient".equals(owner) && "send".equals(name)
                    && "(Ljava/net/http/HttpRequest;Ljava/net/http/HttpResponse$BodyHandler;)Ljava/net/http/HttpResponse;".equals(descriptor)) {
                mv.visitInsn(Opcodes.SWAP);
                mv.visitInsn(Opcodes.DUP);
                pushFileLine();
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onHttpSend",
                        "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
                mv.visitInsn(Opcodes.SWAP);
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                return;
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/lang/ProcessBuilder".equals(owner)
                    && "start".equals(name) && "()Ljava/lang/Process;".equals(descriptor)) {
                pushFileLine();
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "processBuilderStart",
                        "(Ljava/lang/ProcessBuilder;Ljava/lang/String;I)Ljava/lang/Process;", false);
                return;
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/lang/Runtime".equals(owner) && "exec".equals(name)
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
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "runtimeExec", hookDesc, false);
                return;
            }

            super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                return;
            }

            // Object.wait / notify / notifyAll (final on java/lang/Object)
            if (opcode == Opcodes.INVOKEVIRTUAL) {
                if ("wait".equals(name)) {
                    if ("()V".equals(descriptor)) {
                        pushFileLine();
                        mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "objectWait", "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
                        return;
                    }
                    if ("(J)V".equals(descriptor)) {
                        pushFileLine();
                        mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "objectWait", "(Ljava/lang/Object;JLjava/lang/String;I)V", false);
                        return;
                    }
                    if ("(JI)V".equals(descriptor)) {
                        pushFileLine();
                        mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "objectWait", "(Ljava/lang/Object;JILjava/lang/String;I)V", false);
                        return;
                    }
                }
                if ("notify".equals(name) && "()V".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "objectNotify", "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
                    return;
                }
                if ("notifyAll".equals(name) && "()V".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "objectNotifyAll", "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
                    return;
                }
            }

            // ReentrantLock / Semaphore final query methods
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/util/concurrent/locks/ReentrantLock".equals(owner)) {
                if ("hasQueuedThreads".equals(name) && "()Z".equals(descriptor)) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "lockHasQueuedThreads", "(Ljava/util/concurrent/locks/ReentrantLock;)Z", false);
                    return;
                }
                if ("hasQueuedThread".equals(name) && "(Ljava/lang/Thread;)Z".equals(descriptor)) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "lockHasQueuedThread", "(Ljava/util/concurrent/locks/ReentrantLock;Ljava/lang/Thread;)Z", false);
                    return;
                }
                if ("getQueueLength".equals(name) && "()I".equals(descriptor)) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "lockGetQueueLength", "(Ljava/util/concurrent/locks/ReentrantLock;)I", false);
                    return;
                }
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/util/concurrent/Semaphore".equals(owner)) {
                if ("hasQueuedThreads".equals(name) && "()Z".equals(descriptor)) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "semaphoreHasQueuedThreads", "(Ljava/util/concurrent/Semaphore;)Z", false);
                    return;
                }
                if ("getQueueLength".equals(name) && "()I".equals(descriptor)) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "semaphoreGetQueueLength", "(Ljava/util/concurrent/Semaphore;)I", false);
                    return;
                }
            }

            // Thread.join (final on Thread, may be invoked on Thread or subclass)
            if (opcode == Opcodes.INVOKEVIRTUAL && "join".equals(name)
                    && ("()V".equals(descriptor) || "(J)V".equals(descriptor) || "(JI)V".equals(descriptor))
                    && fieldMetaCache.isThreadClass(loader, owner)) {
                pushFileLine();
                String hookDesc = "(" + "Ljava/lang/Thread;" + descriptor.substring(1, descriptor.indexOf(')')) + "Ljava/lang/String;I)V";
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadJoin", hookDesc, false);
                return;
            }

            // TimeUnit.sleep / timedJoin / timedWait
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/util/concurrent/TimeUnit".equals(owner)) {
                if ("sleep".equals(name) && "(J)V".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "timeUnitSleep", "(Ljava/util/concurrent/TimeUnit;JLjava/lang/String;I)V", false);
                    return;
                }
                if ("timedJoin".equals(name) && "(Ljava/lang/Thread;J)V".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "timeUnitTimedJoin", "(Ljava/util/concurrent/TimeUnit;Ljava/lang/Thread;JLjava/lang/String;I)V", false);
                    return;
                }
                if ("timedWait".equals(name) && "(Ljava/lang/Object;J)V".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "timeUnitTimedWait", "(Ljava/util/concurrent/TimeUnit;Ljava/lang/Object;JLjava/lang/String;I)V", false);
                    return;
                }
            }

            // Thread.sleep / Thread.yield
            if (opcode == Opcodes.INVOKESTATIC && "java/lang/Thread".equals(owner)) {
                if ("sleep".equals(name) && "(J)V".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadSleep", "(JLjava/lang/String;I)V", false);
                    return;
                }
                if ("sleep".equals(name) && "(JI)V".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadSleep", "(JILjava/lang/String;I)V", false);
                    return;
                }
                if ("yield".equals(name) && "()V".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadYield", "(Ljava/lang/String;I)V", false);
                    return;
                }
            }

            // LockSupport
            if (opcode == Opcodes.INVOKESTATIC && "java/util/concurrent/locks/LockSupport".equals(owner)) {
                if ("park".equals(name) && "()V".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "park", "(Ljava/lang/String;I)V", false);
                    return;
                }
                if ("park".equals(name) && "(Ljava/lang/Object;)V".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "park", "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
                    return;
                }
                if ("parkNanos".equals(name) && "(J)V".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "parkNanos", "(JLjava/lang/String;I)V", false);
                    return;
                }
                if ("parkNanos".equals(name) && "(Ljava/lang/Object;J)V".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "parkNanos", "(Ljava/lang/Object;JLjava/lang/String;I)V", false);
                    return;
                }
                if ("parkUntil".equals(name) && "(J)V".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "parkUntil", "(JLjava/lang/String;I)V", false);
                    return;
                }
                if ("parkUntil".equals(name) && "(Ljava/lang/Object;J)V".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "parkUntil", "(Ljava/lang/Object;JLjava/lang/String;I)V", false);
                    return;
                }
                if ("unpark".equals(name) && "(Ljava/lang/Thread;)V".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "unpark", "(Ljava/lang/Thread;Ljava/lang/String;I)V", false);
                    return;
                }
            }

            // Atomic* pre-access preemption hook
            if (opcode == Opcodes.INVOKEVIRTUAL && ATOMIC_OWNERS.contains(owner) && ATOMIC_METHODS.contains(name)) {
                mv.visitLdcInsn(owner);
                mv.visitLdcInsn(name);
                pushFileLine();
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onAtomicAccess", "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;I)V", false);
                // External-boundary auditing & deterministic fault injection (network + subprocess)
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/net/Socket".equals(owner) && "connect".equals(name)) {
                if ("(Ljava/net/SocketAddress;)V".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketConnect",
                            "(Ljava/net/Socket;Ljava/net/SocketAddress;Ljava/lang/String;I)V", false);
                    return;
                }
                if ("(Ljava/net/SocketAddress;I)V".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketConnect",
                            "(Ljava/net/Socket;Ljava/net/SocketAddress;ILjava/lang/String;I)V", false);
                    return;
                }
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/net/URL".equals(owner) && "openConnection".equals(name)) {
                if ("()Ljava/net/URLConnection;".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "urlOpenConnection",
                            "(Ljava/net/URL;Ljava/lang/String;I)Ljava/net/URLConnection;", false);
                    return;
                }
                if ("(Ljava/net/Proxy;)Ljava/net/URLConnection;".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "urlOpenConnection",
                            "(Ljava/net/URL;Ljava/net/Proxy;Ljava/lang/String;I)Ljava/net/URLConnection;", false);
                    return;
                }
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/net/http/HttpClient".equals(owner) && "send".equals(name)
                    && "(Ljava/net/http/HttpRequest;Ljava/net/http/HttpResponse$BodyHandler;)Ljava/net/http/HttpResponse;".equals(descriptor)) {
                mv.visitInsn(Opcodes.SWAP);
                mv.visitInsn(Opcodes.DUP);
                pushFileLine();
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onHttpSend",
                        "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
                mv.visitInsn(Opcodes.SWAP);
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                return;
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/lang/ProcessBuilder".equals(owner)
                    && "start".equals(name) && "()Ljava/lang/Process;".equals(descriptor)) {
                pushFileLine();
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "processBuilderStart",
                        "(Ljava/lang/ProcessBuilder;Ljava/lang/String;I)Ljava/lang/Process;", false);
                return;
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/lang/Runtime".equals(owner) && "exec".equals(name)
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
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "runtimeExec", hookDesc, false);
                return;
            }

            super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                return;
            }

            // Virtual clock & identityHashCode & Random
            if (opcode == Opcodes.INVOKESTATIC && "java/lang/System".equals(owner)) {
                if ("nanoTime".equals(name) && "()J".equals(descriptor)) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "nanoTime", "()J", false);
                    return;
                }
                if ("currentTimeMillis".equals(name) && "()J".equals(descriptor)) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "currentTimeMillis", "()J", false);
                    return;
                }
                if ("identityHashCode".equals(name) && "(Ljava/lang/Object;)I".equals(descriptor)) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "identityHashCode", "(Ljava/lang/Object;)I", false);
                    return;
                }
            }
            if (opcode == Opcodes.INVOKESTATIC && "java/lang/Math".equals(owner)
                    && "random".equals(name) && "()D".equals(descriptor)) {
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "mathRandom", "()D", false);
                return;
            }
            if (opcode == Opcodes.INVOKESTATIC && "java/util/Collections".equals(owner)
                    && "shuffle".equals(name) && "(Ljava/util/List;)V".equals(descriptor)) {
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "shuffle", "(Ljava/util/List;)V", false);
                return;
            }
            if (opcode == Opcodes.INVOKESTATIC && "java/util/concurrent/ThreadLocalRandom".equals(owner)
                    && "current".equals(name) && "()Ljava/util/concurrent/ThreadLocalRandom;".equals(descriptor)) {
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "threadLocalRandom", "()Ljava/util/concurrent/ThreadLocalRandom;", false);
                return;
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/util/concurrent/ThreadLocalRandom".equals(owner)) {
                if ("nextInt".equals(name) && ("()I".equals(descriptor) || "(I)I".equals(descriptor) || "(II)I".equals(descriptor))) {
                    String hookDesc = "(Ljava/util/concurrent/ThreadLocalRandom;" + descriptor.substring(1);
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "tlrNextInt", hookDesc, false);
                    return;
                }
                if ("nextLong".equals(name) && ("()J".equals(descriptor) || "(J)J".equals(descriptor))) {
                    String hookDesc = "(Ljava/util/concurrent/ThreadLocalRandom;" + descriptor.substring(1);
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "tlrNextLong", hookDesc, false);
                    return;
                }
                if ("nextDouble".equals(name) && "()D".equals(descriptor)) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "tlrNextDouble", "(Ljava/util/concurrent/ThreadLocalRandom;)D", false);
                    return;
                }
                if ("nextBoolean".equals(name) && "()Z".equals(descriptor)) {
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "tlrNextBoolean", "(Ljava/util/concurrent/ThreadLocalRandom;)Z", false);
                    return;
                }
            }

            // External-boundary auditing & deterministic fault injection (network + subprocess)
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/net/Socket".equals(owner) && "connect".equals(name)) {
                if ("(Ljava/net/SocketAddress;)V".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketConnect",
                            "(Ljava/net/Socket;Ljava/net/SocketAddress;Ljava/lang/String;I)V", false);
                    return;
                }
                if ("(Ljava/net/SocketAddress;I)V".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "socketConnect",
                            "(Ljava/net/Socket;Ljava/net/SocketAddress;ILjava/lang/String;I)V", false);
                    return;
                }
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/net/URL".equals(owner) && "openConnection".equals(name)) {
                if ("()Ljava/net/URLConnection;".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "urlOpenConnection",
                            "(Ljava/net/URL;Ljava/lang/String;I)Ljava/net/URLConnection;", false);
                    return;
                }
                if ("(Ljava/net/Proxy;)Ljava/net/URLConnection;".equals(descriptor)) {
                    pushFileLine();
                    mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "urlOpenConnection",
                            "(Ljava/net/URL;Ljava/net/Proxy;Ljava/lang/String;I)Ljava/net/URLConnection;", false);
                    return;
                }
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/net/http/HttpClient".equals(owner) && "send".equals(name)
                    && "(Ljava/net/http/HttpRequest;Ljava/net/http/HttpResponse$BodyHandler;)Ljava/net/http/HttpResponse;".equals(descriptor)) {
                mv.visitInsn(Opcodes.SWAP);
                mv.visitInsn(Opcodes.DUP);
                pushFileLine();
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "onHttpSend",
                        "(Ljava/lang/Object;Ljava/lang/String;I)V", false);
                mv.visitInsn(Opcodes.SWAP);
                super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
                return;
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/lang/ProcessBuilder".equals(owner)
                    && "start".equals(name) && "()Ljava/lang/Process;".equals(descriptor)) {
                pushFileLine();
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "processBuilderStart",
                        "(Ljava/lang/ProcessBuilder;Ljava/lang/String;I)Ljava/lang/Process;", false);
                return;
            }
            if (opcode == Opcodes.INVOKEVIRTUAL && "java/lang/Runtime".equals(owner) && "exec".equals(name)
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
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, HOOKS, "runtimeExec", hookDesc, false);
                return;
            }

            super.visitMethodInsn(opcode, owner, name, descriptor, isInterface);
        }

        private void pushSynchronizedTarget() {
            if (isStatic) {
                mv.visitLdcInsn(Type.getObjectType(className));
            } else {
                mv.visitVarInsn(Opcodes.ALOAD, 0);
            }
        }

        private void pushFileLine() {
            mv.visitLdcInsn(sourceFile);
            pushInt(currentLine);
        }

        private void pushInt(int val) {
            if (val >= -1 && val <= 5) {
                mv.visitInsn(Opcodes.ICONST_0 + val);
            } else if (val >= Byte.MIN_VALUE && val <= Byte.MAX_VALUE) {
                mv.visitIntInsn(Opcodes.BIPUSH, val);
            } else if (val >= Short.MIN_VALUE && val <= Short.MAX_VALUE) {
                mv.visitIntInsn(Opcodes.SIPUSH, val);
            } else {
                mv.visitLdcInsn(val);
            }
        }
    }
}
