package dev.rewind.agent;

import org.junit.jupiter.api.Test;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.tree.*;

import java.nio.charset.StandardCharsets;

import static org.junit.jupiter.api.Assertions.*;
import static org.objectweb.asm.Opcodes.*;

class Wave1ATransformerTest {
    private static final String NAME = "wave/Example";
    private final ClassLoader loader = new ClassLoader() {};

    private static ClassWriter type(int version, int access) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS);
        cw.visit(version, access | ACC_PUBLIC, NAME, null, "java/lang/Object", null);
        return cw;
    }

    private static MethodVisitor method(ClassWriter cw, int access, String name, String desc) {
        MethodVisitor m = cw.visitMethod(ACC_PUBLIC | access, name, desc, null, null);
        m.visitCode();
        return m;
    }

    private static void finish(MethodVisitor m) {
        m.visitInsn(RETURN);
        m.visitMaxs(0, 0);
        m.visitEnd();
    }

    private byte[] transform(ClassWriter cw, boolean stale) {
        String old = System.setProperty("rewind.staleReads", Boolean.toString(stale));
        String gran = System.setProperty("rewind.granularity", "full");
        try {
            byte[] result = new RewindClassTransformer().transform(loader, NAME, null, null, cw.toByteArray());
            assertNotNull(result);
            return result;
        } finally {
            restore("rewind.staleReads", old);
            restore("rewind.granularity", gran);
        }
    }

    private static void restore(String key, String value) {
        if (value == null) System.clearProperty(key);
        else System.setProperty(key, value);
    }

    private static MethodNode first(byte[] bytes) {
        ClassNode node = new ClassNode();
        new ClassReader(bytes).accept(node, 0);
        return node.methods.get(0);
    }

    private static int calls(MethodNode m, String name) {
        int count = 0;
        for (AbstractInsnNode i : m.instructions) {
            if (i instanceof MethodInsnNode && name.equals(((MethodInsnNode) i).name)) count++;
        }
        return count;
    }

    private static int opcodes(MethodNode m, int opcode) {
        int count = 0;
        for (AbstractInsnNode i : m.instructions) {
            if (i.getOpcode() == opcode) count++;
        }
        return count;
    }

    private static ClassWriter reads(int count) {
        ClassWriter cw = type(V1_8, 0);
        cw.visitField(ACC_STATIC, "x", "I", null, null).visitEnd();
        MethodVisitor m = method(cw, ACC_STATIC | ACC_SYNCHRONIZED, "read", "()V");
        for (int i = 0; i < count; i++) {
            m.visitFieldInsn(GETSTATIC, NAME, "x", "I");
            m.visitInsn(POP);
        }
        finish(m);
        return cw;
    }

    @Test void staleGate() {
        for (boolean stale : new boolean[]{false, true}) {
            byte[] bytes = transform(reads(1), stale);
            String pool = new String(bytes, StandardCharsets.ISO_8859_1);
            assertEquals(stale, pool.contains("STALE_READS_ACTIVE"));
            assertEquals(stale, pool.contains("maybeStaleRead"));
            assertEquals(1, calls(first(bytes), "onFieldAccess"));
        }
    }

    @Test void hugeMethodKeepsSynchronization() {
        MethodNode m = first(transform(reads(6000), false));
        assertEquals(0, m.access & ACC_SYNCHRONIZED);
        // F-JVMSEM-03: the enter hook is monitorEnterRef followed by a real MONITORENTER.
        assertEquals(1, calls(m, "monitorEnterRef"));
        assertEquals(1, opcodes(m, MONITORENTER));
        assertEquals(0, calls(m, "onFieldAccess"));
    }

    @Test void commonSuperUsesOriginalJdkType() {
        String base = "java/util/concurrent/locks/ReentrantLock";
        RewindTypeFilter.cacheTypeInfo(loader, NAME, base, new String[0], false);
        RewindClassTransformer.LoaderAwareClassWriter writer =
                new RewindClassTransformer.LoaderAwareClassWriter(0, loader);
        String rewritten = "dev/rewind/rt/RewindReentrantLock";
        assertEquals(base, writer.getCommonSuperClass(rewritten, NAME));
        assertEquals(base, writer.getCommonSuperClass(NAME, rewritten));
    }

    @Test void isolatedTypes() {
        ClassLoader other = new ClassLoader() {};
        RewindTypeFilter.cacheTypeInfo(loader, NAME, "wave/A", new String[0], false);
        RewindTypeFilter.cacheTypeInfo(other, NAME, "wave/B", new String[0], false);
        assertEquals("wave/A", RewindTypeFilter.readTypeInfo(loader, NAME).superName);
        assertEquals("wave/B", RewindTypeFilter.readTypeInfo(other, NAME).superName);
    }

    @Test void releaseOutsideHandler() {
        byte[] bytes = transform(reads(1), false);
        MethodNode m = first(bytes);
        assertEquals(2, calls(m, "monitorExit"));
        // F-JVMSEM-03: javac's shape. Both releases (virtual hook + real MONITOREXIT) sit inside a catch-all range so
        // HotSpot sees balanced monitors; the handler covers itself. A throwing virtual release cannot loop: the
        // scheduler releases before it can throw and a second monitorExit on a released monitor returns quietly
        // (MonitorRealOwnershipAgentTest.abortInsideNestedSynchronizedUnwindsAndReleasesEverything).
        assertEquals(2, opcodes(m, MONITOREXIT));
        boolean selfCovering = false;
        for (TryCatchBlockNode b : m.tryCatchBlocks) {
            selfCovering |= b.type == null && b.start == b.handler;
        }
        assertTrue(selfCovering, "catch-all handler must cover its own release");
        new ClassLoader(loader) {
            Class<?> verify() { return defineClass(null, bytes, 0, bytes.length); }
        }.verify().getDeclaredMethods();
    }

    @Test void legacySubroutine() {
        ClassWriter cw = type(V1_6, 0);
        MethodVisitor m = method(cw, ACC_STATIC, "run", "()V");
        org.objectweb.asm.Label sub = new org.objectweb.asm.Label();
        m.visitJumpInsn(JSR, sub);
        m.visitInsn(RETURN);
        m.visitLabel(sub);
        m.visitVarInsn(ASTORE, 0);
        m.visitVarInsn(RET, 0);
        m.visitMaxs(0, 0);
        m.visitEnd();
        for (AbstractInsnNode i : first(transform(cw, false)).instructions) {
            assertNotEquals(JSR, i.getOpcode());
            assertNotEquals(RET, i.getOpcode());
        }
    }

    @Test void constructorAndInterfaceFields() {
        ClassWriter cw = type(V1_8, 0);
        cw.visitField(0, "x", "I", null, null).visitEnd();
        MethodVisitor m = method(cw, 0, "<init>", "()V");
        for (int n = 0; n < 2; n++) {
            m.visitVarInsn(ALOAD, 0);
            m.visitInsn(ICONST_1);
            m.visitFieldInsn(PUTFIELD, NAME, "x", "I");
            if (n == 0) {
                m.visitVarInsn(ALOAD, 0);
                m.visitMethodInsn(INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
            }
        }
        finish(m);
        assertEquals(1, calls(first(transform(cw, false)), "onFieldAccess"));
        cw = type(V1_8, ACC_INTERFACE | ACC_ABSTRACT);
        m = method(cw, 0, "read", "()V");
        m.visitFieldInsn(GETSTATIC, "wave/Other", "x", "I");
        m.visitInsn(POP);
        finish(m);
        assertEquals(1, calls(first(transform(cw, false)), "onFieldAccess"));
    }

    @Test void shadowedFieldsAndSingleton() {
        FieldMetaCache cache = new FieldMetaCache();
        ClassWriter base = type(V1_8, 0);
        base.visitField(ACC_FINAL, "a", "I", null, null).visitEnd();
        base.visitField(ACC_VOLATILE, "b", "I", null, null).visitEnd();
        cache.registerClassFromBytes(loader, NAME, base.toByteArray());
        ClassWriter child = new ClassWriter(0);
        child.visit(V1_8, ACC_PUBLIC, "wave/Child", null, NAME, null);
        child.visitField(0, "a", "I", null, null).visitEnd();
        child.visitField(0, "b", "I", null, null).visitEnd();
        child.visitField(ACC_STATIC | ACC_FINAL, "list", "Ljava/util/List;", null, null).visitEnd();
        assertTrue(cache.registerClassFromBytes(loader, "wave/Child", child.toByteArray()).hasMutableStaticFields());
        assertFalse(cache.shouldSkipField(loader, "wave/Child", "a"));
        assertFalse(cache.isVolatileField(loader, "wave/Child", "b"));
    }

    @Test void varHandleOrdering() {
        for (String name : new String[]{"getVolatile", "getOpaque", "setRelease", "setOpaque"}) {
            boolean get = name.startsWith("get");
            ClassWriter cw = type(V1_8, 0);
            MethodVisitor m = method(cw, ACC_STATIC, "access", "(Ljava/lang/invoke/VarHandle;Ljava/lang/Object;)V");
            m.visitVarInsn(ALOAD, 0);
            m.visitVarInsn(ALOAD, 1);
            if (!get) m.visitInsn(ICONST_0);
            m.visitMethodInsn(INVOKEVIRTUAL, "java/lang/invoke/VarHandle", name,
                    get ? "(Ljava/lang/Object;)I" : "(Ljava/lang/Object;I)V", false);
            if (get) m.visitInsn(POP);
            finish(m);
            String hook = get ? "varHandleMaybeStaleInt" : "varHandleRecordWrite";
            MethodNode result = first(transform(cw, true));
            assertEquals(1, calls(result, hook), name);
            for (AbstractInsnNode i : result.instructions) {
                if (i instanceof MethodInsnNode && hook.equals(((MethodInsnNode) i).name)) {
                    assertEquals(name.endsWith("Opaque") ? ICONST_0 : ICONST_1,
                            i.getPrevious().getPrevious().getPrevious().getOpcode(), name);
                }
            }
        }
    }

    @Test void namedModuleIsUpdatedOnce() {
        java.util.concurrent.atomic.AtomicInteger updates = new java.util.concurrent.atomic.AtomicInteger();
        Class<java.lang.instrument.Instrumentation> api = java.lang.instrument.Instrumentation.class;
        Module source = String.class.getModule();
        Module runtime = dev.rewind.rt.RewindHooks.class.getModule();
        org.junit.jupiter.api.Assumptions.assumeFalse(source.canRead(runtime));
        java.lang.instrument.Instrumentation inst = api.cast(java.lang.reflect.Proxy.newProxyInstance(
                loader, new Class<?>[]{api}, (proxy, method, args) -> {
                    if ("isModifiableModule".equals(method.getName())) return true;
                    assertEquals("redefineModule", method.getName());
                    assertSame(source, args[0]);
                    assertEquals(java.util.Collections.singleton(runtime), args[1]);
                    updates.incrementAndGet();
                    return null;
                }));
        assertTrue(RewindJava9ModuleSupport.ensureModuleReadsRewind(inst, source));
        assertTrue(RewindJava9ModuleSupport.ensureModuleReadsRewind(inst, source));
        assertEquals(1, updates.get());
    }

    @Test void atomicSubclassAndVarHandleUpdatesVerify() {
        String atomic = "java/util/concurrent/atomic/AtomicLong";
        RewindTypeFilter.cacheTypeInfo(loader, "wave/Counter", atomic, new String[0], false);
        ClassWriter cw = type(V1_8, 0);
        MethodVisitor m = method(cw, ACC_STATIC, "run", "(Lwave/Counter;Ljava/lang/invoke/VarHandle;)V");
        for (int slot = 0; slot < 2; slot++) {
            m.visitVarInsn(ALOAD, slot);
            m.visitInsn(LCONST_0);
            m.visitInsn(LCONST_1);
            m.visitMethodInsn(INVOKEVIRTUAL, slot == 0 ? "wave/Counter" : "java/lang/invoke/VarHandle",
                    "compareAndExchange", "(JJ)J", false);
            m.visitInsn(POP2);
        }
        finish(m);
        byte[] bytes = transform(cw, true);
        MethodNode result = first(bytes);
        assertEquals(1, calls(result, "onAtomicAfter"));
        assertEquals(1, calls(result, "varHandleRecordWrite"));
        new ClassLoader(loader) {
            void verify() {
                ClassWriter counter = new ClassWriter(0);
                counter.visit(V1_8, ACC_PUBLIC, "wave/Counter", null, atomic, null);
                byte[] definition = counter.toByteArray();
                defineClass(null, definition, 0, definition.length);
                defineClass(null, bytes, 0, bytes.length).getDeclaredMethods();
            }
        }.verify();
    }

    @Test void parkMethodReferenceLinksWithOriginalArity() throws Exception {
        ClassWriter cw = type(V1_8, 0);
        MethodVisitor m = method(cw, ACC_STATIC, "factory", "()Ljava/lang/Runnable;");
        org.objectweb.asm.Handle factory = new org.objectweb.asm.Handle(H_INVOKESTATIC,
                "java/lang/invoke/LambdaMetafactory", "metafactory",
                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;"
                        + "Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;"
                        + "Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/CallSite;", false);
        org.objectweb.asm.Type signature = org.objectweb.asm.Type.getMethodType("()V");
        m.visitInvokeDynamicInsn("run", "()Ljava/lang/Runnable;", factory, signature,
                new org.objectweb.asm.Handle(H_INVOKESTATIC, "java/util/concurrent/locks/LockSupport",
                        "park", "()V", false), signature);
        m.visitInsn(ARETURN);
        m.visitMaxs(0, 0);
        m.visitEnd();
        byte[] bytes = transform(cw, false);
        Class<?> type = new ClassLoader(loader) {
            Class<?> define() { return defineClass(null, bytes, 0, bytes.length); }
        }.define();
        assertTrue(type.getMethod("factory").invoke(null) instanceof Runnable);
        ClassNode node = new ClassNode();
        new ClassReader(bytes).accept(node, 0);
        assertTrue(node.methods.stream().anyMatch(method ->
                method.name.startsWith("$rewind$park$") && calls(method, "park") == 1));
    }
}
