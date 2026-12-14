package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.FieldMetaCache;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindInstrumentationCoverage;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindStaticUndoLog;
import dev.rewind.rt.RewindThread;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Handle;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.Type;
import org.objectweb.asm.tree.AbstractInsnNode;
import org.objectweb.asm.tree.ClassNode;
import org.objectweb.asm.tree.InvokeDynamicInsnNode;
import org.objectweb.asm.tree.MethodInsnNode;
import org.objectweb.asm.tree.MethodNode;

import javax.tools.JavaCompiler;
import javax.tools.JavaFileObject;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.OutputStreamWriter;
import java.lang.invoke.LambdaMetafactory;
import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import java.lang.invoke.VarHandle;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.nio.ByteOrder;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicIntegerArray;
import java.util.concurrent.atomic.AtomicIntegerFieldUpdater;
import java.util.function.BiConsumer;
import java.util.function.BiPredicate;
import java.util.function.Consumer;
import java.util.function.IntBinaryOperator;
import java.util.function.IntConsumer;
import java.util.function.IntSupplier;
import java.util.function.ObjIntConsumer;
import java.util.function.ToIntFunction;

import static org.junit.jupiter.api.Assertions.*;
import static org.objectweb.asm.Opcodes.*;

@Timeout(60)
public class WaveRJvmFixesTest {

    private static final String[] PROPS = {
            "rewind.bytecodeCacheDir", "rewind.bytecodeCache", "rewind.jarCacheDir",
            "rewind.granularity", "rewind.staleReads", "rewind.lineSteps", "rewind.staticUndoLog",
            "rewind.classSummaryFile", "rewind.targetBciSet", "rewind.teardownJoinMs"
    };

    private final Map<String, String> savedProps = new HashMap<>();

    private static final class MapClassLoader extends ClassLoader {
        private final Map<String, byte[]> classes;

        MapClassLoader(ClassLoader parent, Map<String, byte[]> classes) {
            super(parent);
            this.classes = classes;
        }

        @Override
        protected Class<?> findClass(String name) throws ClassNotFoundException {
            byte[] bytes = classes.get(name.replace('.', '/'));
            if (bytes != null) {
                return defineClass(name, bytes, 0, bytes.length);
            }
            throw new ClassNotFoundException(name);
        }
    }

    @FunctionalInterface
    private interface SessionBody {
        void run(RewindScheduler sched) throws Throwable;
    }

    @FunctionalInterface
    private interface ThrowingRunnable {
        void run() throws Throwable;
    }

    private static RewindThread spawn(ThrowingRunnable body) {
        RewindThread t = new RewindThread(() -> {
            try {
                body.run();
            } catch (RuntimeException | Error e) {
                throw e;
            } catch (Throwable t1) {
                throw new RuntimeException(t1);
            }
        });
        t.start();
        return t;
    }

    @BeforeEach
    void saveState() {
        for (String p : PROPS) {
            savedProps.put(p, System.getProperty(p));
            System.clearProperty(p);
        }
        Thread.interrupted();
        resetState();
    }

    @AfterEach
    void restoreState() {
        Thread.interrupted();
        for (String p : PROPS) {
            restoreProp(p, savedProps.get(p));
        }
        resetState();
    }

    private static void resetState() {
        RewindStaticUndoLog.resetForTest();
        RewindHooks.resetInvalidatedFieldsForTest();
        RewindInstrumentationCoverage.resetForTest();
        ClassSummaryIndex.resetCacheForTest();
        BytecodeCache.resetForTests();
        try {
            Method resetVh = Class.forName("dev.rewind.rt.RewindVarHandles")
                    .getDeclaredMethod("resetForTest");
            resetVh.setAccessible(true);
            resetVh.invoke(null);
        } catch (Exception e) {
            throw new AssertionError(e);
        }
    }

    private static void restoreProp(String key, String prev) {
        if (prev == null) {
            System.clearProperty(key);
        } else {
            System.setProperty(key, prev);
        }
    }

    private static byte[] transform(
            ClassLoader loader,
            String internalName,
            byte[] raw,
            String granularity,
            boolean staleReads,
            boolean staticUndo
    ) {
        String oldGran = System.setProperty("rewind.granularity", granularity);
        String oldStale = System.setProperty("rewind.staleReads", Boolean.toString(staleReads));
        String oldUndo = System.setProperty("rewind.staticUndoLog", Boolean.toString(staticUndo));
        String oldCache = System.setProperty("rewind.bytecodeCache", "false");
        try {
            byte[] out = new RewindClassTransformer(Collections.emptySet(), "", "")
                    .transform(loader, internalName, null, null, raw);
            return out != null ? out : raw;
        } finally {
            restoreProp("rewind.granularity", oldGran);
            restoreProp("rewind.staleReads", oldStale);
            restoreProp("rewind.staticUndoLog", oldUndo);
            restoreProp("rewind.bytecodeCache", oldCache);
        }
    }

    private static Map<String, byte[]> compileSources(Path outDir, Map<String, String> sources) throws IOException {
        Files.createDirectories(outDir);
        List<Path> files = new ArrayList<>();
        for (Map.Entry<String, String> e : sources.entrySet()) {
            Path p = outDir.resolve(e.getKey());
            Files.createDirectories(p.getParent());
            Files.writeString(p, e.getValue(), StandardCharsets.UTF_8);
            files.add(p);
        }
        JavaCompiler compiler = ToolProvider.getSystemJavaCompiler();
        assertNotNull(compiler, "System JavaCompiler must be available");
        try (StandardJavaFileManager fm = compiler.getStandardFileManager(null, null, StandardCharsets.UTF_8)) {
            Iterable<? extends JavaFileObject> units = fm.getJavaFileObjectsFromFiles(
                    files.stream().map(Path::toFile).toList());
            ByteArrayOutputStream errBuf = new ByteArrayOutputStream();
            Boolean ok = compiler.getTask(
                    new OutputStreamWriter(errBuf, StandardCharsets.UTF_8),
                    fm, null, List.of("-d", outDir.toString()), null, units).call();
            assertTrue(Boolean.TRUE.equals(ok), "Compilation failed:\n" + errBuf.toString(StandardCharsets.UTF_8));
        }
        Map<String, byte[]> compiled = new HashMap<>();
        try (var stream = Files.walk(outDir)) {
            for (Path p : stream.filter(Files::isRegularFile).toList()) {
                String rel = outDir.relativize(p).toString().replace('\\', '/');
                if (rel.endsWith(".class")) {
                    compiled.put(rel.substring(0, rel.length() - ".class".length()), Files.readAllBytes(p));
                }
            }
        }
        return compiled;
    }

    private static RewindScheduler.SessionConfig baseConfig(Path runDir, long seed) {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.maxSteps = 100_000L;
        return cfg;
    }

    private static RewindScheduler.SessionResult runSession(
            RewindScheduler.SessionConfig cfg,
            SessionBody body
    ) throws Throwable {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run(sched);
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static List<CanonicalEvent> eventsWithOp(Path runDir, String op) throws IOException {
        List<CanonicalEvent> out = new ArrayList<>();
        for (CanonicalEvent ev : EventLog.readAll(runDir.resolve("events.jsonl"))) {
            if (op.equals(ev.op)) {
                out.add(ev);
            }
        }
        return out;
    }

    private static MethodNode findMethod(ClassNode node, String name) {
        for (MethodNode m : node.methods) {
            if (name.equals(m.name)) {
                return m;
            }
        }
        return null;
    }

    private static int countMethodCalls(MethodNode m, String owner, String name) {
        int count = 0;
        for (AbstractInsnNode insn : m.instructions) {
            if (insn instanceof MethodInsnNode) {
                MethodInsnNode mi = (MethodInsnNode) insn;
                if (owner.equals(mi.owner) && name.equals(mi.name)) {
                    count++;
                }
            }
        }
        return count;
    }

    // -------------------------------------------------------------------------
    // 1. R-JVM-01: Mutable synthetic static fields must not bypass static undo
    // -------------------------------------------------------------------------

    @Test
    void mutableSyntheticStaticFieldsAreRolledBackOrRetireSharedLoader() throws Exception {
        String name = "waver/MutableSyntheticStaticTarget";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        cw.visit(V1_8, ACC_PUBLIC, name, null, "java/lang/Object", null);
        // Arbitrary mutable synthetic static fields (non-final!)
        cw.visitField(ACC_PUBLIC | ACC_STATIC | ACC_SYNTHETIC, "synthCounter", "I", null, null).visitEnd();
        cw.visitField(ACC_PUBLIC | ACC_STATIC | ACC_SYNTHETIC, "synthLabel", "Ljava/lang/String;", null, null).visitEnd();
        cw.visitField(ACC_PRIVATE | ACC_STATIC | ACC_VOLATILE | ACC_SYNTHETIC, "synthVol", "I", null, null).visitEnd();
        // Verified exempt immutable synthetic static fields
        cw.visitField(ACC_STATIC | ACC_FINAL | ACC_SYNTHETIC, "$assertionsDisabled", "Z", null, null).visitEnd();
        cw.visitField(ACC_STATIC | ACC_FINAL | ACC_SYNTHETIC, "$SwitchMap$Valid", "[I", null, null).visitEnd();
        cw.visitField(ACC_PRIVATE | ACC_STATIC | ACC_TRANSIENT | ACC_SYNTHETIC, "$jacocoData", "[Z", null, null).visitEnd();

        MethodVisitor clinit = cw.visitMethod(ACC_STATIC, "<clinit>", "()V", null, null);
        clinit.visitCode();
        clinit.visitIntInsn(BIPUSH, 7);
        clinit.visitFieldInsn(PUTSTATIC, name, "synthCounter", "I");
        clinit.visitLdcInsn("init");
        clinit.visitFieldInsn(PUTSTATIC, name, "synthLabel", "Ljava/lang/String;");
        clinit.visitIntInsn(BIPUSH, 3);
        clinit.visitFieldInsn(PUTSTATIC, name, "synthVol", "I");
        clinit.visitInsn(ICONST_1);
        clinit.visitFieldInsn(PUTSTATIC, name, "$assertionsDisabled", "Z");
        clinit.visitInsn(ICONST_1);
        clinit.visitIntInsn(NEWARRAY, T_INT);
        clinit.visitFieldInsn(PUTSTATIC, name, "$SwitchMap$Valid", "[I");
        clinit.visitInsn(ICONST_1);
        clinit.visitIntInsn(NEWARRAY, T_BOOLEAN);
        clinit.visitFieldInsn(PUTSTATIC, name, "$jacocoData", "[Z");
        clinit.visitInsn(RETURN);
        clinit.visitMaxs(0, 0);
        clinit.visitEnd();

        MethodVisitor mutate = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "mutate", "()V", null, null);
        mutate.visitCode();
        mutate.visitIntInsn(BIPUSH, 99);
        mutate.visitFieldInsn(PUTSTATIC, name, "synthCounter", "I");
        mutate.visitLdcInsn("dirty");
        mutate.visitFieldInsn(PUTSTATIC, name, "synthLabel", "Ljava/lang/String;");
        mutate.visitIntInsn(BIPUSH, 44);
        mutate.visitFieldInsn(PUTSTATIC, name, "synthVol", "I");
        mutate.visitInsn(RETURN);
        mutate.visitMaxs(0, 0);
        mutate.visitEnd();
        cw.visitEnd();

        byte[] raw = cw.toByteArray();
        FieldMetaCache cache = new FieldMetaCache();
        FieldMetaCache.ClassFieldInfo info = cache.registerClassFromBytes(getClass().getClassLoader(), name, raw);
        assertTrue(info.hasMutableStaticFields(),
                "Arbitrary ACC_SYNTHETIC mutable static fields must mark hasMutableStaticFields");
        assertFalse(cache.shouldSkipField(getClass().getClassLoader(), name, "synthCounter", "I"));
        assertFalse(cache.shouldSkipField(getClass().getClassLoader(), name, "synthLabel", "Ljava/lang/String;"));
        assertFalse(cache.shouldSkipField(getClass().getClassLoader(), name, "synthVol", "I"));
        assertTrue(cache.isVolatileField(getClass().getClassLoader(), name, "synthVol", "I"));
        assertFalse(cache.shouldSkipStaticUndoField(getClass().getClassLoader(), name, "synthCounter", "I"));
        assertFalse(cache.shouldSkipStaticUndoField(getClass().getClassLoader(), name, "synthLabel", "Ljava/lang/String;"));
        assertFalse(cache.shouldSkipStaticUndoField(getClass().getClassLoader(), name, "synthVol", "I"));

        assertTrue(cache.shouldSkipStaticUndoField(getClass().getClassLoader(), name, "$assertionsDisabled", "Z"));
        assertTrue(cache.shouldSkipStaticUndoField(getClass().getClassLoader(), name, "$SwitchMap$Valid", "[I"));
        assertTrue(cache.shouldSkipStaticUndoField(getClass().getClassLoader(), name, "$jacocoData", "[Z"));

        byte[] transformed = transform(getClass().getClassLoader(), name, raw, "field", false, true);
        ClassNode cn = new ClassNode();
        new ClassReader(transformed).accept(cn, 0);
        MethodNode mutateMethod = findMethod(cn, "mutate");
        assertNotNull(mutateMethod);
        assertEquals(3, countMethodCalls(mutateMethod, "dev/rewind/rt/RewindStaticUndoLog", "onBeforePutStatic"),
                "All 3 mutable synthetic static PUTSTATIC writes must emit static undo barriers");

        MapClassLoader cl = new MapClassLoader(
                getClass().getClassLoader(), Collections.singletonMap(name, transformed));
        Class<?> cls = Class.forName(name.replace('/', '.'), true, cl);

        RewindStaticUndoLog.beginEpoch();
        cls.getMethod("mutate").invoke(null);
        assertEquals(99, cls.getField("synthCounter").getInt(null));
        assertEquals("dirty", cls.getField("synthLabel").get(null));
        assertTrue(RewindStaticUndoLog.rollbackEpoch(), "retireReason=" + RewindStaticUndoLog.getRetireReason());
        assertEquals(7, cls.getField("synthCounter").getInt(null),
                "Synthetic static int must be restored by rollbackEpoch");
        assertEquals("init", cls.getField("synthLabel").get(null),
                "Synthetic static String must be restored by rollbackEpoch");
        Field volField = cls.getDeclaredField("synthVol");
        volField.setAccessible(true);
        assertEquals(3, volField.getInt(null),
                "Synthetic volatile static int must be restored by rollbackEpoch");
    }

    @Test
    void nonExemptMutableSyntheticReferenceOrNonFinalArraysRetireLoader() {
        // Non-final $SwitchMap$ with ACC_SYNTHETIC must NOT be exempted
        RewindStaticUndoLog.resetForTest();
        RewindStaticUndoLog.classifyStaticField(
                "waver/NonFinalSwitchMap", "$SwitchMap$Fake", "[I", ACC_STATIC | ACC_SYNTHETIC, false);
        assertTrue(RewindStaticUndoLog.hasUnsafeClass(),
                "Non-final ACC_SYNTHETIC $SwitchMap$ must retire shared loader");
        RewindStaticUndoLog.beginEpoch();
        assertFalse(RewindStaticUndoLog.rollbackEpoch());

        // Non-enum $VALUES with ACC_SYNTHETIC must NOT be exempted
        RewindStaticUndoLog.resetForTest();
        RewindStaticUndoLog.classifyStaticField(
                "waver/NonEnumValues", "$VALUES", "[Lwaver/NonEnumValues;",
                ACC_PRIVATE | ACC_STATIC | ACC_FINAL | ACC_SYNTHETIC, false);
        assertTrue(RewindStaticUndoLog.hasUnsafeClass(),
                "Non-enum ACC_SYNTHETIC $VALUES must retire shared loader");

        // Enum $VALUES without ACC_FINAL must NOT be exempted
        RewindStaticUndoLog.resetForTest();
        RewindStaticUndoLog.classifyStaticField(
                "waver/NonFinalEnumValues", "$VALUES", "[Lwaver/NonFinalEnumValues;",
                ACC_PRIVATE | ACC_STATIC | ACC_SYNTHETIC, true);
        assertTrue(RewindStaticUndoLog.hasUnsafeClass(),
                "Non-final enum ACC_SYNTHETIC $VALUES must retire shared loader");

        // Arbitrary ACC_SYNTHETIC mutable Object reference must NOT be exempted
        RewindStaticUndoLog.resetForTest();
        RewindStaticUndoLog.classifyStaticField(
                "waver/SynthRef", "cache", "Ljava/lang/Object;", ACC_STATIC | ACC_SYNTHETIC, false);
        assertTrue(RewindStaticUndoLog.hasUnsafeClass(),
                "Mutable synthetic static Object must retire shared loader");

        // Non-final $SwitchMap$ with PUTSTATIC in bytecode still emits undo barrier & retires
        RewindStaticUndoLog.resetForTest();
        String mutSwitchName = "waver/MutSynthArrayClass";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        cw.visit(V1_8, ACC_PUBLIC, mutSwitchName, null, "java/lang/Object", null);
        cw.visitField(ACC_STATIC | ACC_SYNTHETIC, "$SwitchMap$Mut", "[I", null, null).visitEnd();
        MethodVisitor setIt = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "replace", "([I)V", null, null);
        setIt.visitCode();
        setIt.visitVarInsn(ALOAD, 0);
        setIt.visitFieldInsn(PUTSTATIC, mutSwitchName, "$SwitchMap$Mut", "[I");
        setIt.visitInsn(RETURN);
        setIt.visitMaxs(0, 0);
        setIt.visitEnd();
        cw.visitEnd();

        byte[] raw = cw.toByteArray();
        FieldMetaCache cache = new FieldMetaCache();
        FieldMetaCache.ClassFieldInfo meta = cache.registerClassFromBytes(
                getClass().getClassLoader(), mutSwitchName, raw);
        assertTrue(meta.hasMutableStaticFields());
        assertFalse(cache.shouldSkipStaticUndoField(
                getClass().getClassLoader(), mutSwitchName, "$SwitchMap$Mut", "[I"));

        byte[] transformed = transform(getClass().getClassLoader(), mutSwitchName, raw, "field", false, true);
        ClassNode cn = new ClassNode();
        new ClassReader(transformed).accept(cn, 0);
        assertEquals(1, countMethodCalls(
                findMethod(cn, "replace"), "dev/rewind/rt/RewindStaticUndoLog", "onBeforePutStatic"));
        assertTrue(RewindStaticUndoLog.hasUnsafeClass());
        RewindStaticUndoLog.beginEpoch();
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
    }

    // -------------------------------------------------------------------------
    // 2. R-JVM-02: Atomic method references via LambdaMetafactory establish HB
    // -------------------------------------------------------------------------

    @Test
    void atomicMethodReferencesViaLambdaMetafactoryEstablishHappensBeforeAndWeakCas(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("classes-rjvm02");
        String src = ""
                + "package waver;\n"
                + "import java.util.concurrent.atomic.AtomicInteger;\n"
                + "import java.util.concurrent.atomic.AtomicIntegerArray;\n"
                + "import java.util.concurrent.atomic.AtomicIntegerFieldUpdater;\n"
                + "import java.util.function.BiConsumer;\n"
                + "import java.util.function.BiPredicate;\n"
                + "import java.util.function.IntBinaryOperator;\n"
                + "import java.util.function.IntConsumer;\n"
                + "import java.util.function.IntSupplier;\n"
                + "import java.util.function.ObjIntConsumer;\n"
                + "import java.util.function.ToIntFunction;\n"
                + "public class AtomicMethodRefTarget {\n"
                + "    public volatile int updatedField = 0;\n"
                + "    public static final AtomicIntegerFieldUpdater<AtomicMethodRefTarget> UPDATER =\n"
                + "            AtomicIntegerFieldUpdater.newUpdater(AtomicMethodRefTarget.class, \"updatedField\");\n"
                + "    public int plainData = 0;\n"
                + "    public void writePlain(int v) { this.plainData = v; }\n"
                + "    public int readPlain() { return this.plainData; }\n"
                + "    public final AtomicInteger value = new AtomicInteger(0);\n"
                + "    public final AtomicIntegerArray array = new AtomicIntegerArray(2);\n"
                + "    public final IntConsumer boundSetter = value::set;\n"
                + "    public final IntSupplier boundGetter = value::get;\n"
                + "    public final ObjIntConsumer<AtomicInteger> unboundSetter = AtomicInteger::set;\n"
                + "    public final ToIntFunction<AtomicInteger> unboundGetter = AtomicInteger::get;\n"
                + "    public final IntBinaryOperator boundCae = value::compareAndExchange;\n"
                + "    public final BiPredicate<Integer, Integer> boundCas = value::compareAndSet;\n"
                + "    public final BiPredicate<Integer, Integer> boundWeakPlain = value::weakCompareAndSetPlain;\n"
                + "    public final BiPredicate<Integer, Integer> boundWeakVolatile = value::weakCompareAndSetVolatile;\n"
                + "    public final Runnable boundIncDiscard = value::incrementAndGet;\n"
                + "    public final BiConsumer<Integer, Integer> arraySetter = array::set;\n"
                + "    public final IntBinaryOperator arrayAdd = array::getAndAdd;\n"
                + "    public final BiConsumer<AtomicMethodRefTarget, Integer> updaterSetter = UPDATER::set;\n"
                + "    public final ToIntFunction<AtomicMethodRefTarget> updaterGetter = UPDATER::get;\n"
                + "}\n";
        Map<String, byte[]> compiled = compileSources(classesDir, Map.of("waver/AtomicMethodRefTarget.java", src));
        String internalName = "waver/AtomicMethodRefTarget";
        byte[] raw = compiled.get(internalName);
        assertNotNull(raw);

        byte[] transformed = transform(getClass().getClassLoader(), internalName, raw, "field", false, false);
        ClassNode cn = new ClassNode();
        new ClassReader(transformed).accept(cn, 0);
        int atomicBridges = 0;
        for (MethodNode mn : cn.methods) {
            if (mn.name.startsWith("$rewind$atomic_")) {
                atomicBridges++;
                assertTrue(countMethodCalls(mn, "dev/rewind/rt/RewindHooks", "onAtomicAfter") >= 1,
                        "Atomic bridge " + mn.name + " must call onAtomicAfter");
            }
        }
        assertEquals(13, atomicBridges, "All 13 atomic method references must generate instrumented bridges");

        MapClassLoader cl = new MapClassLoader(getClass().getClassLoader(), Collections.singletonMap(internalName, transformed));
        Class<?> cls = cl.loadClass(internalName.replace('/', '.'));

        // A) Bound value::set -> bound value::get synchronizes plainData (NO race)
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("rjvm02-bound-set-get"), 11L);
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                Method writePlain = cls.getMethod("writePlain", int.class);
                Method readPlain = cls.getMethod("readPlain");
                IntConsumer setter = (IntConsumer) cls.getField("boundSetter").get(inst);
                IntSupplier getter = (IntSupplier) cls.getField("boundGetter").get(inst);
                RewindThread writer = spawn(() -> {
                    writePlain.invoke(inst, 42);
                    setter.accept(1);
                });
                RewindHooks.threadSleep(50L, "AtomicMethodRef.java", 10);
                assertEquals(1, getter.getAsInt());
                assertEquals(42, readPlain.invoke(inst));
                RewindHooks.threadJoin(writer, "AtomicMethodRef.java", 11);
            });
            assertEquals("pass", res.status);
            assertTrue(eventsWithOp(cfg.runDir, "diag.data_race").isEmpty(),
                    "Bound value::set / value::get must establish happens-before");
        }

        // B) Unbound AtomicInteger::set -> AtomicInteger::get synchronizes plainData (NO race)
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("rjvm02-unbound-set-get"), 12L);
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                Method writePlain = cls.getMethod("writePlain", int.class);
                Method readPlain = cls.getMethod("readPlain");
                AtomicInteger val = (AtomicInteger) cls.getField("value").get(inst);
                @SuppressWarnings("unchecked")
                ObjIntConsumer<AtomicInteger> setter =
                        (ObjIntConsumer<AtomicInteger>) cls.getField("unboundSetter").get(inst);
                @SuppressWarnings("unchecked")
                ToIntFunction<AtomicInteger> getter =
                        (ToIntFunction<AtomicInteger>) cls.getField("unboundGetter").get(inst);
                RewindThread writer = spawn(() -> {
                    writePlain.invoke(inst, 77);
                    setter.accept(val, 2);
                });
                RewindHooks.threadSleep(50L, "AtomicMethodRef.java", 20);
                assertEquals(2, getter.applyAsInt(val));
                assertEquals(77, readPlain.invoke(inst));
                RewindHooks.threadJoin(writer, "AtomicMethodRef.java", 21);
            });
            assertEquals("pass", res.status);
            assertTrue(eventsWithOp(cfg.runDir, "diag.data_race").isEmpty(),
                    "Unbound AtomicInteger::set / AtomicInteger::get must establish happens-before");
        }

        // C) compareAndExchange method reference: releases ONLY on witness == expected
        {
            RewindScheduler.SessionConfig cfgFail = baseConfig(dir.resolve("rjvm02-cae-fail"), 13L);
            cfgFail.detectRaces = true;
            runSession(cfgFail, sched -> {
                Object inst = cls.getConstructor().newInstance();
                Method writePlain = cls.getMethod("writePlain", int.class);
                Method readPlain = cls.getMethod("readPlain");
                IntBinaryOperator cae = (IntBinaryOperator) cls.getField("boundCae").get(inst);
                IntSupplier getter = (IntSupplier) cls.getField("boundGetter").get(inst);
                RewindThread writer = spawn(() -> {
                    writePlain.invoke(inst, 5);
                    assertEquals(0, cae.applyAsInt(99, 1)); // failed exchange
                });
                RewindHooks.threadSleep(50L, "AtomicMethodRef.java", 30);
                assertEquals(0, getter.getAsInt());
                readPlain.invoke(inst);
                RewindHooks.threadJoin(writer, "AtomicMethodRef.java", 31);
            });
            assertFalse(eventsWithOp(cfgFail.runDir, "diag.data_race").isEmpty(),
                    "Failed compareAndExchange method ref must NOT publish HB edge");

            RewindScheduler.SessionConfig cfgOk = baseConfig(dir.resolve("rjvm02-cae-ok"), 14L);
            cfgOk.detectRaces = true;
            runSession(cfgOk, sched -> {
                Object inst = cls.getConstructor().newInstance();
                Method writePlain = cls.getMethod("writePlain", int.class);
                Method readPlain = cls.getMethod("readPlain");
                IntBinaryOperator cae = (IntBinaryOperator) cls.getField("boundCae").get(inst);
                IntSupplier getter = (IntSupplier) cls.getField("boundGetter").get(inst);
                RewindThread writer = spawn(() -> {
                    writePlain.invoke(inst, 5);
                    assertEquals(0, cae.applyAsInt(0, 1)); // succeeded exchange
                });
                RewindHooks.threadSleep(50L, "AtomicMethodRef.java", 32);
                assertEquals(1, getter.getAsInt());
                assertEquals(5, readPlain.invoke(inst));
                RewindHooks.threadJoin(writer, "AtomicMethodRef.java", 33);
            });
            assertTrue(eventsWithOp(cfgOk.runDir, "diag.data_race").isEmpty(),
                    "Succeeded compareAndExchange method ref must publish HB edge");
        }

        // D) weakCompareAndSetPlain creates no HB edge, weakCompareAndSetVolatile does, plus spurious weak failure
        {
            RewindScheduler.SessionConfig cfgPlain = baseConfig(dir.resolve("rjvm02-weak-plain"), 15L);
            cfgPlain.detectRaces = true;
            runSession(cfgPlain, sched -> {
                Object inst = cls.getConstructor().newInstance();
                Method writePlain = cls.getMethod("writePlain", int.class);
                Method readPlain = cls.getMethod("readPlain");
                @SuppressWarnings("unchecked")
                BiPredicate<Integer, Integer> weakPlain =
                        (BiPredicate<Integer, Integer>) cls.getField("boundWeakPlain").get(inst);
                IntSupplier getter = (IntSupplier) cls.getField("boundGetter").get(inst);
                RewindThread writer = spawn(() -> {
                    writePlain.invoke(inst, 9);
                    while (!weakPlain.test(0, 1)) { }
                });
                RewindHooks.threadSleep(50L, "AtomicMethodRef.java", 40);
                assertEquals(1, getter.getAsInt());
                readPlain.invoke(inst);
                RewindHooks.threadJoin(writer, "AtomicMethodRef.java", 41);
            });
            assertFalse(eventsWithOp(cfgPlain.runDir, "diag.data_race").isEmpty(),
                    "weakCompareAndSetPlain method ref must NOT synchronize");

            boolean sawSpuriousWeakFailure = false;
            for (long s = 1L; s <= 30L && !sawSpuriousWeakFailure; s++) {
                RewindScheduler.SessionConfig cfgWeakVol = baseConfig(dir.resolve("rjvm02-weak-vol-" + s), s);
                cfgWeakVol.detectRaces = true;
                cfgWeakVol.staleReads = true;
                runSession(cfgWeakVol, sched -> {
                    Object inst = cls.getConstructor().newInstance();
                    Method writePlain = cls.getMethod("writePlain", int.class);
                    Method readPlain = cls.getMethod("readPlain");
                    @SuppressWarnings("unchecked")
                    BiPredicate<Integer, Integer> weakVol =
                            (BiPredicate<Integer, Integer>) cls.getField("boundWeakVolatile").get(inst);
                    IntSupplier getter = (IntSupplier) cls.getField("boundGetter").get(inst);
                    RewindThread writer = spawn(() -> {
                        writePlain.invoke(inst, 12);
                        while (!weakVol.test(0, 1)) { }
                    });
                    RewindHooks.threadSleep(50L, "AtomicMethodRef.java", 42);
                    assertEquals(1, getter.getAsInt());
                    assertEquals(12, readPlain.invoke(inst));
                    RewindHooks.threadJoin(writer, "AtomicMethodRef.java", 43);
                });
                assertTrue(eventsWithOp(cfgWeakVol.runDir, "diag.data_race").isEmpty(),
                        "weakCompareAndSetVolatile method ref must synchronize (seed " + s + ")");
                if (!eventsWithOp(cfgWeakVol.runDir, "chaos.spurious_weak_cas").isEmpty()) {
                    sawSpuriousWeakFailure = true;
                }
            }
            assertTrue(sawSpuriousWeakFailure,
                    "weakCompareAndSetVolatile method ref bridge must support spurious weak CAS injection");
        }

        // E) AtomicIntegerArray & AtomicIntegerFieldUpdater method refs pass locationArg cleanly
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("rjvm02-arr-updater"), 16L);
            cfg.detectRaces = true;
            runSession(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                Method writePlain = cls.getMethod("writePlain", int.class);
                Method readPlain = cls.getMethod("readPlain");
                @SuppressWarnings("unchecked")
                BiConsumer<Integer, Integer> arrSet =
                        (BiConsumer<Integer, Integer>) cls.getField("arraySetter").get(inst);
                IntBinaryOperator arrAdd = (IntBinaryOperator) cls.getField("arrayAdd").get(inst);
                @SuppressWarnings("unchecked")
                BiConsumer<Object, Integer> updSet =
                        (BiConsumer<Object, Integer>) cls.getField("updaterSetter").get(inst);
                @SuppressWarnings("unchecked")
                ToIntFunction<Object> updGet =
                        (ToIntFunction<Object>) cls.getField("updaterGetter").get(inst);
                Runnable incDiscard = (Runnable) cls.getField("boundIncDiscard").get(inst);
                RewindThread writer = spawn(() -> {
                    writePlain.invoke(inst, 88);
                    arrSet.accept(0, 10);
                    updSet.accept(inst, 20);
                    incDiscard.run();
                });
                RewindHooks.threadSleep(50L, "AtomicMethodRef.java", 50);
                assertEquals(10, arrAdd.applyAsInt(0, 5));
                assertEquals(20, updGet.applyAsInt(inst));
                assertEquals(88, readPlain.invoke(inst));
                RewindHooks.threadJoin(writer, "AtomicMethodRef.java", 51);
            });
            assertTrue(eventsWithOp(cfg.runDir, "diag.data_race").isEmpty(),
                    "Array and FieldUpdater atomic method refs must synchronize their respective slots");
        }

        // F) Serializable lambda keeps original handle without emitting an orphan bridge
        {
            RewindInstrumentationCoverage.resetForTest();
            String serName = "waver/SerializableAtomicLambda";
            ClassWriter serCw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
            serCw.visit(V1_8, ACC_PUBLIC, serName, null, "java/lang/Object", null);
            MethodVisitor mv = serCw.visitMethod(ACC_PUBLIC | ACC_STATIC, "make",
                    "(Ljava/util/concurrent/atomic/AtomicInteger;)Ljava/util/function/IntConsumer;", null, null);
            mv.visitCode();
            mv.visitVarInsn(ALOAD, 0);
            Handle altBsm = new Handle(H_INVOKESTATIC, "java/lang/invoke/LambdaMetafactory", "altMetafactory",
                    "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;"
                            + "[Ljava/lang/Object;)Ljava/lang/invoke/CallSite;", false);
            Handle atomicSet = new Handle(H_INVOKEVIRTUAL, "java/util/concurrent/atomic/AtomicInteger",
                    "set", "(I)V", false);
            mv.visitInvokeDynamicInsn("accept",
                    "(Ljava/util/concurrent/atomic/AtomicInteger;)Ljava/util/function/IntConsumer;",
                    altBsm, Type.getMethodType("(I)V"), atomicSet, Type.getMethodType("(I)V"),
                    Integer.valueOf(LambdaMetafactory.FLAG_SERIALIZABLE));
            mv.visitInsn(ARETURN);
            mv.visitMaxs(0, 0);
            mv.visitEnd();
            serCw.visitEnd();

            byte[] serTransformed = transform(
                    getClass().getClassLoader(), serName, serCw.toByteArray(), "field", false, false);
            ClassNode serNode = new ClassNode();
            new ClassReader(serTransformed).accept(serNode, 0);
            for (MethodNode mn : serNode.methods) {
                assertFalse(mn.name.startsWith("$rewind$"), "Serializable probe must not leave orphan bridge " + mn.name);
                for (AbstractInsnNode insn : mn.instructions) {
                    if (insn instanceof InvokeDynamicInsnNode) {
                        assertEquals(atomicSet, ((InvokeDynamicInsnNode) insn).bsmArgs[1]);
                    }
                }
            }
            boolean recordedGap = false;
            for (RewindInstrumentationCoverage.Gap g : RewindInstrumentationCoverage.snapshot()) {
                if (serName.equals(g.className)
                        && g.reason.contains("serializable_lambda_not_rewritten")) {
                    recordedGap = true;
                }
            }
            assertTrue(recordedGap, "Serializable atomic method ref must record degraded coverage gap");
        }
    }

    // -------------------------------------------------------------------------
    // 3. R-JVM-03: Validate atomic method descriptors on Atomic* subclasses
    // -------------------------------------------------------------------------

    @Test
    void unrelatedOverloadsOnAtomicSubclassesDoNotManufactureHappensBefore(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-rjvm03");
        String subSrc = ""
                + "package waver;\n"
                + "import java.util.concurrent.atomic.AtomicInteger;\n"
                + "public class CustomAtomicInt extends AtomicInteger {\n"
                + "    public String note;\n"
                + "    public void set(String ignored) { this.note = ignored; }\n"
                + "    public int get(int echo) { return echo; }\n"
                + "    public boolean compareAndSet(String a, String b) { return a.equals(b); }\n"
                + "}\n";
        String callerSrc = ""
                + "package waver;\n"
                + "import java.util.function.BiPredicate;\n"
                + "import java.util.function.Consumer;\n"
                + "import java.util.function.IntUnaryOperator;\n"
                + "public class CustomAtomicCaller {\n"
                + "    public int plainData = 0;\n"
                + "    public void writePlain(int v) { this.plainData = v; }\n"
                + "    public int readPlain() { return this.plainData; }\n"
                + "    public final CustomAtomicInt atomic = new CustomAtomicInt();\n"
                + "    public void callBogusOverloads() {\n"
                + "        atomic.set(\"ignored\");\n"
                + "        atomic.get(123);\n"
                + "        atomic.compareAndSet(\"a\", \"a\");\n"
                + "    }\n"
                + "    public Consumer<String> bogusSetRef() { return atomic::set; }\n"
                + "    public IntUnaryOperator bogusGetRef() { return atomic::get; }\n"
                + "    public BiPredicate<String, String> bogusCasRef() { return atomic::compareAndSet; }\n"
                + "    public void callValidSet(int v) { atomic.set(v); }\n"
                + "    public int callValidGet() { return atomic.get(); }\n"
                + "}\n";
        Map<String, byte[]> compiled = compileSources(classesDir, Map.of(
                "waver/CustomAtomicInt.java", subSrc,
                "waver/CustomAtomicCaller.java", callerSrc));

        ClassLoader rawParent = new MapClassLoader(getClass().getClassLoader(), compiled);
        byte[] subTransformed = transform(
                rawParent, "waver/CustomAtomicInt", compiled.get("waver/CustomAtomicInt"), "field", false, false);
        byte[] callerTransformed = transform(
                rawParent, "waver/CustomAtomicCaller", compiled.get("waver/CustomAtomicCaller"), "field", false, false);

        ClassNode callerNode = new ClassNode();
        new ClassReader(callerTransformed).accept(callerNode, 0);

        MethodNode bogusMethod = findMethod(callerNode, "callBogusOverloads");
        assertNotNull(bogusMethod);
        assertEquals(0, countMethodCalls(bogusMethod, "dev/rewind/rt/RewindHooks", "onAtomicAccess"),
                "Unrelated overloads on AtomicInteger subclass must not emit onAtomicAccess");
        assertEquals(0, countMethodCalls(bogusMethod, "dev/rewind/rt/RewindHooks", "onAtomicTarget"),
                "Unrelated overloads on AtomicInteger subclass must not emit onAtomicTarget");
        assertEquals(0, countMethodCalls(bogusMethod, "dev/rewind/rt/RewindHooks", "onAtomicAfter"),
                "Unrelated overloads on AtomicInteger subclass must not emit onAtomicAfter");
        for (MethodNode mn : callerNode.methods) {
            assertFalse(mn.name.startsWith("$rewind$atomic_"),
                    "Bogus atomic overload method refs must not generate atomic bridges: " + mn.name);
        }

        MethodNode validSet = findMethod(callerNode, "callValidSet");
        assertNotNull(validSet);
        assertEquals(1, countMethodCalls(validSet, "dev/rewind/rt/RewindHooks", "onAtomicAfter"),
                "Valid inherited AtomicInteger.set(int) on subclass must still emit onAtomicAfter");

        Map<String, byte[]> txMap = new HashMap<>();
        txMap.put("waver/CustomAtomicInt", subTransformed);
        txMap.put("waver/CustomAtomicCaller", callerTransformed);
        MapClassLoader cl = new MapClassLoader(getClass().getClassLoader(), txMap);
        Class<?> callerCls = cl.loadClass("waver.CustomAtomicCaller");

        // Bogus set(String) + real get() MUST report race on plainData
        {
            RewindScheduler.SessionConfig cfgBogus = baseConfig(dir.resolve("rjvm03-bogus-direct"), 21L);
            cfgBogus.detectRaces = true;
            runSession(cfgBogus, sched -> {
                Object caller = callerCls.getConstructor().newInstance();
                Method writePlain = callerCls.getMethod("writePlain", int.class);
                Method readPlain = callerCls.getMethod("readPlain");
                Method callBogus = callerCls.getMethod("callBogusOverloads");
                Method validGet = callerCls.getMethod("callValidGet");
                RewindThread writer = spawn(() -> {
                    writePlain.invoke(caller, 99);
                    callBogus.invoke(caller);
                });
                RewindHooks.threadSleep(50L, "CustomAtomic.java", 10);
                validGet.invoke(caller);
                readPlain.invoke(caller);
                RewindHooks.threadJoin(writer, "CustomAtomic.java", 11);
            });
            assertFalse(eventsWithOp(cfgBogus.runDir, "diag.data_race").isEmpty(),
                    "Unrelated set(String)/compareAndSet(String,String) must NOT suppress plainData race");
        }

        // Bogus set(String) method ref MUST also NOT suppress race on plainData
        {
            RewindScheduler.SessionConfig cfgBogusRef = baseConfig(dir.resolve("rjvm03-bogus-ref"), 22L);
            cfgBogusRef.detectRaces = true;
            runSession(cfgBogusRef, sched -> {
                Object caller = callerCls.getConstructor().newInstance();
                Method writePlain = callerCls.getMethod("writePlain", int.class);
                Method readPlain = callerCls.getMethod("readPlain");
                @SuppressWarnings("unchecked")
                Consumer<String> setRef = (Consumer<String>) callerCls.getMethod("bogusSetRef").invoke(caller);
                Method validGet = callerCls.getMethod("callValidGet");
                RewindThread writer = spawn(() -> {
                    writePlain.invoke(caller, 55);
                    setRef.accept("ignored");
                });
                RewindHooks.threadSleep(50L, "CustomAtomic.java", 20);
                validGet.invoke(caller);
                readPlain.invoke(caller);
                RewindHooks.threadJoin(writer, "CustomAtomic.java", 21);
            });
            assertFalse(eventsWithOp(cfgBogusRef.runDir, "diag.data_race").isEmpty(),
                    "Bogus atomic::set(String) method ref must NOT suppress plainData race");
        }

        // Valid set(int) + get() on CustomAtomicInt still creates HB (no race)
        {
            RewindScheduler.SessionConfig cfgValid = baseConfig(dir.resolve("rjvm03-valid"), 23L);
            cfgValid.detectRaces = true;
            runSession(cfgValid, sched -> {
                Object caller = callerCls.getConstructor().newInstance();
                Method writePlain = callerCls.getMethod("writePlain", int.class);
                Method readPlain = callerCls.getMethod("readPlain");
                Method validSetM = callerCls.getMethod("callValidSet", int.class);
                Method validGetM = callerCls.getMethod("callValidGet");
                RewindThread writer = spawn(() -> {
                    writePlain.invoke(caller, 123);
                    validSetM.invoke(caller, 1);
                });
                RewindHooks.threadSleep(50L, "CustomAtomic.java", 30);
                assertEquals(1, validGetM.invoke(caller));
                assertEquals(123, readPlain.invoke(caller));
                RewindHooks.threadJoin(writer, "CustomAtomic.java", 31);
            });
            assertTrue(eventsWithOp(cfgValid.runDir, "diag.data_race").isEmpty(),
                    "Valid inherited set(int)/get() on AtomicInteger subclass must still synchronize");
        }
    }

    // -------------------------------------------------------------------------
    // 4. R-JVM-04: Widened VarHandle stale reads (direct + RewindJava9Hooks)
    // -------------------------------------------------------------------------

    @Test
    void widenedVarHandleReadsApplyLegalConversionsBeforeLoggingStaleRead(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-rjvm04");
        String src = ""
                + "package waver;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.MethodType;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "import java.nio.ByteOrder;\n"
                + "public class WidenedVarHandleTarget {\n"
                + "    public static final VarHandle INT_ARR = MethodHandles.arrayElementVarHandle(int[].class);\n"
                + "    public static final VarHandle BYTE_ARR = MethodHandles.arrayElementVarHandle(byte[].class);\n"
                + "    public static final VarHandle CHAR_ARR = MethodHandles.arrayElementVarHandle(char[].class);\n"
                + "    public static final VarHandle FLOAT_ARR = MethodHandles.arrayElementVarHandle(float[].class);\n"
                + "    public static final VarHandle OBJ_ARR = MethodHandles.arrayElementVarHandle(Object[].class);\n"
                + "    public static final VarHandle INT_VIEW_BE =\n"
                + "            MethodHandles.byteArrayViewVarHandle(int[].class, ByteOrder.BIG_ENDIAN);\n"
                + "    public static final VarHandle INT_VIEW_LE =\n"
                + "            MethodHandles.byteArrayViewVarHandle(int[].class, ByteOrder.LITTLE_ENDIAN);\n"
                + "    public static final MethodHandle INT_ARR_TO_MH_LONG = INT_ARR.toMethodHandle(VarHandle.AccessMode.GET)\n"
                + "            .asType(MethodType.methodType(long.class, int[].class, int.class));\n"
                + "    public static final MethodHandle INT_ARR_INVOKER_DOUBLE = MethodHandles.varHandleInvoker(\n"
                + "            VarHandle.AccessMode.GET, MethodType.methodType(double.class, int[].class, int.class));\n"
                + "    public final int[] intArr = new int[1];\n"
                + "    public final byte[] byteArr = new byte[1];\n"
                + "    public final char[] charArr = new char[1];\n"
                + "    public final float[] floatArr = new float[1];\n"
                + "    public final Object[] objArr = new Object[1];\n"
                + "    public final byte[] viewBytes = new byte[8];\n"
                + "    public void writeInt(int v) { INT_ARR.set(intArr, 0, v); }\n"
                + "    public long readIntAsLong() { return (long) INT_ARR.get(intArr, 0); }\n"
                + "    public float readIntAsFloat() { return (float) INT_ARR.get(intArr, 0); }\n"
                + "    public double readIntAsDouble() { return (double) INT_ARR.get(intArr, 0); }\n"
                + "    public Number readIntAsNumber() { return (Number) INT_ARR.get(intArr, 0); }\n"
                + "    public void writeByte(byte v) { BYTE_ARR.set(byteArr, 0, v); }\n"
                + "    public short readByteAsShort() { return (short) BYTE_ARR.get(byteArr, 0); }\n"
                + "    public long readByteAsLong() { return (long) BYTE_ARR.get(byteArr, 0); }\n"
                + "    public void writeChar(char v) { CHAR_ARR.set(charArr, 0, v); }\n"
                + "    public int readCharAsInt() { return (int) CHAR_ARR.get(charArr, 0); }\n"
                + "    public void writeFloat(float v) { FLOAT_ARR.set(floatArr, 0, v); }\n"
                + "    public double readFloatAsDouble() { return (double) FLOAT_ARR.get(floatArr, 0); }\n"
                + "    public void writeObj(Object v) { OBJ_ARR.set(objArr, 0, v); }\n"
                + "    public String readObjAsString() { return (String) OBJ_ARR.get(objArr, 0); }\n"
                + "    public void writeViewBe(int v) { INT_VIEW_BE.set(viewBytes, 0, v); }\n"
                + "    public long readViewLeAsLong() { return (long) INT_VIEW_LE.get(viewBytes, 0); }\n"
                + "    public long readViaToMethodHandleLong() throws Throwable {\n"
                + "        return (long) INT_ARR_TO_MH_LONG.invokeExact(intArr, 0);\n"
                + "    }\n"
                + "    public double readViaInvokerDouble() throws Throwable {\n"
                + "        return (double) INT_ARR_INVOKER_DOUBLE.invokeExact(INT_ARR, intArr, 0);\n"
                + "    }\n"
                + "}\n";
        Map<String, byte[]> compiled = compileSources(classesDir, Map.of("waver/WidenedVarHandleTarget.java", src));
        String internalName = "waver/WidenedVarHandleTarget";
        byte[] transformed = transform(
                getClass().getClassLoader(), internalName, compiled.get(internalName), "field", true, false);
        MapClassLoader cl = new MapClassLoader(
                getClass().getClassLoader(), Collections.singletonMap(internalName, transformed));
        Class<?> cls = cl.loadClass(internalName.replace('/', '.'));

        // 1) Direct bytecode widened int -> long stale read: chaos.stale_read logged iff observed == 0L or 10L
        int directStaleCount = 0;
        int directActualCount = 0;
        for (long seed = 1L; seed <= 25L; seed++) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("rjvm04-direct-long-" + seed), seed);
            cfg.staleReads = true;
            long[] observed = new long[1];
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                Method write = cls.getMethod("writeInt", int.class);
                Method readLong = cls.getMethod("readIntAsLong");
                RewindThread writer = spawn(() -> {
                    write.invoke(inst, 10);
                    write.invoke(inst, 20);
                    RewindHooks.threadSleep(100L, "WidenedVarHandle.java", 11);
                });
                RewindHooks.threadSleep(20L, "WidenedVarHandle.java", 10);
                observed[0] = (Long) readLong.invoke(inst);
                RewindHooks.threadJoin(writer, "WidenedVarHandle.java", 12);
            });
            assertEquals("pass", res.status);
            List<CanonicalEvent> staleEvents = eventsWithOp(cfg.runDir, "chaos.stale_read");
            if (!staleEvents.isEmpty()) {
                directStaleCount++;
                assertTrue(observed[0] == 0L || observed[0] == 10L,
                        "Logged chaos.stale_read must match returned stale long value, got " + observed[0]);
            } else {
                directActualCount++;
                assertEquals(20L, observed[0]);
            }
        }
        assertTrue(directStaleCount > 0 && directActualCount > 0,
                "Expected both stale and fresh widened int->long reads across seeds: stale="
                        + directStaleCount + " actual=" + directActualCount);

        // 2) Lossy int -> float widening where stale and actual widen to identical float must NEVER log chaos.stale_read
        for (long seed = 1L; seed <= 20L; seed++) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("rjvm04-lossy-float-" + seed), seed);
            cfg.staleReads = true;
            float[] observed = new float[1];
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                Method write = cls.getMethod("writeInt", int.class);
                Method readFloat = cls.getMethod("readIntAsFloat");
                write.invoke(inst, 1 << 24);
                RewindThread writer = spawn(() -> {
                    write.invoke(inst, (1 << 24) + 1);
                    RewindHooks.threadSleep(100L, "WidenedVarHandle.java", 21);
                });
                RewindHooks.threadSleep(20L, "WidenedVarHandle.java", 20);
                observed[0] = (Float) readFloat.invoke(inst);
                RewindHooks.threadJoin(writer, "WidenedVarHandle.java", 22);
            });
            assertEquals("pass", res.status);
            assertEquals((float) ((1 << 24) + 1), observed[0]);
            assertTrue(eventsWithOp(cfg.runDir, "chaos.stale_read").isEmpty(),
                    "Candidate widening to exact same float as actualVal must never log chaos.stale_read (seed "
                            + seed + ")");
        }

        // 3) RewindJava9Hooks paths: toMethodHandle + varHandleInvoker widened reads
        int mhStaleCount = 0;
        int invStaleCount = 0;
        for (long seed = 1L; seed <= 25L; seed++) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("rjvm04-java9-hooks-" + seed), seed);
            cfg.staleReads = true;
            long[] obsMh = new long[1];
            double[] obsInv = new double[1];
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                Method write = cls.getMethod("writeInt", int.class);
                Method readMh = cls.getMethod("readViaToMethodHandleLong");
                Method readInv = cls.getMethod("readViaInvokerDouble");
                RewindThread writer = spawn(() -> {
                    write.invoke(inst, 10);
                    write.invoke(inst, 20);
                    RewindHooks.threadSleep(100L, "WidenedVarHandle.java", 31);
                });
                RewindHooks.threadSleep(20L, "WidenedVarHandle.java", 30);
                obsMh[0] = (Long) readMh.invoke(inst);
                obsInv[0] = (Double) readInv.invoke(inst);
                RewindHooks.threadJoin(writer, "WidenedVarHandle.java", 32);
            });
            assertEquals("pass", res.status);
            List<CanonicalEvent> staleEvents = eventsWithOp(cfg.runDir, "chaos.stale_read");
            boolean mhStale = (obsMh[0] == 0L || obsMh[0] == 10L);
            boolean invStale = (obsInv[0] == 0.0d || obsInv[0] == 10.0d);
            if (mhStale) mhStaleCount++;
            else assertEquals(20L, obsMh[0]);
            if (invStale) invStaleCount++;
            else assertEquals(20.0d, obsInv[0]);
            assertEquals((mhStale ? 1 : 0) + (invStale ? 1 : 0), staleEvents.size(),
                    "Every logged chaos.stale_read in RewindJava9Hooks must match an actual returned stale value");
        }
        assertTrue(mhStaleCount > 0 && invStaleCount > 0,
                "Expected stale widened reads on both toMethodHandle (" + mhStaleCount
                        + ") and varHandleInvoker (" + invStaleCount + ")");

        // 4) Other widening pairs (byte->short/long, char->int, float->double, cross-endian view->long, Number, Object->String)
        for (long seed = 1L; seed <= 12L; seed++) {
            RewindScheduler.SessionConfig cfgMisc = baseConfig(dir.resolve("rjvm04-misc-" + seed), seed);
            cfgMisc.staleReads = true;
            RewindScheduler.SessionResult miscRes = runSession(cfgMisc, sched -> {
                Object inst = cls.getConstructor().newInstance();
                Method writeByte = cls.getMethod("writeByte", byte.class);
                Method readByteShort = cls.getMethod("readByteAsShort");
                Method readByteLong = cls.getMethod("readByteAsLong");
                Method writeChar = cls.getMethod("writeChar", char.class);
                Method readCharInt = cls.getMethod("readCharAsInt");
                Method writeFloat = cls.getMethod("writeFloat", float.class);
                Method readFloatDouble = cls.getMethod("readFloatAsDouble");
                Method readNum = cls.getMethod("readIntAsNumber");
                Method writeInt = cls.getMethod("writeInt", int.class);
                Method writeObj = cls.getMethod("writeObj", Object.class);
                Method readObjStr = cls.getMethod("readObjAsString");
                Method writeViewBe = cls.getMethod("writeViewBe", int.class);
                Method readViewLeLong = cls.getMethod("readViewLeAsLong");

                RewindThread writer = spawn(() -> {
                    writeByte.invoke(inst, (byte) -3);
                    writeChar.invoke(inst, 'Z');
                    writeFloat.invoke(inst, 1.5f);
                    writeInt.invoke(inst, 33);
                    writeObj.invoke(inst, Integer.valueOf(99));
                    writeObj.invoke(inst, "hello");
                    writeViewBe.invoke(inst, 1);
                    RewindHooks.threadSleep(100L, "WidenedVarHandle.java", 41);
                });
                RewindHooks.threadSleep(20L, "WidenedVarHandle.java", 40);

                short bs = (Short) readByteShort.invoke(inst);
                long bl = (Long) readByteLong.invoke(inst);
                int ci = (Integer) readCharInt.invoke(inst);
                double fd = (Double) readFloatDouble.invoke(inst);
                Number num = (Number) readNum.invoke(inst);
                String s = (String) readObjStr.invoke(inst); // Must never CCE on Integer(99)
                long vl = (Long) readViewLeLong.invoke(inst);

                RewindHooks.threadJoin(writer, "WidenedVarHandle.java", 42);

                assertTrue(bs == 0 || bs == -3);
                assertTrue(bl == 0L || bl == -3L);
                assertTrue(ci == 0 || ci == 'Z');
                assertTrue(fd == 0.0d || fd == 1.5d);
                assertTrue(num.intValue() == 0 || num.intValue() == 33);
                assertTrue(s == null || "hello".equals(s));
                assertTrue(vl == 0L || vl == (long) Integer.reverseBytes(1));
            });
            assertEquals("pass", miscRes.status, () -> miscRes.failure != null ? miscRes.failure.message : "");
        }

        // 5) Direct unit checks on RewindScheduler.coerceVarHandleReadValue
        assertEquals(Short.valueOf((short) -1), RewindScheduler.coerceVarHandleReadValue(short.class, (byte) -1));
        assertEquals(Integer.valueOf(65), RewindScheduler.coerceVarHandleReadValue(int.class, 'A'));
        assertEquals(Long.valueOf(65L), RewindScheduler.coerceVarHandleReadValue(long.class, 'A'));
        assertEquals(Float.valueOf(42.0f), RewindScheduler.coerceVarHandleReadValue(float.class, 42L));
        assertEquals(Double.valueOf(1.5d), RewindScheduler.coerceVarHandleReadValue(double.class, 1.5f));
        assertSame(RewindScheduler.UNKNOWN_OLD_VALUE,
                RewindScheduler.coerceVarHandleReadValue(char.class, (byte) 1));
        assertSame(RewindScheduler.UNKNOWN_OLD_VALUE,
                RewindScheduler.coerceVarHandleReadValue(short.class, 'A'));
        assertSame(RewindScheduler.UNKNOWN_OLD_VALUE,
                RewindScheduler.coerceVarHandleReadValue(int.class, 1L));
        assertSame(RewindScheduler.UNKNOWN_OLD_VALUE,
                RewindScheduler.coerceVarHandleReadValue(long.class, 1.5f));
        assertSame(RewindScheduler.UNKNOWN_OLD_VALUE,
                RewindScheduler.coerceVarHandleReadValue(String.class, Integer.valueOf(1)));
        assertSame(RewindScheduler.UNKNOWN_OLD_VALUE,
                RewindScheduler.coerceVarHandleReadValue(int.class, null));
        assertNull(RewindScheduler.coerceVarHandleReadValue(String.class, null));
    }
}
