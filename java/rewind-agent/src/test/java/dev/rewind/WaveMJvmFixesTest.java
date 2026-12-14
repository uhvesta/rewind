package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.RewindAgent;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.agent.RewindRunner;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindStaticUndoLog;
import dev.rewind.rt.RewindVarHandles;
import dev.rewind.rt.StateSnapshot;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Label;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.tree.AbstractInsnNode;
import org.objectweb.asm.tree.ClassNode;
import org.objectweb.asm.tree.MethodInsnNode;
import org.objectweb.asm.tree.MethodNode;

import javax.tools.JavaCompiler;
import javax.tools.JavaFileObject;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.BufferedReader;
import java.io.BufferedWriter;
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.io.OutputStreamWriter;
import java.lang.invoke.WrongMethodTypeException;
import java.lang.reflect.Field;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.SimpleTimeZone;
import java.util.TimeZone;
import java.util.concurrent.TimeUnit;
import java.util.jar.Attributes;
import java.util.jar.JarEntry;
import java.util.jar.JarOutputStream;
import java.util.jar.Manifest;
import java.util.stream.Stream;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(60)
public class WaveMJvmFixesTest {

    private static final String[] PROPS = {
            "rewind.bytecodeCacheDir", "rewind.bytecodeCache", "rewind.jarCacheDir",
            "rewind.granularity", "rewind.staleReads", "rewind.lineSteps", "rewind.staticUndoLog",
            "rewind.classSummaryFile", "rewind.targetBciSet", "rewind.teardownJoinMs", "user.dir"
    };

    private final Map<String, String> savedProps = new HashMap<>();
    private Locale savedDefaultLocale;
    private Locale savedFormatLocale;
    private Locale savedDisplayLocale;
    private TimeZone savedTimeZone;

    private static final class MapResourceClassLoader extends ClassLoader {
        private final Map<String, byte[]> rawBytes;
        private final Map<String, byte[]> transformedBytes;

        MapResourceClassLoader(
                ClassLoader parent,
                Map<String, byte[]> rawBytes,
                Map<String, byte[]> transformedBytes
        ) {
            super(parent);
            this.rawBytes = rawBytes;
            this.transformedBytes = transformedBytes;
        }

        @Override
        public InputStream getResourceAsStream(String name) {
            byte[] raw = rawBytes.get(name);
            if (raw != null) {
                return new ByteArrayInputStream(raw);
            }
            return super.getResourceAsStream(name);
        }

        @Override
        protected Class<?> findClass(String name) throws ClassNotFoundException {
            String internal = name.replace('.', '/');
            byte[] bytes = transformedBytes.get(internal);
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

    @BeforeEach
    void savePropsAndReset() {
        for (String p : PROPS) {
            savedProps.put(p, System.getProperty(p));
            if (!"user.dir".equals(p)) {
                System.clearProperty(p);
            }
        }
        savedDefaultLocale = Locale.getDefault();
        savedFormatLocale = Locale.getDefault(Locale.Category.FORMAT);
        savedDisplayLocale = Locale.getDefault(Locale.Category.DISPLAY);
        TimeZone rawTz = TimeZone.getDefault();
        savedTimeZone = rawTz != null ? (TimeZone) rawTz.clone() : null;
        Thread.interrupted();
        resetState();
    }

    @AfterEach
    void restorePropsAndReset() {
        Thread.interrupted();
        for (String p : PROPS) {
            restoreProp(p, savedProps.get(p));
        }
        Locale.setDefault(savedDefaultLocale);
        Locale.setDefault(Locale.Category.FORMAT, savedFormatLocale);
        Locale.setDefault(Locale.Category.DISPLAY, savedDisplayLocale);
        TimeZone.setDefault(savedTimeZone != null ? (TimeZone) savedTimeZone.clone() : null);
        resetState();
    }

    private static void resetState() {
        RewindStaticUndoLog.resetForTest();
        RewindHooks.resetInvalidatedFieldsForTest();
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

    private static RewindScheduler.SessionConfig baseConfig(Path runDir, long seed) {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.maxSteps = 100_000L;
        return cfg;
    }

    private static RewindScheduler.SessionResult runSessionReturningResult(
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

    // -------------------------------------------------------------------------
    // 1. M-JVM-01: Pre-super reflective / MethodHandle / VarHandle hooks
    // -------------------------------------------------------------------------

    @Test
    void preSuperConstructorReflectiveAndVarHandleHooksStillRetireWithoutVerifyError(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("classes-mjvm01-java");
        String targetSrc = ""
                + "package wavem;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.MethodType;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "import java.lang.reflect.Field;\n"
                + "public class PreSuperJavaTarget {\n"
                + "    public static int x = 0;\n"
                + "    private static int secret = 7;\n"
                + "    public int instanceAfterSuper = 0;\n"
                + "    static class Base {\n"
                + "        final Object arg;\n"
                + "        Base(Object arg) { this.arg = arg; }\n"
                + "    }\n"
                + "    public static class FindStaticSetterInSuper extends Base {\n"
                + "        public FindStaticSetterInSuper() throws Throwable {\n"
                + "            super(MethodHandles.lookup().findStaticSetter(\n"
                + "                    PreSuperJavaTarget.class, \"x\", int.class));\n"
                + "            x = x;\n"
                + "        }\n"
                + "    }\n"
                + "    public static class UnreflectSetterInSuper extends Base {\n"
                + "        public UnreflectSetterInSuper(Field f) throws Throwable {\n"
                + "            super(MethodHandles.lookup().unreflectSetter(f));\n"
                + "        }\n"
                + "    }\n"
                + "    public static class UnreflectSetterDeniedInSuper extends Base {\n"
                + "        public UnreflectSetterDeniedInSuper(Field f) throws Throwable {\n"
                + "            super(MethodHandles.lookup().unreflectSetter(f));\n"
                + "        }\n"
                + "    }\n"
                + "    public static class ToMethodHandleInSuper extends Base {\n"
                + "        public ToMethodHandleInSuper(boolean alt) throws Throwable {\n"
                + "            super((alt\n"
                + "                    ? MethodHandles.lookup().findStaticVarHandle(\n"
                + "                            PreSuperJavaTarget.class, \"x\", int.class)\n"
                + "                    : MethodHandles.lookup().findStaticVarHandle(\n"
                + "                            PreSuperJavaTarget.class, \"secret\", int.class))\n"
                + "                    .toMethodHandle(VarHandle.AccessMode.SET));\n"
                + "        }\n"
                + "    }\n"
                + "    public static class InvokerInThisCtor extends Base {\n"
                + "        public InvokerInThisCtor(VarHandle vh) throws Throwable {\n"
                + "            super(MethodHandles.varHandleInvoker(\n"
                + "                    VarHandle.AccessMode.SET, MethodType.methodType(void.class, int.class)));\n"
                + "            ((MethodHandle) this.arg).invokeExact(vh, 91);\n"
                + "        }\n"
                + "        public InvokerInThisCtor() throws Throwable {\n"
                + "            this(MethodHandles.lookup().findStaticVarHandle(\n"
                + "                    PreSuperJavaTarget.class, \"x\", int.class));\n"
                + "        }\n"
                + "    }\n"
                + "    public static class UnreflectVarHandleInSuper extends Base {\n"
                + "        public UnreflectVarHandleInSuper(Field f) throws Throwable {\n"
                + "            super(MethodHandles.lookup().unreflectVarHandle(f));\n"
                + "        }\n"
                + "        public void writeViaHandle() {\n"
                + "            ((VarHandle) this.arg).set(123);\n"
                + "        }\n"
                + "    }\n"
                + "}\n";
        String extDeniedSrc = ""
                + "package wavem;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.reflect.Field;\n"
                + "public class PreSuperExtDenied extends PreSuperJavaTarget.Base {\n"
                + "    public PreSuperExtDenied(Field f) throws Throwable {\n"
                + "        super(MethodHandles.lookup().unreflectSetter(f));\n"
                + "    }\n"
                + "    public static void tryDeniedInSuper() throws Throwable {\n"
                + "        Field f = PreSuperJavaTarget.class.getDeclaredField(\"secret\");\n"
                + "        new PreSuperExtDenied(f);\n"
                + "    }\n"
                + "}\n";

        Map<String, String> sources = new HashMap<>();
        sources.put("wavem/PreSuperJavaTarget.java", targetSrc);
        sources.put("wavem/PreSuperExtDenied.java", extDeniedSrc);
        compileSources(classesDir, sources);

        String[] internals = {
                "wavem/PreSuperJavaTarget",
                "wavem/PreSuperJavaTarget$Base",
                "wavem/PreSuperJavaTarget$FindStaticSetterInSuper",
                "wavem/PreSuperJavaTarget$UnreflectSetterInSuper",
                "wavem/PreSuperJavaTarget$UnreflectSetterDeniedInSuper",
                "wavem/PreSuperJavaTarget$ToMethodHandleInSuper",
                "wavem/PreSuperJavaTarget$InvokerInThisCtor",
                "wavem/PreSuperJavaTarget$UnreflectVarHandleInSuper",
                "wavem/PreSuperExtDenied"
        };
        ClassLoader loader = loadTransformedClasses(classesDir, internals, "full", true, false);
        Class<?> targetCls = Class.forName("wavem.PreSuperJavaTarget", true, loader);
        Class<?> baseCls = Class.forName("wavem.PreSuperJavaTarget$Base", true, loader);
        Field argField = baseCls.getDeclaredField("arg");
        argField.setAccessible(true);

        // 1) findStaticSetter inside super(...) retires warm loader and returns valid MethodHandle
        RewindStaticUndoLog.beginEpoch();
        Object fssInst = Class.forName("wavem.PreSuperJavaTarget$FindStaticSetterInSuper", true, loader)
                .getConstructor().newInstance();
        ((java.lang.invoke.MethodHandle) argField.get(fssInst)).invokeExact(41);
        assertEquals(41, targetCls.getField("x").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "findStaticSetter in super(...) must retire loader");
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("methodhandle_static_setter"));
        targetCls.getField("x").setInt(null, 0);

        // 2) unreflectSetter inside super(...) retires warm loader
        RewindStaticUndoLog.beginEpoch();
        Field xField = targetCls.getDeclaredField("x");
        Object usInst = Class.forName("wavem.PreSuperJavaTarget$UnreflectSetterInSuper", true, loader)
                .getConstructor(Field.class).newInstance(xField);
        ((java.lang.invoke.MethodHandle) argField.get(usInst)).invokeExact(42);
        assertEquals(42, targetCls.getField("x").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "unreflectSetter in super(...) must retire loader");
        targetCls.getField("x").setInt(null, 0);

        // 3) denied unreflectSetter in super(...) throws without spuriously retiring
        Class<?> extDeniedCls = Class.forName("wavem.PreSuperExtDenied", true, loader);
        RewindStaticUndoLog.beginEpoch();
        InvocationTargetException deniedEx = assertThrows(InvocationTargetException.class,
                () -> extDeniedCls.getMethod("tryDeniedInSuper").invoke(null));
        assertInstanceOf(IllegalAccessException.class, deniedEx.getCause());
        assertTrue(RewindStaticUndoLog.rollbackEpoch(),
                "denied unreflectSetter inside super(...) must not retire loader");

        // 4) VarHandle.toMethodHandle(SET) with ternary branch inside super(...) retires warm loader
        RewindStaticUndoLog.beginEpoch();
        Object tmhInst = Class.forName("wavem.PreSuperJavaTarget$ToMethodHandleInSuper", true, loader)
                .getConstructor(boolean.class).newInstance(true);
        ((java.lang.invoke.MethodHandle) argField.get(tmhInst)).invokeExact(43);
        assertEquals(43, targetCls.getField("x").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "VarHandle.toMethodHandle(SET) inside super(...) must retire loader");
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("varhandle_to_methodhandle"));
        targetCls.getField("x").setInt(null, 0);

        // 5) varHandleInvoker + findStaticVarHandle across this(...) -> super(...) retires warm loader
        RewindStaticUndoLog.beginEpoch();
        Class.forName("wavem.PreSuperJavaTarget$InvokerInThisCtor", true, loader)
                .getConstructor().newInstance();
        assertEquals(91, targetCls.getField("x").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "varHandleInvoker/findStaticVarHandle across this()/super() must retire loader");
        targetCls.getField("x").setInt(null, 0);

        // 6) unreflectVarHandle inside super(...) registers VarHandle so rollback works cleanly
        RewindStaticUndoLog.beginEpoch();
        Class<?> uvhCls = Class.forName("wavem.PreSuperJavaTarget$UnreflectVarHandleInSuper", true, loader);
        Object uvhInst = uvhCls.getConstructor(Field.class).newInstance(xField);
        uvhCls.getMethod("writeViaHandle").invoke(uvhInst);
        assertEquals(123, targetCls.getField("x").getInt(null));
        assertTrue(RewindStaticUndoLog.rollbackEpoch(),
                "registered unreflectVarHandle write should roll back cleanly");
        assertEquals(0, targetCls.getField("x").getInt(null),
                "registered VarHandle created inside super(...) must restore x=0 on rollback");
    }

    @Test
    void bytecodePreSuperStatementsBeforeObjectInitRetireWithoutVerifyError() throws Throwable {
        String internal = "wavem/PreSuperBytecodeTarget";
        String uninitInternal = "wavem/UninitPreSuperSecret";
        byte[] raw = generatePreSuperBytecodeTarget(internal);
        byte[] rawUninit = generateUninitSecretTarget(uninitInternal);

        Map<String, byte[]> rawMap = new HashMap<>();
        rawMap.put(internal + ".class", raw);
        rawMap.put(uninitInternal + ".class", rawUninit);
        Map<String, byte[]> transMap = new HashMap<>();
        MapResourceClassLoader loader = new MapResourceClassLoader(
                WaveMJvmFixesTest.class.getClassLoader(), rawMap, transMap);
        transMap.put(internal, transformWithLoader(loader, internal, raw, "full", true, false));
        transMap.put(uninitInternal, transformWithLoader(loader, uninitInternal, rawUninit, "full", true, false));

        Class<?> cls = Class.forName("wavem.PreSuperBytecodeTarget", true, loader);
        Field pubField = cls.getDeclaredField("pubVal");

        // Ctor mode 0: Field.setAccessible(true) + Field.setInt(null, 99) on initialized public field BEFORE Object.<init>()
        // records static undo log safely and rolls back to 1
        RewindStaticUndoLog.beginEpoch();
        Object o0 = cls.getConstructor(Field.class, int.class).newInstance(pubField, 0);
        assertEquals(99, pubField.getInt(null));
        assertEquals(555, cls.getField("postSuper").getInt(o0), "post-super field init must execute");
        assertTrue(RewindStaticUndoLog.rollbackEpoch(),
                "pre-super Field.setInt on initialized public static field should record undo and roll back");
        assertEquals(1, pubField.getInt(null),
                "pre-super Field.setInt must restore pubVal=1 on rollback");

        // Uninitialized other class: pre-super Field.setInt WITHOUT setAccessible(true) on private field
        // throws IllegalAccessException and MUST NOT initialize or retire
        Class<?> uninitCls = Class.forName("wavem.UninitPreSuperSecret", false, loader);
        Field uninitSecretField = uninitCls.getDeclaredField("secret");
        RewindStaticUndoLog.beginEpoch();
        InvocationTargetException denied = assertThrows(InvocationTargetException.class,
                () -> cls.getConstructor(Field.class, int.class).newInstance(uninitSecretField, 4));
        assertInstanceOf(IllegalAccessException.class, denied.getCause());
        assertTrue(RewindStaticUndoLog.rollbackEpoch(),
                "denied pre-super Field.setInt on uninitialized non-public field must not retire");

        // Uninitialized other class: pre-super Field.setAccessible(true) + Field.setInt(null, 99) BEFORE Object.<init>()
        // invalidates field via onFieldSetAccessible AND rolls secret back to 7
        RewindStaticUndoLog.beginEpoch();
        cls.getConstructor(Field.class, int.class).newInstance(uninitSecretField, 0);
        assertTrue(RewindHooks.isFieldInvalidated("wavem/UninitPreSuperSecret", "secret"),
                "pre-super Field.setAccessible(true) must fire onFieldSetAccessible");
        assertEquals(99, uninitCls.getDeclaredMethod("readSecret").invoke(null));
        assertTrue(RewindStaticUndoLog.rollbackEpoch(),
                "pre-super Field.setAccessible(true) + Field.setInt must undo cleanly");
        assertEquals(7, uninitCls.getDeclaredMethod("readSecret").invoke(null),
                "pre-super Field.setInt must restore secret=7 on rollback");

        // Uninitialized same-package other class in fresh loader: allowed package-private Field.setInt BEFORE Object.<init>()
        // without setAccessible(true) defers and retires on success
        Map<String, byte[]> transMap2 = new HashMap<>();
        MapResourceClassLoader loader2 = new MapResourceClassLoader(
                WaveMJvmFixesTest.class.getClassLoader(), rawMap, transMap2);
        transMap2.put(internal, transformWithLoader(loader2, internal, raw, "full", true, false));
        transMap2.put(uninitInternal, transformWithLoader(loader2, uninitInternal, rawUninit, "full", true, false));
        Class<?> cls2 = Class.forName("wavem.PreSuperBytecodeTarget", true, loader2);
        Class<?> uninitCls2 = Class.forName("wavem.UninitPreSuperSecret", false, loader2);
        Field uninitPkgField2 = uninitCls2.getDeclaredField("pkgSecret");
        RewindStaticUndoLog.beginEpoch();
        cls2.getConstructor(Field.class, int.class).newInstance(uninitPkgField2, 4);
        assertEquals(99, uninitCls2.getDeclaredMethod("readPkgSecret").invoke(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "pre-super Field.setInt on uninitialized non-public same-package field without setAccessible must retire");
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("reflective_putstatic_uninitialized"));

        // Ctor mode 1: findStaticSetter BEFORE Object.<init>()
        RewindStaticUndoLog.beginEpoch();
        cls.getConstructor(Field.class, int.class).newInstance(null, 1);
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "pre-super Lookup.findStaticSetter must retire loader");

        // Ctor mode 2: findStaticVarHandle + toMethodHandle(SET) BEFORE Object.<init>()
        RewindStaticUndoLog.beginEpoch();
        cls.getConstructor(Field.class, int.class).newInstance(null, 2);
        assertEquals(77, cls.getField("vhVal").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "pre-super VarHandle.toMethodHandle(SET) must retire loader");

        // Ctor mode 3: unreflectSetter BEFORE Object.<init>()
        RewindStaticUndoLog.beginEpoch();
        Field privField = cls.getDeclaredField("privVal");
        cls.getConstructor(Field.class, int.class).newInstance(privField, 3);
        assertEquals(88, cls.getDeclaredMethod("readPriv").invoke(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "pre-super Lookup.unreflectSetter must retire loader");
    }

    private static byte[] generateUninitSecretTarget(String internal) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES | ClassWriter.COMPUTE_MAXS);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, internal, null, "java/lang/Object", null);
        cw.visitField(Opcodes.ACC_PRIVATE | Opcodes.ACC_STATIC, "secret", "I", null, 7).visitEnd();
        cw.visitField(Opcodes.ACC_STATIC, "pkgSecret", "I", null, 11).visitEnd();
        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "readSecret", "()I", null, null);
        mv.visitCode();
        mv.visitFieldInsn(Opcodes.GETSTATIC, internal, "secret", "I");
        mv.visitInsn(Opcodes.IRETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
        MethodVisitor mv2 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "readPkgSecret", "()I", null, null);
        mv2.visitCode();
        mv2.visitFieldInsn(Opcodes.GETSTATIC, internal, "pkgSecret", "I");
        mv2.visitInsn(Opcodes.IRETURN);
        mv2.visitMaxs(0, 0);
        mv2.visitEnd();
        cw.visitEnd();
        return cw.toByteArray();
    }

    private static byte[] generatePreSuperBytecodeTarget(String internal) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES | ClassWriter.COMPUTE_MAXS);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, internal, null, "java/lang/Object", null);
        cw.visitField(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "pubVal", "I", null, 1).visitEnd();
        cw.visitField(Opcodes.ACC_PRIVATE | Opcodes.ACC_STATIC, "privVal", "I", null, 2).visitEnd();
        cw.visitField(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "vhVal", "I", null, 3).visitEnd();
        cw.visitField(Opcodes.ACC_PUBLIC, "postSuper", "I", null, null).visitEnd();

        // <init>(Field, int mode)
        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "(Ljava/lang/reflect/Field;I)V", null,
                new String[] { "java/lang/Throwable" });
        mv.visitCode();
        Label case1 = new Label();
        Label case2 = new Label();
        Label case3 = new Label();
        Label case4 = new Label();
        Label doSuper = new Label();

        mv.visitVarInsn(Opcodes.ILOAD, 2);
        mv.visitJumpInsn(Opcodes.IFNE, case1);
        // Mode 0: f.setAccessible(true); f.setInt(null, 99); before super()
        mv.visitVarInsn(Opcodes.ALOAD, 1);
        mv.visitInsn(Opcodes.ICONST_1);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/reflect/Field", "setAccessible", "(Z)V", false);
        mv.visitVarInsn(Opcodes.ALOAD, 1);
        mv.visitInsn(Opcodes.ACONST_NULL);
        mv.visitIntInsn(Opcodes.BIPUSH, 99);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/reflect/Field", "setInt", "(Ljava/lang/Object;I)V", false);
        mv.visitJumpInsn(Opcodes.GOTO, doSuper);

        // Mode 1: Lookup.findStaticSetter before super()
        mv.visitLabel(case1);
        mv.visitVarInsn(Opcodes.ILOAD, 2);
        mv.visitInsn(Opcodes.ICONST_1);
        mv.visitJumpInsn(Opcodes.IF_ICMPNE, case2);
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/invoke/MethodHandles", "lookup",
                "()Ljava/lang/invoke/MethodHandles$Lookup;", false);
        mv.visitLdcInsn(org.objectweb.asm.Type.getObjectType(internal));
        mv.visitLdcInsn("vhVal");
        mv.visitFieldInsn(Opcodes.GETSTATIC, "java/lang/Integer", "TYPE", "Ljava/lang/Class;");
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/invoke/MethodHandles$Lookup", "findStaticSetter",
                "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/MethodHandle;", false);
        mv.visitInsn(Opcodes.POP);
        mv.visitJumpInsn(Opcodes.GOTO, doSuper);

        // Mode 2: Lookup.findStaticVarHandle + toMethodHandle(SET).invokeExact(77) before super()
        mv.visitLabel(case2);
        mv.visitVarInsn(Opcodes.ILOAD, 2);
        mv.visitInsn(Opcodes.ICONST_2);
        mv.visitJumpInsn(Opcodes.IF_ICMPNE, case3);
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/invoke/MethodHandles", "lookup",
                "()Ljava/lang/invoke/MethodHandles$Lookup;", false);
        mv.visitLdcInsn(org.objectweb.asm.Type.getObjectType(internal));
        mv.visitLdcInsn("vhVal");
        mv.visitFieldInsn(Opcodes.GETSTATIC, "java/lang/Integer", "TYPE", "Ljava/lang/Class;");
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/invoke/MethodHandles$Lookup", "findStaticVarHandle",
                "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/VarHandle;", false);
        mv.visitFieldInsn(Opcodes.GETSTATIC, "java/lang/invoke/VarHandle$AccessMode", "SET",
                "Ljava/lang/invoke/VarHandle$AccessMode;");
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/invoke/VarHandle", "toMethodHandle",
                "(Ljava/lang/invoke/VarHandle$AccessMode;)Ljava/lang/invoke/MethodHandle;", false);
        mv.visitIntInsn(Opcodes.BIPUSH, 77);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/invoke/MethodHandle", "invokeExact", "(I)V", false);
        mv.visitJumpInsn(Opcodes.GOTO, doSuper);

        // Mode 3: Lookup.unreflectSetter(privField).invokeExact(88) before super()
        mv.visitLabel(case3);
        mv.visitVarInsn(Opcodes.ILOAD, 2);
        mv.visitInsn(Opcodes.ICONST_3);
        mv.visitJumpInsn(Opcodes.IF_ICMPNE, case4);
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/invoke/MethodHandles", "lookup",
                "()Ljava/lang/invoke/MethodHandles$Lookup;", false);
        mv.visitVarInsn(Opcodes.ALOAD, 1);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/invoke/MethodHandles$Lookup", "unreflectSetter",
                "(Ljava/lang/reflect/Field;)Ljava/lang/invoke/MethodHandle;", false);
        mv.visitIntInsn(Opcodes.BIPUSH, 88);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/invoke/MethodHandle", "invokeExact", "(I)V", false);
        mv.visitJumpInsn(Opcodes.GOTO, doSuper);

        // Mode 4: f.setInt(null, 99) WITHOUT setAccessible(true) before super()
        mv.visitLabel(case4);
        mv.visitVarInsn(Opcodes.ALOAD, 1);
        mv.visitInsn(Opcodes.ACONST_NULL);
        mv.visitIntInsn(Opcodes.BIPUSH, 99);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/reflect/Field", "setInt", "(Ljava/lang/Object;I)V", false);

        mv.visitLabel(doSuper);
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitIntInsn(Opcodes.SIPUSH, 555);
        mv.visitFieldInsn(Opcodes.PUTFIELD, internal, "postSuper", "I");
        mv.visitInsn(Opcodes.RETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();

        // readPriv()
        MethodVisitor rmv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "readPriv", "()I", null, null);
        rmv.visitCode();
        rmv.visitFieldInsn(Opcodes.GETSTATIC, internal, "privVal", "I");
        rmv.visitInsn(Opcodes.IRETURN);
        rmv.visitMaxs(0, 0);
        rmv.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }

    // -------------------------------------------------------------------------
    // 2. M-JVM-02: MethodHandles.varHandleInvoker / varHandleExactInvoker
    // -------------------------------------------------------------------------

    @Test
    void varHandleInvokerAndExactInvokerRetireStaticUndoSafely(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-mjvm02");
        String helperSrc = ""
                + "package wavem;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "public class UninstrumentedVhProvider {\n"
                + "    public static VarHandle createStaticHandle() throws Throwable {\n"
                + "        return MethodHandles.lookup().findStaticVarHandle(\n"
                + "                InvokerTarget.class, \"x\", int.class);\n"
                + "    }\n"
                + "}\n";
        String targetSrc = ""
                + "package wavem;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.MethodType;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "import java.util.function.BiFunction;\n"
                + "public class InvokerTarget {\n"
                + "    public static int x = 0;\n"
                + "    public int inst = 0;\n"
                + "    private static VarHandle staticVh() throws Throwable {\n"
                + "        return MethodHandles.lookup().findStaticVarHandle(InvokerTarget.class, \"x\", int.class);\n"
                + "    }\n"
                + "    private static VarHandle instVh() throws Throwable {\n"
                + "        return MethodHandles.lookup().findVarHandle(InvokerTarget.class, \"inst\", int.class);\n"
                + "    }\n"
                + "    public static void writeViaInvoker() throws Throwable {\n"
                + "        MethodHandle mh = MethodHandles.varHandleInvoker(\n"
                + "                VarHandle.AccessMode.SET, MethodType.methodType(void.class, int.class));\n"
                + "        mh.invokeExact(staticVh(), 42);\n"
                + "    }\n"
                + "    public static int rmwViaExactInvokerMethodRef() throws Throwable {\n"
                + "        BiFunction<VarHandle.AccessMode, MethodType, MethodHandle> fn =\n"
                + "                MethodHandles::varHandleExactInvoker;\n"
                + "        MethodHandle mh = fn.apply(VarHandle.AccessMode.GET_AND_ADD,\n"
                + "                MethodType.methodType(int.class, int.class));\n"
                + "        return (int) mh.invokeExact(staticVh(), 5);\n"
                + "    }\n"
                + "    public static void writeViaDerivedExactBehaviorInvoker() throws Throwable {\n"
                + "        VarHandle exact = staticVh().withInvokeExactBehavior();\n"
                + "        MethodHandle mh = MethodHandles.varHandleInvoker(\n"
                + "                VarHandle.AccessMode.SET, MethodType.methodType(void.class, int.class));\n"
                + "        mh.invokeExact(exact, 63);\n"
                + "    }\n"
                + "    public static void writeExactBehaviorMismatch() throws Throwable {\n"
                + "        VarHandle exact = staticVh().withInvokeExactBehavior();\n"
                + "        MethodHandle mh = MethodHandles.varHandleInvoker(\n"
                + "                VarHandle.AccessMode.SET, MethodType.methodType(void.class, Object.class));\n"
                + "        mh.invoke(exact, Integer.valueOf(99));\n"
                + "    }\n"
                + "    public static void writeViaUnregisteredStaticHandle() throws Throwable {\n"
                + "        VarHandle unregistered = UninstrumentedVhProvider.createStaticHandle();\n"
                + "        BiFunction<VarHandle.AccessMode, MethodType, MethodHandle> fn =\n"
                + "                MethodHandles::varHandleInvoker;\n"
                + "        MethodHandle mh = fn.apply(VarHandle.AccessMode.SET,\n"
                + "                MethodType.methodType(void.class, int.class));\n"
                + "        mh.invokeExact(unregistered, 77);\n"
                + "    }\n"
                + "    public static int readViaInvokerGet() throws Throwable {\n"
                + "        MethodHandle mh = MethodHandles.varHandleInvoker(\n"
                + "                VarHandle.AccessMode.GET, MethodType.methodType(int.class));\n"
                + "        return (int) mh.invokeExact(staticVh());\n"
                + "    }\n"
                + "    public static int writeInstanceViaInvoker() throws Throwable {\n"
                + "        InvokerTarget t = new InvokerTarget();\n"
                + "        MethodHandle mh = MethodHandles.varHandleInvoker(\n"
                + "                VarHandle.AccessMode.SET,\n"
                + "                MethodType.methodType(void.class, InvokerTarget.class, int.class));\n"
                + "        mh.invokeExact(instVh(), t, 88);\n"
                + "        return t.inst;\n"
                + "    }\n"
                + "    public static void writeExactMismatch() throws Throwable {\n"
                + "        MethodHandle mh = MethodHandles.varHandleExactInvoker(\n"
                + "                VarHandle.AccessMode.SET, MethodType.methodType(void.class, Object.class));\n"
                + "        mh.invoke(staticVh(), Integer.valueOf(99));\n"
                + "    }\n"
                + "}\n";
        String warmMainSrc = ""
                + "package wavem;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.MethodType;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "public class WarmVhInvokerMain {\n"
                + "    public static int x = 0;\n"
                + "    public static void main(String[] args) throws Throwable {\n"
                + "        if (x != 0) {\n"
                + "            throw new AssertionError(\"Expected x == 0 at epoch start, got \" + x);\n"
                + "        }\n"
                + "        VarHandle vh = MethodHandles.lookup().findStaticVarHandle(\n"
                + "                WarmVhInvokerMain.class, \"x\", int.class);\n"
                + "        MethodHandle mh = MethodHandles.varHandleInvoker(\n"
                + "                VarHandle.AccessMode.SET, MethodType.methodType(void.class, int.class));\n"
                + "        mh.invokeExact(vh, 42);\n"
                + "        if (x != 42) {\n"
                + "            throw new AssertionError(\"Expected x == 42, got \" + x);\n"
                + "        }\n"
                + "    }\n"
                + "}\n";

        Map<String, String> sources = new HashMap<>();
        sources.put("wavem/UninstrumentedVhProvider.java", helperSrc);
        sources.put("wavem/InvokerTarget.java", targetSrc);
        sources.put("wavem/WarmVhInvokerMain.java", warmMainSrc);
        compileSources(classesDir, sources);

        // Intentionally leave UninstrumentedVhProvider UNTRANSFORMED to exercise unknown-static fallback!
        Map<String, byte[]> rawMap = new HashMap<>();
        Map<String, byte[]> transMap = new HashMap<>();
        MapResourceClassLoader loader = new MapResourceClassLoader(
                WaveMJvmFixesTest.class.getClassLoader(), rawMap, transMap);
        for (String internal : new String[] { "wavem/UninstrumentedVhProvider", "wavem/InvokerTarget" }) {
            rawMap.put(internal + ".class", Files.readAllBytes(classesDir.resolve(internal + ".class")));
        }
        transMap.put("wavem/UninstrumentedVhProvider", rawMap.get("wavem/UninstrumentedVhProvider.class"));
        transMap.put("wavem/InvokerTarget", transformWithLoader(
                loader, "wavem/InvokerTarget", rawMap.get("wavem/InvokerTarget.class"), "full", true, false));
        Class<?> targetCls = Class.forName("wavem.InvokerTarget", true, loader);

        // 1) Direct varHandleInvoker(SET) on static VarHandle retires
        RewindStaticUndoLog.beginEpoch();
        targetCls.getMethod("writeViaInvoker").invoke(null);
        assertEquals(42, targetCls.getField("x").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("varhandle_invoker"));
        targetCls.getField("x").setInt(null, 0);

        // 2) MethodHandles::varHandleExactInvoker(GET_AND_ADD) retires
        RewindStaticUndoLog.beginEpoch();
        assertEquals(0, targetCls.getMethod("rmwViaExactInvokerMethodRef").invoke(null));
        assertEquals(5, targetCls.getField("x").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("varhandle_invoker"));
        targetCls.getField("x").setInt(null, 0);

        // 3) Derived exact-behavior static VarHandle invoked via varHandleInvoker retires; mismatched exact throws
        RewindStaticUndoLog.beginEpoch();
        targetCls.getMethod("writeViaDerivedExactBehaviorInvoker").invoke(null);
        assertEquals(63, targetCls.getField("x").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("varhandle_invoker"));
        targetCls.getField("x").setInt(null, 0);

        RewindStaticUndoLog.beginEpoch();
        InvocationTargetException wmteDerived = assertThrows(InvocationTargetException.class,
                () -> targetCls.getMethod("writeExactBehaviorMismatch").invoke(null));
        assertInstanceOf(WrongMethodTypeException.class, wmteDerived.getCause());
        assertEquals(0, targetCls.getField("x").getInt(null));
        assertTrue(RewindStaticUndoLog.rollbackEpoch(),
                () -> "WrongMethodTypeException on withInvokeExactBehavior handle must not retire; reason="
                        + RewindStaticUndoLog.getRetireReason()
                        + " unsafe=" + RewindStaticUndoLog.hasUnsafeClass());

        // 4) Unregistered static VarHandle via MethodHandles::varHandleInvoker retires cleanly
        RewindStaticUndoLog.beginEpoch();
        targetCls.getMethod("writeViaUnregisteredStaticHandle").invoke(null);
        assertEquals(77, targetCls.getField("x").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("varhandle_invoker_unknown_static"));
        targetCls.getField("x").setInt(null, 0);

        // 5) Read-only varHandleInvoker(GET) does NOT retire
        RewindStaticUndoLog.beginEpoch();
        assertEquals(0, targetCls.getMethod("readViaInvokerGet").invoke(null));
        assertTrue(RewindStaticUndoLog.rollbackEpoch(), "GET invoker must not retire loader");

        // 6) Instance VarHandle via varHandleInvoker(SET) does NOT retire
        RewindStaticUndoLog.beginEpoch();
        assertEquals(88, targetCls.getMethod("writeInstanceViaInvoker").invoke(null));
        assertTrue(RewindStaticUndoLog.rollbackEpoch(), "Instance VarHandle invoker must not retire loader");

        // 7) Incompatible varHandleExactInvoker throws WrongMethodTypeException without retiring
        RewindStaticUndoLog.beginEpoch();
        InvocationTargetException wmte = assertThrows(InvocationTargetException.class,
                () -> targetCls.getMethod("writeExactMismatch").invoke(null));
        assertInstanceOf(WrongMethodTypeException.class, wmte.getCause());
        assertEquals(0, targetCls.getField("x").getInt(null));
        assertTrue(RewindStaticUndoLog.rollbackEpoch(),
                "WrongMethodTypeException on varHandleExactInvoker must not retire loader");

        // 8) End-to-end warm server across 3 epochs: retires safely and isolates x == 0
        Path stderrLog = dir.resolve("mjvm02-stderr.log");
        Process proc = startWarmServer(dir, classesDir, true, stderrLog, 5_000L);
        try (BufferedWriter stdin = new BufferedWriter(new OutputStreamWriter(proc.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {
            stdin.write("{\"op\":\"ping\",\"requestId\":\"mjvm02-ping\"}\n");
            stdin.flush();
            assertNotNull(stdout.readLine());

            for (int epoch = 1; epoch <= 3; epoch++) {
                Path runDir = dir.resolve("mjvm02-warm-" + epoch);
                Files.createDirectories(runDir);
                stdin.write(buildRunRequest("inv-" + epoch, "inv-" + epoch, runDir, epoch,
                        "wavem.WarmVhInvokerMain", "main", null) + "\n");
                stdin.flush();
                String line = stdout.readLine();
                assertNotNull(line);
                Map<String, Object> reply = RewindRunner.parseJsonObject(line);
                assertEquals(Boolean.TRUE, reply.get("ok"), "epoch " + epoch + ": " + reply);
                @SuppressWarnings("unchecked")
                Map<String, Object> result = (Map<String, Object>) reply.get("result");
                assertEquals("pass", result.get("status"), "epoch " + epoch + ": " + reply);
                assertEquals(Boolean.TRUE, reply.get("reusable"),
                        "Shared loader retirement isolates warm worker process: " + reply);
            }
            stdin.write("{\"op\":\"shutdown\"}\n");
            stdin.flush();
            stdout.readLine();
        }
        assertTrue(proc.waitFor(15, TimeUnit.SECONDS));
        assertEquals(0, proc.exitValue());
        String stderrText = Files.readString(stderrLog, StandardCharsets.UTF_8);
        assertTrue(stderrText.contains("shared loader retired: varhandle_invoker:wavem/WarmVhInvokerMain.x"),
                "Expected shared loader retirement notice in stderr:\n" + stderrText);
    }

    // -------------------------------------------------------------------------
    // 3. M-JVM-03: VarHandle pre-access yield vs post-access HB commit ordering
    // -------------------------------------------------------------------------

    @Test
    void varHandleHbCommitHappensAtomicallyWithRealAccessNotBeforePreAccessYield(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("classes-mjvm03");
        String src = ""
                + "package wavem;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "public class VhMsgPassingTarget {\n"
                + "    private static final VarHandle FLAG_VH;\n"
                + "    static {\n"
                + "        try {\n"
                + "            FLAG_VH = MethodHandles.lookup().findStaticVarHandle(\n"
                + "                    VhMsgPassingTarget.class, \"flag\", int.class);\n"
                + "        } catch (ReflectiveOperationException e) {\n"
                + "            throw new ExceptionInInitializerError(e);\n"
                + "        }\n"
                + "    }\n"
                + "    public static int data = 0;\n"
                + "    public static int flag = 0;\n"
                + "    public static int runReleaseAcquire() throws InterruptedException {\n"
                + "        data = 0;\n"
                + "        flag = 0;\n"
                + "        int[] sawFlag = new int[1];\n"
                + "        Thread writer = new Thread(() -> {\n"
                + "            data = 42;\n"
                + "            FLAG_VH.setRelease(1);\n"
                + "        }, \"vh-writer\");\n"
                + "        Thread reader = new Thread(() -> {\n"
                + "            int v = (int) FLAG_VH.getAcquire();\n"
                + "            int d = data;\n"
                + "            if (v == 1 && d != 42) {\n"
                + "                throw new AssertionError(\"Published data not visible: d=\" + d);\n"
                + "            }\n"
                + "            sawFlag[0] = v;\n"
                + "        }, \"vh-reader\");\n"
                + "        writer.start();\n"
                + "        reader.start();\n"
                + "        writer.join();\n"
                + "        reader.join();\n"
                + "        return sawFlag[0];\n"
                + "    }\n"
                + "    public static int runSpinHandshake() throws InterruptedException {\n"
                + "        data = 0;\n"
                + "        flag = 0;\n"
                + "        int[] out = new int[1];\n"
                + "        Thread writer = new Thread(() -> {\n"
                + "            data = 99;\n"
                + "            FLAG_VH.setRelease(1);\n"
                + "        }, \"vh-spin-writer\");\n"
                + "        Thread reader = new Thread(() -> {\n"
                + "            while ((int) FLAG_VH.getAcquire() == 0) {\n"
                + "            }\n"
                + "            out[0] = data;\n"
                + "        }, \"vh-spin-reader\");\n"
                + "        writer.start();\n"
                + "        reader.start();\n"
                + "        writer.join();\n"
                + "        reader.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("wavem/VhMsgPassingTarget.java", src));

        byte[] raw = Files.readAllBytes(classesDir.resolve("wavem/VhMsgPassingTarget.class"));
        Map<String, byte[]> rawMap = Collections.singletonMap("wavem/VhMsgPassingTarget.class", raw);
        Map<String, byte[]> transMap = new HashMap<>();
        MapResourceClassLoader loader = new MapResourceClassLoader(
                WaveMJvmFixesTest.class.getClassLoader(), rawMap, transMap);
        byte[] transformed = transformWithLoader(loader, "wavem/VhMsgPassingTarget", raw, "full", false, true);
        transMap.put("wavem/VhMsgPassingTarget", transformed);

        // 1) Bytecode check: lambda$runReleaseAcquire$0/1 call onVarHandleAccess BEFORE VarHandle.setRelease/getAcquire,
        //    which run BEFORE varHandleRecordWrite / varHandleMaybeStale*; and RewindVarHandles does NOT call onVarHandleAccess.
        assertVarHandleYieldOrderingInBytecode(transformed);
        assertVarHandleHooksDoNotYield();

        Class<?> cls = Class.forName("wavem.VhMsgPassingTarget", true, loader);
        int sawZero = 0;
        int sawOne = 0;
        for (boolean staleReads : new boolean[] { false, true }) {
            for (RewindScheduler.Strategy strategy : new RewindScheduler.Strategy[] {
                    RewindScheduler.Strategy.RANDOM, RewindScheduler.Strategy.PCT }) {
                for (long seed = 1L; seed <= 30L; seed++) {
                    RewindScheduler.SessionConfig cfg = baseConfig(
                            dir.resolve("mp-" + staleReads + "-" + strategy + "-" + seed), seed);
                    cfg.strategy = strategy;
                    cfg.detectRaces = true;
                    cfg.staleReads = staleReads;
                    int[] observed = new int[1];
                    RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched ->
                            observed[0] = ((Integer) cls.getMethod("runReleaseAcquire").invoke(null)).intValue());
                    assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
                    boolean race = !eventsWithOp(cfg.runDir, "diag.data_race").isEmpty();
                    if (observed[0] == 1) {
                        sawOne++;
                        assertFalse(race, "Reader saw flag==1; setRelease/getAcquire HB must prevent false race (staleReads="
                                + staleReads + ", strategy=" + strategy + ", seed=" + seed + ")");
                    } else {
                        assertEquals(0, observed[0]);
                        sawZero++;
                        assertTrue(race, "Reader saw flag==0; no phantom HB edge may mask data race (staleReads="
                                + staleReads + ", strategy=" + strategy + ", seed=" + seed + ")");
                    }
                }
            }
        }
        assertTrue(sawOne > 0 && sawZero > 0, "Expected both outcomes: sawOne=" + sawOne + ", sawZero=" + sawZero);

        // 2) Spin loop waits on getAcquire without yielding after real read or exhausting step budget
        for (long seed = 1L; seed <= 8L; seed++) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("spin-" + seed), seed);
            cfg.strategy = RewindScheduler.Strategy.RANDOM;
            cfg.detectRaces = true;
            cfg.staleReads = false;
            int[] out = new int[1];
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched ->
                    out[0] = ((Integer) cls.getMethod("runSpinHandshake").invoke(null)).intValue());
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
            assertEquals(99, out[0]);
            assertTrue(eventsWithOp(cfg.runDir, "diag.data_race").isEmpty(),
                    "Spin handshake via setRelease/getAcquire must not report data race (seed=" + seed + ")");
        }
    }

    private static void assertVarHandleYieldOrderingInBytecode(byte[] classBytes) {
        ClassNode cn = new ClassNode();
        new ClassReader(classBytes).accept(cn, 0);
        boolean checkedWriter = false;
        boolean checkedReader = false;
        for (MethodNode mn : cn.methods) {
            int yieldIdx = -1;
            int vhCallIdx = -1;
            int postHookIdx = -1;
            String vhMethod = null;
            for (int i = 0; i < mn.instructions.size(); i++) {
                AbstractInsnNode insn = mn.instructions.get(i);
                if (insn instanceof MethodInsnNode) {
                    MethodInsnNode min = (MethodInsnNode) insn;
                    if ("dev/rewind/rt/RewindHooks".equals(min.owner) && "onVarHandleAccess".equals(min.name)
                            && yieldIdx < 0) {
                        yieldIdx = i;
                    }
                    if ("java/lang/invoke/VarHandle".equals(min.owner)
                            && ("setRelease".equals(min.name) || "getAcquire".equals(min.name))) {
                        if (vhCallIdx < 0) {
                            vhCallIdx = i;
                            vhMethod = min.name;
                        }
                    }
                    if ("dev/rewind/rt/RewindVarHandles".equals(min.owner)
                            && ("varHandleRecordWrite".equals(min.name)
                            || min.name.startsWith("varHandleMaybeStale"))
                            && vhCallIdx >= 0 && postHookIdx < 0) {
                        postHookIdx = i;
                    }
                }
            }
            if (vhMethod != null) {
                assertTrue(yieldIdx >= 0 && yieldIdx < vhCallIdx,
                        "Method " + mn.name + " must invoke onVarHandleAccess before VarHandle." + vhMethod);
                assertTrue(postHookIdx > vhCallIdx,
                        "Method " + mn.name + " must invoke post-access HB hook after VarHandle." + vhMethod);
                if ("setRelease".equals(vhMethod)) {
                    checkedWriter = true;
                }
                if ("getAcquire".equals(vhMethod)) {
                    checkedReader = true;
                }
            }
        }
        assertTrue(checkedWriter && checkedReader, "Both VarHandle writer and reader lambdas must be inspected");
    }

    private static void assertVarHandleHooksDoNotYield() throws IOException {
        try (InputStream in = RewindVarHandles.class.getResourceAsStream("RewindVarHandles.class")) {
            assertNotNull(in);
            ClassNode cn = new ClassNode();
            new ClassReader(in.readAllBytes()).accept(cn, 0);
            for (MethodNode mn : cn.methods) {
                if ("varHandleMaybeStaleObject".equals(mn.name) || "varHandleRecordWrite".equals(mn.name)) {
                    for (int i = 0; i < mn.instructions.size(); i++) {
                        AbstractInsnNode insn = mn.instructions.get(i);
                        if (insn instanceof MethodInsnNode) {
                            MethodInsnNode min = (MethodInsnNode) insn;
                            assertFalse("onVarHandleAccess".equals(min.name),
                                    mn.name + " must not call onVarHandleAccess after real VarHandle op");
                        }
                    }
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // 4. M-JVM-04: Boxed primitive VarHandle.compareAndExchange* witness match
    // -------------------------------------------------------------------------

    @Test
    void boxedPrimitiveVarHandleCompareAndExchangeUsesValueAndRawBitEquality(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-mjvm04");
        String src = ""
                + "package wavem;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "public class BoxedCaeTarget {\n"
                + "    private static final VarHandle INT_VH;\n"
                + "    private static final VarHandle LONG_VH;\n"
                + "    private static final VarHandle FLOAT_VH;\n"
                + "    private static final VarHandle DOUBLE_VH;\n"
                + "    private static final VarHandle SHORT_VH;\n"
                + "    private static final VarHandle CHAR_VH;\n"
                + "    private static final VarHandle BYTE_VH;\n"
                + "    private static final VarHandle BOOL_VH;\n"
                + "    private static final VarHandle REF_INT_VH;\n"
                + "    static {\n"
                + "        try {\n"
                + "            MethodHandles.Lookup l = MethodHandles.lookup();\n"
                + "            INT_VH = l.findStaticVarHandle(BoxedCaeTarget.class, \"iVal\", int.class);\n"
                + "            LONG_VH = l.findStaticVarHandle(BoxedCaeTarget.class, \"lVal\", long.class);\n"
                + "            FLOAT_VH = l.findStaticVarHandle(BoxedCaeTarget.class, \"fVal\", float.class);\n"
                + "            DOUBLE_VH = l.findStaticVarHandle(BoxedCaeTarget.class, \"dVal\", double.class);\n"
                + "            SHORT_VH = l.findStaticVarHandle(BoxedCaeTarget.class, \"sVal\", short.class);\n"
                + "            CHAR_VH = l.findStaticVarHandle(BoxedCaeTarget.class, \"cVal\", char.class);\n"
                + "            BYTE_VH = l.findStaticVarHandle(BoxedCaeTarget.class, \"byVal\", byte.class);\n"
                + "            BOOL_VH = l.findStaticVarHandle(BoxedCaeTarget.class, \"bVal\", boolean.class);\n"
                + "            REF_INT_VH = l.findStaticVarHandle(BoxedCaeTarget.class, \"refIntVal\", Integer.class);\n"
                + "        } catch (ReflectiveOperationException e) {\n"
                + "            throw new ExceptionInInitializerError(e);\n"
                + "        }\n"
                + "    }\n"
                + "    public static volatile int iVal = 0;\n"
                + "    public static volatile long lVal = 0L;\n"
                + "    public static volatile float fVal = 0.0f;\n"
                + "    public static volatile double dVal = 0.0d;\n"
                + "    public static volatile short sVal = 0;\n"
                + "    public static volatile char cVal = 'a';\n"
                + "    public static volatile byte byVal = 0;\n"
                + "    public static volatile boolean bVal = false;\n"
                + "    public static volatile Integer refIntVal = null;\n"
                + "    public static int payload = 0;\n"
                + "    @SuppressWarnings({\"deprecation\", \"removal\"})\n"
                + "    public static boolean boxedIntSuccess() throws Throwable {\n"
                + "        iVal = 1000;\n"
                + "        payload = 0;\n"
                + "        boolean[] saw = new boolean[1];\n"
                + "        Thread pub = new Thread(() -> {\n"
                + "            payload = 42;\n"
                + "            Object prev = (Object) INT_VH.compareAndExchangeRelease(\n"
                + "                    (Object) new Integer(1000), Integer.valueOf(2000));\n"
                + "            if (!Integer.valueOf(1000).equals(prev)) throw new AssertionError(\"prev=\" + prev);\n"
                + "        });\n"
                + "        Thread sub = new Thread(() -> {\n"
                + "            if ((int) INT_VH.getAcquire() == 2000) saw[0] = (payload == 42);\n"
                + "        });\n"
                + "        pub.start(); sub.start(); pub.join(); sub.join();\n"
                + "        return saw[0];\n"
                + "    }\n"
                + "    @SuppressWarnings({\"deprecation\", \"removal\"})\n"
                + "    public static boolean boxedLongSuccess() throws Throwable {\n"
                + "        lVal = 100_000L;\n"
                + "        payload = 0;\n"
                + "        boolean[] saw = new boolean[1];\n"
                + "        Thread pub = new Thread(() -> {\n"
                + "            payload = 43;\n"
                + "            Object prev = (Object) LONG_VH.compareAndExchangeRelease(\n"
                + "                    (Object) new Long(100_000L), Long.valueOf(200_000L));\n"
                + "            if (!Long.valueOf(100_000L).equals(prev)) throw new AssertionError(\"prev=\" + prev);\n"
                + "        });\n"
                + "        Thread sub = new Thread(() -> {\n"
                + "            if ((long) LONG_VH.getAcquire() == 200_000L) saw[0] = (payload == 43);\n"
                + "        });\n"
                + "        pub.start(); sub.start(); pub.join(); sub.join();\n"
                + "        return saw[0];\n"
                + "    }\n"
                + "    public static boolean widenedByteShortAndCharSuccess() throws Throwable {\n"
                + "        byVal = 7;\n"
                + "        sVal = 777;\n"
                + "        cVal = 'x';\n"
                + "        payload = 0;\n"
                + "        boolean[] saw = new boolean[1];\n"
                + "        Thread pub = new Thread(() -> {\n"
                + "            payload = 44;\n"
                + "            int pb = (int) BYTE_VH.compareAndExchangeRelease((byte) 7, (byte) 9);\n"
                + "            int ps = (int) SHORT_VH.compareAndExchangeRelease((short) 777, (short) 888);\n"
                + "            int pc = (int) CHAR_VH.compareAndExchangeRelease('x', 'y');\n"
                + "            if (pb != 7 || ps != 777 || pc != 'x') throw new AssertionError();\n"
                + "        });\n"
                + "        Thread sub = new Thread(() -> {\n"
                + "            if ((byte) BYTE_VH.getAcquire() == 9 && (short) SHORT_VH.getAcquire() == 888\n"
                + "                    && (char) CHAR_VH.getAcquire() == 'y') {\n"
                + "                saw[0] = (payload == 44);\n"
                + "            }\n"
                + "        });\n"
                + "        pub.start(); sub.start(); pub.join(); sub.join();\n"
                + "        return saw[0];\n"
                + "    }\n"
                + "    @SuppressWarnings({\"deprecation\", \"removal\"})\n"
                + "    public static boolean boxedBoolSuccess() throws Throwable {\n"
                + "        bVal = true;\n"
                + "        payload = 0;\n"
                + "        boolean[] saw = new boolean[1];\n"
                + "        Thread pub = new Thread(() -> {\n"
                + "            payload = 45;\n"
                + "            Object prev = (Object) BOOL_VH.compareAndExchangeRelease(\n"
                + "                    (Object) new Boolean(true), Boolean.FALSE);\n"
                + "            if (!Boolean.TRUE.equals(prev)) throw new AssertionError();\n"
                + "        });\n"
                + "        Thread sub = new Thread(() -> {\n"
                + "            if (!(boolean) BOOL_VH.getAcquire()) saw[0] = (payload == 45);\n"
                + "        });\n"
                + "        pub.start(); sub.start(); pub.join(); sub.join();\n"
                + "        return saw[0];\n"
                + "    }\n"
                + "    @SuppressWarnings({\"deprecation\", \"removal\"})\n"
                + "    public static boolean boxedFloatNanSuccess() throws Throwable {\n"
                + "        fVal = Float.NaN;\n"
                + "        payload = 0;\n"
                + "        boolean[] saw = new boolean[1];\n"
                + "        Thread pub = new Thread(() -> {\n"
                + "            payload = 46;\n"
                + "            Object prev = (Object) FLOAT_VH.compareAndExchangeRelease(\n"
                + "                    (Object) new Float(Float.NaN), Float.valueOf(2.0f));\n"
                + "            if (!(prev instanceof Float) || !Float.isNaN((Float) prev)) throw new AssertionError();\n"
                + "        });\n"
                + "        Thread sub = new Thread(() -> {\n"
                + "            if ((float) FLOAT_VH.getAcquire() == 2.0f) saw[0] = (payload == 46);\n"
                + "        });\n"
                + "        pub.start(); sub.start(); pub.join(); sub.join();\n"
                + "        return saw[0];\n"
                + "    }\n"
                + "    public static boolean boxedFloatSignedZeroFailHasNoHb() throws Throwable {\n"
                + "        fVal = +0.0f;\n"
                + "        payload = 0;\n"
                + "        boolean[] saw = new boolean[1];\n"
                + "        Thread pub = new Thread(() -> {\n"
                + "            payload = 47;\n"
                + "            Object prev = (Object) FLOAT_VH.compareAndExchangeRelease(\n"
                + "                    (Object) Float.valueOf(-0.0f), Float.valueOf(3.0f));\n"
                + "            if (Float.floatToRawIntBits((Float) prev) != 0) throw new AssertionError();\n"
                + "        });\n"
                + "        Thread sub = new Thread(() -> {\n"
                + "            float v = (float) FLOAT_VH.getAcquire();\n"
                + "            if (Float.floatToRawIntBits(v) != 0) throw new AssertionError();\n"
                + "            saw[0] = (payload == 47);\n"
                + "        });\n"
                + "        pub.start(); sub.start(); pub.join(); sub.join();\n"
                + "        return saw[0];\n"
                + "    }\n"
                + "    public static boolean boxedFloatNonCanonicalNanMismatchHasNoHb() throws Throwable {\n"
                + "        fVal = Float.intBitsToFloat(0x7fc00001);\n"
                + "        payload = 0;\n"
                + "        boolean[] saw = new boolean[1];\n"
                + "        Thread pub = new Thread(() -> {\n"
                + "            payload = 51;\n"
                + "            Object prev = (Object) FLOAT_VH.compareAndExchangeRelease(\n"
                + "                    (Object) Float.valueOf(Float.NaN), Float.valueOf(3.0f));\n"
                + "            if (Float.floatToRawIntBits((Float) prev) != 0x7fc00001) throw new AssertionError();\n"
                + "        });\n"
                + "        Thread sub = new Thread(() -> {\n"
                + "            float v = (float) FLOAT_VH.getAcquire();\n"
                + "            if (Float.floatToRawIntBits(v) != 0x7fc00001) throw new AssertionError();\n"
                + "            saw[0] = (payload == 51);\n"
                + "        });\n"
                + "        pub.start(); sub.start(); pub.join(); sub.join();\n"
                + "        return saw[0];\n"
                + "    }\n"
                + "    @SuppressWarnings({\"deprecation\", \"removal\"})\n"
                + "    public static boolean boxedDoubleNanSuccess() throws Throwable {\n"
                + "        dVal = Double.NaN;\n"
                + "        payload = 0;\n"
                + "        boolean[] saw = new boolean[1];\n"
                + "        Thread pub = new Thread(() -> {\n"
                + "            payload = 48;\n"
                + "            Object prev = (Object) DOUBLE_VH.compareAndExchangeRelease(\n"
                + "                    (Object) new Double(Double.NaN), Double.valueOf(4.0d));\n"
                + "            if (!(prev instanceof Double) || !Double.isNaN((Double) prev)) throw new AssertionError();\n"
                + "        });\n"
                + "        Thread sub = new Thread(() -> {\n"
                + "            if ((double) DOUBLE_VH.getAcquire() == 4.0d) saw[0] = (payload == 48);\n"
                + "        });\n"
                + "        pub.start(); sub.start(); pub.join(); sub.join();\n"
                + "        return saw[0];\n"
                + "    }\n"
                + "    public static boolean boxedDoubleSignedZeroFailHasNoHb() throws Throwable {\n"
                + "        dVal = +0.0d;\n"
                + "        payload = 0;\n"
                + "        boolean[] saw = new boolean[1];\n"
                + "        Thread pub = new Thread(() -> {\n"
                + "            payload = 49;\n"
                + "            Object prev = (Object) DOUBLE_VH.compareAndExchangeRelease(\n"
                + "                    (Object) Double.valueOf(-0.0d), Double.valueOf(5.0d));\n"
                + "            if (Double.doubleToRawLongBits((Double) prev) != 0L) throw new AssertionError();\n"
                + "        });\n"
                + "        Thread sub = new Thread(() -> {\n"
                + "            double v = (double) DOUBLE_VH.getAcquire();\n"
                + "            if (Double.doubleToRawLongBits(v) != 0L) throw new AssertionError();\n"
                + "            saw[0] = (payload == 49);\n"
                + "        });\n"
                + "        pub.start(); sub.start(); pub.join(); sub.join();\n"
                + "        return saw[0];\n"
                + "    }\n"
                + "    @SuppressWarnings({\"deprecation\", \"removal\"})\n"
                + "    public static boolean referenceIntegerIdentityMismatchHasNoHb() throws Throwable {\n"
                + "        refIntVal = new Integer(1000);\n"
                + "        payload = 0;\n"
                + "        boolean[] saw = new boolean[1];\n"
                + "        Thread pub = new Thread(() -> {\n"
                + "            payload = 50;\n"
                + "            Object prev = REF_INT_VH.compareAndExchangeRelease(\n"
                + "                    new Integer(1000), Integer.valueOf(2000));\n"
                + "            if (Integer.valueOf(2000).equals(prev)) throw new AssertionError();\n"
                + "        });\n"
                + "        Thread sub = new Thread(() -> {\n"
                + "            Integer v = (Integer) REF_INT_VH.getAcquire();\n"
                + "            if (v.intValue() != 1000) throw new AssertionError();\n"
                + "            saw[0] = (payload == 50);\n"
                + "        });\n"
                + "        pub.start(); sub.start(); pub.join(); sub.join();\n"
                + "        return saw[0];\n"
                + "    }\n"
                + "}\n";

        compileSources(classesDir, Collections.singletonMap("wavem/BoxedCaeTarget.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[] { "wavem/BoxedCaeTarget" }, "full", false, false);
        Class<?> targetCls = Class.forName("wavem.BoxedCaeTarget", true, loader);

        // Positive boxed/widened primitives MUST publish HB (zero diag.data_race when observed)
        for (String method : new String[] {
                "boxedIntSuccess", "boxedLongSuccess", "widenedByteShortAndCharSuccess",
                "boxedBoolSuccess", "boxedFloatNanSuccess", "boxedDoubleNanSuccess"
        }) {
            int observed = 0;
            for (long seed = 1L; seed <= 12L; seed++) {
                RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve(method + "-" + seed), seed);
                cfg.detectRaces = true;
                cfg.staleReads = false;
                boolean[] saw = new boolean[1];
                RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched ->
                        saw[0] = Boolean.TRUE.equals(targetCls.getMethod(method).invoke(null)));
                assertEquals("pass", res.status, method + " seed " + seed + ": " + res.failure);
                if (saw[0]) {
                    observed++;
                    assertTrue(eventsWithOp(cfg.runDir, "diag.data_race").isEmpty(),
                            method + " succeeded and must establish release HB (seed " + seed + ")");
                }
            }
            assertTrue(observed > 0, method + " never observed publication across 12 seeds");
        }

        // Negative cases: signed-zero mismatch and distinct reference Integer MUST NOT publish HB
        for (String method : new String[] {
                "boxedFloatSignedZeroFailHasNoHb",
                "boxedFloatNonCanonicalNanMismatchHasNoHb",
                "boxedDoubleSignedZeroFailHasNoHb",
                "referenceIntegerIdentityMismatchHasNoHb"
        }) {
            int raced = 0;
            for (long seed = 1L; seed <= 12L; seed++) {
                RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve(method + "-" + seed), seed);
                cfg.detectRaces = true;
                cfg.staleReads = false;
                boolean[] saw = new boolean[1];
                RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched ->
                        saw[0] = Boolean.TRUE.equals(targetCls.getMethod(method).invoke(null)));
                assertEquals("pass", res.status, method + " seed " + seed + ": " + res.failure);
                if (saw[0]) {
                    raced++;
                    assertFalse(eventsWithOp(cfg.runDir, "diag.data_race").isEmpty(),
                            method + " failed in JVM so MUST NOT emit phantom release HB (seed " + seed + ")");
                }
            }
            assertTrue(raced > 0, method + " never exercised concurrent payload read across 12 seeds");
        }
    }

    // -------------------------------------------------------------------------
    // 5. M-JVM-05: StateSnapshot preserves lossless Locale comparison
    // -------------------------------------------------------------------------

    @Test
    @SuppressWarnings("deprecation")
    void stateSnapshotDetectsLocalesWithCollidingLanguageTags() {
        Locale rootVariantUnderscore = new Locale("", "", "_");
        Locale nynorskLegacy = new Locale("no", "NO", "NY");
        Locale nynorskCanonical = new Locale("nn", "NO");

        // Confirm these locales actually collide under toLanguageTag() in this JDK!
        assertEquals(Locale.ROOT.toLanguageTag(), rootVariantUnderscore.toLanguageTag(), "und");
        assertNotEquals(Locale.ROOT, rootVariantUnderscore);
        assertEquals(nynorskCanonical.toLanguageTag(), nynorskLegacy.toLanguageTag(), "nn-NO");
        assertNotEquals(nynorskCanonical, nynorskLegacy);

        // Default Locale
        Locale.setDefault(Locale.ROOT);
        StateSnapshot rootSnap = StateSnapshot.capture(null);
        Locale.setDefault(rootVariantUnderscore);
        StateSnapshot fooSnap = StateSnapshot.capture(null);
        String defaultDiff = rootSnap.diff(fooSnap);
        assertNotNull(defaultDiff, "Locales with colliding toLanguageTag() must still differ in StateSnapshot");
        assertTrue(defaultDiff.contains("locale="), "Unexpected diff: " + defaultDiff);

        // Category.FORMAT and Category.DISPLAY independently
        Locale.setDefault(nynorskCanonical);
        StateSnapshot nnSnap = StateSnapshot.capture(null);

        Locale.setDefault(Locale.Category.FORMAT, nynorskLegacy);
        StateSnapshot nnFormatDiffSnap = StateSnapshot.capture(null);
        String formatDiff = nnSnap.diff(nnFormatDiffSnap);
        assertNotNull(formatDiff, "Category.FORMAT variant difference must be detected");
        assertTrue(formatDiff.contains("locale.format="), "Unexpected diff: " + formatDiff);
        assertFalse(formatDiff.contains("locale.display="), "Unexpected diff: " + formatDiff);

        Locale.setDefault(Locale.Category.FORMAT, nynorskCanonical);
        Locale.setDefault(Locale.Category.DISPLAY, nynorskLegacy);
        StateSnapshot nnDisplayDiffSnap = StateSnapshot.capture(null);
        String displayDiff = nnSnap.diff(nnDisplayDiffSnap);
        assertNotNull(displayDiff, "Category.DISPLAY variant difference must be detected");
        assertTrue(displayDiff.contains("locale.display="), "Unexpected diff: " + displayDiff);
        assertFalse(displayDiff.contains("locale.format="), "Unexpected diff: " + displayDiff);
    }

    // -------------------------------------------------------------------------
    // 6. M-JVM-06: StateSnapshot and RewindRunner defensive TimeZone + hasSameRules
    // -------------------------------------------------------------------------

    @Test
    void stateSnapshotAndWarmRunnerDetectAndIsolateInPlaceTimeZoneRuleMutations(@TempDir Path dir)
            throws Throwable {
        // 1) StateSnapshot detects same-ID rawOffset change, same-offset DST rule change,
        //    and takes a defensive clone so caller mutations cannot corrupt the captured baseline
        SimpleTimeZone mutTz = new SimpleTimeZone(0, "UTC");
        TimeZone.setDefault(mutTz);
        StateSnapshot before = StateSnapshot.capture(null);
        mutTz.setRawOffset(9_999_000);
        assertEquals(0, before.timeZone.getRawOffset(),
                "StateSnapshot must store a defensive clone so later in-place mutations cannot corrupt baseline");

        TimeZone.setDefault(new SimpleTimeZone(3_600_000, "UTC"));
        StateSnapshot offsetAfter = StateSnapshot.capture(null);
        assertEquals(before.timeZoneId, offsetAfter.timeZoneId);
        String offsetDiff = before.diff(offsetAfter);
        assertNotNull(offsetDiff, "Same-ID TimeZone rawOffset mutation must be detected");
        assertTrue(offsetDiff.contains("timezone=UTC(offset=0->3600000)"), "Unexpected diff: " + offsetDiff);

        // Same ID "UTC" and same rawOffset 0, mutate only DST rules
        SimpleTimeZone dstRulesTz = new SimpleTimeZone(
                0, "UTC",
                java.util.Calendar.MARCH, 1, java.util.Calendar.SUNDAY, 7_200_000,
                java.util.Calendar.NOVEMBER, 1, java.util.Calendar.SUNDAY, 7_200_000);
        TimeZone.setDefault(dstRulesTz);
        StateSnapshot rulesAfter = StateSnapshot.capture(null);
        assertFalse(before.timeZone.hasSameRules(rulesAfter.timeZone));
        String rulesDiff = before.diff(rulesAfter);
        assertNotNull(rulesDiff, "Same-ID TimeZone DST rule mutation must be detected");
        assertTrue(rulesDiff.contains("timezone=UTC(rules changed)"), "Unexpected diff: " + rulesDiff);

        // 2) End-to-end warm server isolates same-ID TimeZone rule mutations between epochs
        Path classesDir = dir.resolve("classes-mjvm06");
        String tzMainSrc = ""
                + "package wavem;\n"
                + "import java.util.SimpleTimeZone;\n"
                + "import java.util.TimeZone;\n"
                + "public class WarmTzLeakMain {\n"
                + "    public static void main(String[] args) {\n"
                + "        TimeZone cur = TimeZone.getDefault();\n"
                + "        if (\"mutate\".equals(args.length > 0 ? args[0] : \"\")) {\n"
                + "            SimpleTimeZone forged = new SimpleTimeZone(cur.getRawOffset() + 3_600_000, cur.getID());\n"
                + "            TimeZone.setDefault(forged);\n"
                + "            forged.setRawOffset(cur.getRawOffset() + 7_200_000);\n"
                + "            return;\n"
                + "        }\n"
                + "        if (!\"verify\".equals(args.length > 0 ? args[0] : \"\")) {\n"
                + "            throw new AssertionError(\"Unexpected args\");\n"
                + "        }\n"
                + "        TimeZone expected = TimeZone.getTimeZone(cur.getID());\n"
                + "        if (cur.getRawOffset() != expected.getRawOffset() || !cur.hasSameRules(expected)) {\n"
                + "            throw new AssertionError(\"Leaked same-ID TimeZone rules: offset=\"\n"
                + "                    + cur.getRawOffset() + \" vs \" + expected.getRawOffset());\n"
                + "        }\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("wavem/WarmTzLeakMain.java", tzMainSrc));

        Process proc = startWarmServer(dir, classesDir, false, dir.resolve("mjvm06-stderr.log"), 5_000L);
        try (BufferedWriter stdin = new BufferedWriter(new OutputStreamWriter(proc.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {
            stdin.write("{\"op\":\"ping\",\"requestId\":\"mjvm06-ping\"}\n");
            stdin.flush();
            assertNotNull(stdout.readLine());

            // Run 1 mutates default TimeZone keeping same ID but shifting offset in place
            Path run1Dir = dir.resolve("mjvm06-warm-1");
            Files.createDirectories(run1Dir);
            stdin.write(buildRunRequest("tz-1", "tz-1", run1Dir, 1L,
                    "wavem.WarmTzLeakMain mutate", "main", null) + "\n");
            stdin.flush();
            Map<String, Object> reply1 = RewindRunner.parseJsonObject(stdout.readLine());
            assertEquals(Boolean.TRUE, reply1.get("ok"), "run 1: " + reply1);
            @SuppressWarnings("unchecked")
            Map<String, Object> res1 = (Map<String, Object>) reply1.get("result");
            assertEquals("pass", res1.get("status"), "run 1: " + reply1);

            // Run 2 verifies original TimeZone rules were cleanly restored via defensive clone
            Path run2Dir = dir.resolve("mjvm06-warm-2");
            Files.createDirectories(run2Dir);
            stdin.write(buildRunRequest("tz-2", "tz-2", run2Dir, 2L,
                    "wavem.WarmTzLeakMain verify", "main", null) + "\n");
            stdin.flush();
            Map<String, Object> reply2 = RewindRunner.parseJsonObject(stdout.readLine());
            assertEquals(Boolean.TRUE, reply2.get("ok"), "run 2: " + reply2);
            @SuppressWarnings("unchecked")
            Map<String, Object> res2 = (Map<String, Object>) reply2.get("result");
            assertEquals("pass", res2.get("status"), "run 2 must see restored TimeZone rules: " + reply2);

            stdin.write("{\"op\":\"shutdown\"}\n");
            stdin.flush();
            stdout.readLine();
        }
        assertTrue(proc.waitFor(15, TimeUnit.SECONDS));
        assertEquals(0, proc.exitValue());
    }

    // ---- helpers ----

    private static ClassLoader loadTransformedClasses(
            Path classesDir,
            String[] internalNames,
            String granularity,
            boolean staticUndoLog,
            boolean staleReads
    ) throws IOException {
        Map<String, byte[]> rawMap = new HashMap<>();
        Map<String, byte[]> transMap = new HashMap<>();
        MapResourceClassLoader loader = new MapResourceClassLoader(
                WaveMJvmFixesTest.class.getClassLoader(), rawMap, transMap);
        for (String internal : internalNames) {
            rawMap.put(internal + ".class", Files.readAllBytes(classesDir.resolve(internal + ".class")));
        }
        for (String internal : internalNames) {
            transMap.put(internal, transformWithLoader(
                    loader, internal, rawMap.get(internal + ".class"), granularity, staticUndoLog, staleReads));
        }
        return loader;
    }

    private static List<CanonicalEvent> eventsWithOp(Path runDir, String op) throws Exception {
        List<CanonicalEvent> out = new ArrayList<>();
        for (CanonicalEvent ev : EventLog.readAll(runDir.resolve("events.jsonl"))) {
            if (op.equals(ev.op)) {
                out.add(ev);
            }
        }
        return out;
    }

    private static byte[] transformWithLoader(
            ClassLoader loader,
            String internalName,
            byte[] rawBytes,
            String granularity,
            boolean staticUndoLog,
            boolean staleReads
    ) {
        String oldUndo = System.setProperty("rewind.staticUndoLog", Boolean.toString(staticUndoLog));
        String oldGran = System.setProperty("rewind.granularity", granularity);
        String oldStale = System.setProperty("rewind.staleReads", Boolean.toString(staleReads));
        String oldCache = System.setProperty("rewind.bytecodeCache", "false");
        try {
            byte[] transformed = new RewindClassTransformer(Collections.emptySet(), "", "")
                    .transform(loader, internalName, null, null, rawBytes);
            return transformed != null ? transformed : rawBytes;
        } finally {
            restoreProp("rewind.staticUndoLog", oldUndo);
            restoreProp("rewind.granularity", oldGran);
            restoreProp("rewind.staleReads", oldStale);
            restoreProp("rewind.bytecodeCache", oldCache);
        }
    }

    private static void restoreProp(String key, String prev) {
        if (prev == null) {
            System.clearProperty(key);
        } else {
            System.setProperty(key, prev);
        }
    }

    private static Process startWarmServer(
            Path tempDir, Path classesDir, boolean staticUndoLog, Path stderrLog, long teardownJoinMs)
            throws Exception {
        Path agentJar = packageCurrentClassesAgentJar(tempDir);
        String cp = classesDir.toAbsolutePath() + File.pathSeparator + System.getProperty("java.class.path");
        String javaExe = Path.of(System.getProperty("java.home"), "bin", "java").toString();

        List<String> cmd = new ArrayList<>();
        cmd.add(javaExe);
        cmd.add("-XX:+UseSerialGC");
        cmd.add("-XX:-UsePerfData");
        if (staticUndoLog) {
            cmd.add("-Drewind.staticUndoLog=true");
        }
        if (teardownJoinMs >= 0L) {
            cmd.add("-Drewind.teardownJoinMs=" + teardownJoinMs);
        }
        cmd.add("-javaagent:" + agentJar.toAbsolutePath());
        cmd.add("-cp");
        cmd.add(cp);
        cmd.add("dev.rewind.agent.RewindRunner");
        cmd.add("--server");

        ProcessBuilder pb = new ProcessBuilder(cmd);
        pb.redirectError(stderrLog.toFile());
        pb.environment().put("REWIND_HOME", tempDir.resolve("warm-home").toAbsolutePath().toString());
        pb.environment().put("REWIND_PARENT_PID", Long.toString(ProcessHandle.current().pid()));
        return pb.start();
    }

    private static String buildRunRequest(
            String requestId,
            String runId,
            Path runDir,
            long seed,
            String target,
            String targetKind,
            String extraConfigFields) {
        return "{"
                + "\"op\":\"run\","
                + "\"requestId\":\"" + escapeJson(requestId) + "\","
                + "\"config\":{"
                + "\"runId\":\"" + escapeJson(runId) + "\","
                + "\"runDir\":\"" + escapeJson(runDir.toAbsolutePath().toString()) + "\","
                + "\"mode\":\"run\",\"strategy\":\"pct\",\"seed\":" + seed + ",\"depth\":3,\"maxSteps\":5000,"
                + "\"target\":\"" + escapeJson(target) + "\",\"targetKind\":\"" + escapeJson(targetKind) + "\""
                + (extraConfigFields != null ? extraConfigFields : "")
                + "},\"env\":{}}";
    }

    private static void compileSources(Path outputDir, Map<String, String> relPathToSource) throws IOException {
        Files.createDirectories(outputDir);
        List<Path> files = new ArrayList<>();
        for (Map.Entry<String, String> entry : relPathToSource.entrySet()) {
            Path p = outputDir.resolve(entry.getKey());
            Files.createDirectories(p.getParent());
            Files.writeString(p, entry.getValue(), StandardCharsets.UTF_8);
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
                    fm,
                    null,
                    List.of("-cp", System.getProperty("java.class.path"), "-d", outputDir.toString()),
                    null,
                    units).call();
            assertTrue(Boolean.TRUE.equals(ok), "Compilation failed:\n" + errBuf.toString(StandardCharsets.UTF_8));
        }
    }

    private static Path packageCurrentClassesAgentJar(Path tempDir) throws Exception {
        URI mainLoc = RewindAgent.class.getProtectionDomain().getCodeSource().getLocation().toURI();
        Path classesDir = Path.of(mainLoc);
        if (Files.isRegularFile(classesDir)) {
            return classesDir;
        }
        Path jarPath = tempDir.resolve("rewind-agent-wavem.jar");
        Manifest manifest = new Manifest();
        Attributes attrs = manifest.getMainAttributes();
        attrs.put(Attributes.Name.MANIFEST_VERSION, "1.0");
        attrs.put(new Attributes.Name("Premain-Class"), "dev.rewind.agent.RewindAgent");
        attrs.put(new Attributes.Name("Can-Redefine-Classes"), "false");
        attrs.put(new Attributes.Name("Can-Retransform-Classes"), "false");
        attrs.put(new Attributes.Name("Multi-Release"), "true");
        try (JarOutputStream jos = new JarOutputStream(Files.newOutputStream(jarPath), manifest)) {
            try (Stream<Path> walk = Files.walk(classesDir)) {
                for (Path file : walk.filter(Files::isRegularFile).sorted().toList()) {
                    String entryName = classesDir.relativize(file).toString().replace('\\', '/');
                    jos.putNextEntry(new JarEntry(entryName));
                    jos.write(Files.readAllBytes(file));
                    jos.closeEntry();
                }
            }
            for (String ver : new String[]{"9", "11"}) {
                Path verDir = classesDir.resolveSibling("java" + ver);
                if (Files.isDirectory(verDir)) {
                    try (Stream<Path> walkVer = Files.walk(verDir)) {
                        for (Path file : walkVer.filter(Files::isRegularFile).sorted().toList()) {
                            String entryName = "META-INF/versions/" + ver + "/"
                                    + verDir.relativize(file).toString().replace('\\', '/');
                            jos.putNextEntry(new JarEntry(entryName));
                            jos.write(Files.readAllBytes(file));
                            jos.closeEntry();
                        }
                    }
                }
            }
        }
        return jarPath;
    }

    private static String escapeJson(String s) {
        return s.replace("\\", "\\\\").replace("\"", "\\\"");
    }
}
