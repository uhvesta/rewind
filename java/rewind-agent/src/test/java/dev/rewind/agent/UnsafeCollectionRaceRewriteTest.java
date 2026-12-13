package dev.rewind.agent;

import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindThread;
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

import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.ConcurrentModificationException;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Vector;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.BiFunction;
import java.util.function.Consumer;
import java.util.function.IntConsumer;
import java.util.stream.IntStream;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertTrue;

/**
 * F-SYNC-77: Verifies bytecode call-site and method-reference rewriting for unsynchronized
 * collection/map mutations and escaping StringBuilder appends, CME exposure under RewindScheduler,
 * and zero false positives on synchronized/concurrent controls.
 */
@Timeout(value = 60, unit = TimeUnit.SECONDS)
public class UnsafeCollectionRaceRewriteTest {

    private static final String FILE = "UnsafeCollectionRaceRewriteTest.java";
    private static final String HOOKS_OWNER = "dev/rewind/rt/RewindHooks";
    private static final String COLLECTION_HOOKS_OWNER = "dev/rewind/rt/RewindCollectionHooks";

    @FunctionalInterface
    private interface SessionBody {
        void run() throws Throwable;
    }

    private static RewindScheduler.SessionResult runSession(
            Path runDir, long seed, RewindScheduler.Strategy strategy, SessionBody body) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.strategy = strategy;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run();
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static byte[] generateSampleClassBytes(String internalName) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V11, Opcodes.ACC_PUBLIC | Opcodes.ACC_FINAL, internalName, null, "java/lang/Object", null);
        cw.visitSource("UnsafeCollectionSample.java", null);

        emitStaticCall(cw, "addArrayList", "(Ljava/util/ArrayList;Ljava/lang/Object;)Z",
                Opcodes.INVOKEVIRTUAL, "java/util/ArrayList", "add", "(Ljava/lang/Object;)Z",
                Opcodes.IRETURN, Opcodes.ALOAD, Opcodes.ALOAD);

        emitStaticCall(cw, "addList", "(Ljava/util/List;Ljava/lang/Object;)Z",
                Opcodes.INVOKEINTERFACE, "java/util/List", "add", "(Ljava/lang/Object;)Z",
                Opcodes.IRETURN, Opcodes.ALOAD, Opcodes.ALOAD);

        emitStaticCall(cw, "mergeHashMap",
                "(Ljava/util/HashMap;Ljava/lang/Object;Ljava/lang/Object;Ljava/util/function/BiFunction;)Ljava/lang/Object;",
                Opcodes.INVOKEVIRTUAL, "java/util/HashMap", "merge",
                "(Ljava/lang/Object;Ljava/lang/Object;Ljava/util/function/BiFunction;)Ljava/lang/Object;",
                Opcodes.ARETURN, Opcodes.ALOAD, Opcodes.ALOAD, Opcodes.ALOAD, Opcodes.ALOAD);

        emitStaticCall(cw, "mergeMap",
                "(Ljava/util/Map;Ljava/lang/Object;Ljava/lang/Object;Ljava/util/function/BiFunction;)Ljava/lang/Object;",
                Opcodes.INVOKEINTERFACE, "java/util/Map", "merge",
                "(Ljava/lang/Object;Ljava/lang/Object;Ljava/util/function/BiFunction;)Ljava/lang/Object;",
                Opcodes.ARETURN, Opcodes.ALOAD, Opcodes.ALOAD, Opcodes.ALOAD, Opcodes.ALOAD);

        emitStaticCall(cw, "putMap",
                "(Ljava/util/Map;Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
                Opcodes.INVOKEINTERFACE, "java/util/Map", "put",
                "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
                Opcodes.ARETURN, Opcodes.ALOAD, Opcodes.ALOAD, Opcodes.ALOAD);

        emitStaticCall(cw, "appendSbStr",
                "(Ljava/lang/StringBuilder;Ljava/lang/String;)Ljava/lang/StringBuilder;",
                Opcodes.INVOKEVIRTUAL, "java/lang/StringBuilder", "append",
                "(Ljava/lang/String;)Ljava/lang/StringBuilder;",
                Opcodes.ARETURN, Opcodes.ALOAD, Opcodes.ALOAD);

        emitStaticCall(cw, "appendSbChar",
                "(Ljava/lang/StringBuilder;C)Ljava/lang/StringBuilder;",
                Opcodes.INVOKEVIRTUAL, "java/lang/StringBuilder", "append",
                "(C)Ljava/lang/StringBuilder;",
                Opcodes.ARETURN, Opcodes.ALOAD, Opcodes.ILOAD);

        emitStaticCall(cw, "appendSbInt",
                "(Ljava/lang/StringBuilder;I)Ljava/lang/StringBuilder;",
                Opcodes.INVOKEVIRTUAL, "java/lang/StringBuilder", "append",
                "(I)Ljava/lang/StringBuilder;",
                Opcodes.ARETURN, Opcodes.ALOAD, Opcodes.ILOAD);

        emitStaticCall(cw, "appendSbObj",
                "(Ljava/lang/StringBuilder;Ljava/lang/Object;)Ljava/lang/StringBuilder;",
                Opcodes.INVOKEVIRTUAL, "java/lang/StringBuilder", "append",
                "(Ljava/lang/Object;)Ljava/lang/StringBuilder;",
                Opcodes.ARETURN, Opcodes.ALOAD, Opcodes.ALOAD);

        // Local non-escaping StringBuilder: new StringBuilder().append(a).append(b).toString()
        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "localSbConcat", "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;", null, null);
        mv.visitCode();
        mv.visitTypeInsn(Opcodes.NEW, "java/lang/StringBuilder");
        mv.visitInsn(Opcodes.DUP);
        mv.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/StringBuilder", "<init>", "()V", false);
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/StringBuilder", "append",
                "(Ljava/lang/String;)Ljava/lang/StringBuilder;", false);
        mv.visitVarInsn(Opcodes.ALOAD, 1);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/StringBuilder", "append",
                "(Ljava/lang/String;)Ljava/lang/StringBuilder;", false);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/StringBuilder", "toString",
                "()Ljava/lang/String;", false);
        mv.visitInsn(Opcodes.ARETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }

    private static void emitStaticCall(
            ClassWriter cw,
            String name,
            String desc,
            int opcode,
            String owner,
            String targetName,
            String targetDesc,
            int returnOpcode,
            int... loadOpcodes) {
        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, name, desc, null, null);
        mv.visitCode();
        for (int i = 0; i < loadOpcodes.length; i++) {
            mv.visitVarInsn(loadOpcodes[i], i);
        }
        mv.visitMethodInsn(opcode, owner, targetName, targetDesc, opcode == Opcodes.INVOKEINTERFACE);
        mv.visitInsn(returnOpcode);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
    }

    private static byte[] transformBytes(String internalName, byte[] rawBytes) {
        ClassLoader loader = UnsafeCollectionRaceRewriteTest.class.getClassLoader();
        byte[] transformed = new RewindClassTransformer().transform(loader, internalName, null, null, rawBytes);
        assertNotNull(transformed, "RewindClassTransformer must transform " + internalName);
        return transformed;
    }

    private static Class<?> defineAndVerify(String binaryName, byte[] bytes) throws Exception {
        ClassLoader cl = new ClassLoader(UnsafeCollectionRaceRewriteTest.class.getClassLoader()) {
            @Override
            protected Class<?> findClass(String name) throws ClassNotFoundException {
                if (name.equals(binaryName)) {
                    return defineClass(name, bytes, 0, bytes.length);
                }
                throw new ClassNotFoundException(name);
            }
        };
        return Class.forName(binaryName, true, cl);
    }

    private static ClassNode parseClassNode(byte[] bytes) {
        ClassNode cn = new ClassNode();
        new ClassReader(bytes).accept(cn, 0);
        return cn;
    }

    private static MethodNode findMethod(ClassNode cn, String name) {
        for (MethodNode mn : cn.methods) {
            if (name.equals(mn.name)) {
                return mn;
            }
        }
        throw new AssertionError("Missing method " + name + " in " + cn.name);
    }

    private static List<String> calledTargets(MethodNode mn) {
        List<String> calls = new ArrayList<>();
        for (AbstractInsnNode insn = mn.instructions.getFirst(); insn != null; insn = insn.getNext()) {
            if (insn instanceof MethodInsnNode) {
                MethodInsnNode min = (MethodInsnNode) insn;
                calls.add(min.owner + "." + min.name);
            }
        }
        return calls;
    }

    private static Object invokeStatic(Method m, Object... args) {
        try {
            return m.invoke(null, args);
        } catch (InvocationTargetException e) {
            Throwable cause = e.getCause();
            if (cause instanceof RuntimeException) {
                throw (RuntimeException) cause;
            }
            if (cause instanceof Error) {
                throw (Error) cause;
            }
            throw new RuntimeException(cause);
        } catch (IllegalAccessException e) {
            throw new AssertionError(e);
        }
    }

    @Test
    void bytecodeRewritesCollectionAddMapMergePutAndStringBuilderAppend() throws Exception {
        String binName = "dev.rewind.testgen.UnsafeCollectionSample";
        String intName = binName.replace('.', '/');
        byte[] rawBytes = generateSampleClassBytes(intName);
        byte[] transformed = transformBytes(intName, rawBytes);

        ClassNode cn = parseClassNode(transformed);
        assertTrue(calledTargets(findMethod(cn, "addArrayList")).contains(HOOKS_OWNER + ".unsafeCollectionAdd"));

        List<String> addListCalls = calledTargets(findMethod(cn, "addList"));
        assertTrue(addListCalls.contains(HOOKS_OWNER + ".unsafeCollectionAdd"), "addList calls: " + addListCalls);
        assertTrue(addListCalls.contains(COLLECTION_HOOKS_OWNER + ".collectionAdd"),
                "addList calls: " + addListCalls);

        assertTrue(calledTargets(findMethod(cn, "mergeHashMap")).contains(HOOKS_OWNER + ".unsafeMapMerge"));

        List<String> mergeMapCalls = calledTargets(findMethod(cn, "mergeMap"));
        assertTrue(mergeMapCalls.contains(HOOKS_OWNER + ".unsafeMapMerge"), "mergeMap calls: " + mergeMapCalls);
        assertTrue(mergeMapCalls.contains(COLLECTION_HOOKS_OWNER + ".mapMerge"),
                "mergeMap calls: " + mergeMapCalls);

        assertTrue(calledTargets(findMethod(cn, "putMap")).contains(HOOKS_OWNER + ".mapPut"));
        assertTrue(calledTargets(findMethod(cn, "appendSbStr")).contains(HOOKS_OWNER + ".unsafeStringBuilderAppend"));
        assertTrue(calledTargets(findMethod(cn, "appendSbChar")).contains(HOOKS_OWNER + ".unsafeStringBuilderAppend"));
        assertTrue(calledTargets(findMethod(cn, "appendSbInt")).contains(HOOKS_OWNER + ".unsafeStringBuilderAppend"));
        assertTrue(calledTargets(findMethod(cn, "appendSbObj")).contains(HOOKS_OWNER + ".unsafeStringBuilderAppend"));

        List<String> localSbCalls = calledTargets(findMethod(cn, "localSbConcat"));
        assertFalse(localSbCalls.contains(HOOKS_OWNER + ".unsafeStringBuilderAppend"),
                "non-escaping local StringBuilder must not be rewritten: " + localSbCalls);

        Class<?> sample = defineAndVerify(binName, transformed);
        Method addArrayList = sample.getMethod("addArrayList", ArrayList.class, Object.class);
        Method addList = sample.getMethod("addList", List.class, Object.class);
        Method mergeHashMap = sample.getMethod("mergeHashMap", HashMap.class, Object.class, Object.class,
                BiFunction.class);
        Method mergeMap = sample.getMethod("mergeMap", Map.class, Object.class, Object.class, BiFunction.class);
        Method putMap = sample.getMethod("putMap", Map.class, Object.class, Object.class);
        Method appendSbStr = sample.getMethod("appendSbStr", StringBuilder.class, String.class);
        Method appendSbChar = sample.getMethod("appendSbChar", StringBuilder.class, char.class);
        Method appendSbInt = sample.getMethod("appendSbInt", StringBuilder.class, int.class);
        Method appendSbObj = sample.getMethod("appendSbObj", StringBuilder.class, Object.class);
        Method localSbConcat = sample.getMethod("localSbConcat", String.class, String.class);

        ArrayList<Object> arrayList = new ArrayList<>();
        assertEquals(Boolean.TRUE, invokeStatic(addArrayList, arrayList, "a"));
        assertEquals(List.of("a"), arrayList);

        List<Object> plainList = new ArrayList<>();
        assertEquals(Boolean.TRUE, invokeStatic(addList, plainList, "x"));
        assertEquals(List.of("x"), plainList);

        List<Object> syncList = Collections.synchronizedList(new ArrayList<>());
        assertEquals(Boolean.TRUE, invokeStatic(addList, syncList, "y"));
        assertEquals(List.of("y"), syncList);

        List<Object> vector = new Vector<>();
        assertEquals(Boolean.TRUE, invokeStatic(addList, vector, "z"));
        assertEquals(List.of("z"), vector);

        BiFunction<Object, Object, Object> sumFn = (a, b) -> ((Integer) a) + ((Integer) b);

        HashMap<Object, Object> hashMap = new HashMap<>();
        hashMap.put("k", 2);
        assertEquals(5, invokeStatic(mergeHashMap, hashMap, "k", 3, sumFn));
        assertEquals(5, hashMap.get("k"));

        Map<Object, Object> mHashMap = new HashMap<>();
        mHashMap.put("k", 1);
        assertEquals(5, invokeStatic(mergeMap, mHashMap, "k", 4, sumFn));
        assertEquals(5, mHashMap.get("k"));

        Map<Object, Object> mChm = new ConcurrentHashMap<>();
        mChm.put("k", 2);
        assertEquals(8, invokeStatic(mergeMap, mChm, "k", 6, sumFn));
        assertEquals(8, mChm.get("k"));

        Map<Object, Object> mSync = Collections.synchronizedMap(new HashMap<>());
        mSync.put("k", 3);
        assertEquals(10, invokeStatic(mergeMap, mSync, "k", 7, sumFn));
        assertEquals(10, mSync.get("k"));

        Map<Object, Object> pMap = new HashMap<>();
        assertNull(invokeStatic(putMap, pMap, "k", "v1"));
        assertEquals("v1", invokeStatic(putMap, pMap, "k", "v2"));
        assertEquals("v2", pMap.get("k"));

        StringBuilder sb = new StringBuilder();
        assertSame(sb, invokeStatic(appendSbStr, sb, "ab"));
        assertSame(sb, invokeStatic(appendSbChar, sb, 'c'));
        assertSame(sb, invokeStatic(appendSbInt, sb, 42));
        assertSame(sb, invokeStatic(appendSbObj, sb, Boolean.TRUE));
        assertEquals("abc42true", sb.toString());

        assertEquals("hi!", invokeStatic(localSbConcat, "hi", "!"));
    }

    @Test
    void plainThreadTransformedArrayListHashMapAndStringBuilderExposeCme(@TempDir Path dir) throws Exception {
        String binName = "dev.rewind.testgen.UnsafeCollectionRaceSample2";
        String intName = binName.replace('.', '/');
        Class<?> sample = defineAndVerify(binName, transformBytes(intName, generateSampleClassBytes(intName)));

        Method addList = sample.getMethod("addList", List.class, Object.class);
        Method mergeMap = sample.getMethod("mergeMap", Map.class, Object.class, Object.class, BiFunction.class);
        Method putMap = sample.getMethod("putMap", Map.class, Object.class, Object.class);
        Method appendSbChar = sample.getMethod("appendSbChar", StringBuilder.class, char.class);
        Method appendSbInt = sample.getMethod("appendSbInt", StringBuilder.class, int.class);
        BiFunction<Object, Object, Object> sumFn = (a, b) -> ((Integer) a) + ((Integer) b);

        // Case 1: addList on ArrayList (static type List)
        assertTrue(runTwoThreadCmeCheck(dir, "list-cme", () -> {
            List<Object> list = new ArrayList<>();
            runTwoWorkers(i -> invokeStatic(addList, list, i), i -> invokeStatic(addList, list, 100 + i));
        }), "transformed addList on ArrayList must expose ConcurrentModificationException across seeds 0..15");

        // Case 2: mergeMap on HashMap (static type Map)
        assertTrue(runTwoThreadCmeCheck(dir, "merge-cme", () -> {
            Map<Object, Object> map = new HashMap<>();
            runTwoWorkers(
                    i -> invokeStatic(mergeMap, map, i % 2, 1, sumFn),
                    i -> invokeStatic(mergeMap, map, i % 2, 1, sumFn));
        }), "transformed mergeMap on HashMap must expose ConcurrentModificationException across seeds 0..15");

        // Case 3: putMap on HashMap (static type Map)
        assertTrue(runTwoThreadCmeCheck(dir, "put-cme", () -> {
            Map<Object, Object> map = new HashMap<>();
            runTwoWorkers(i -> invokeStatic(putMap, map, i, i), i -> invokeStatic(putMap, map, 100 + i, i));
        }), "transformed putMap on HashMap must expose ConcurrentModificationException across seeds 0..15");

        // Case 4: appendSbChar on StringBuilder
        assertTrue(runTwoThreadCmeCheck(dir, "sb-char-cme", () -> {
            StringBuilder sb = new StringBuilder();
            runTwoWorkers(i -> invokeStatic(appendSbChar, sb, 'x'), i -> invokeStatic(appendSbChar, sb, 'y'));
        }), "transformed appendSbChar must expose ConcurrentModificationException across seeds 0..15");

        // Case 5: appendSbInt on StringBuilder
        assertTrue(runTwoThreadCmeCheck(dir, "sb-int-cme", () -> {
            StringBuilder sb = new StringBuilder();
            runTwoWorkers(i -> invokeStatic(appendSbInt, sb, i), i -> invokeStatic(appendSbInt, sb, 100 + i));
        }), "transformed appendSbInt must expose ConcurrentModificationException across seeds 0..15");
    }

    @Test
    void transformedControlsHaveZeroFalsePositives(@TempDir Path dir) throws Exception {
        String binName = "dev.rewind.testgen.UnsafeCollectionControlSample";
        String intName = binName.replace('.', '/');
        Class<?> sample = defineAndVerify(binName, transformBytes(intName, generateSampleClassBytes(intName)));

        Method addList = sample.getMethod("addList", List.class, Object.class);
        Method mergeMap = sample.getMethod("mergeMap", Map.class, Object.class, Object.class, BiFunction.class);
        Method putMap = sample.getMethod("putMap", Map.class, Object.class, Object.class);
        BiFunction<Object, Object, Object> sumFn = (a, b) -> ((Integer) a) + ((Integer) b);

        for (long seed = 0L; seed < 8L; seed++) {
            RewindScheduler.SessionResult res = runSession(
                    dir.resolve("controls-" + seed),
                    seed,
                    RewindScheduler.Strategy.RANDOM,
                    () -> {
                        List<Object> syncList = Collections.synchronizedList(new ArrayList<>());
                        runTwoWorkersChecked(
                                i -> invokeStatic(addList, syncList, i),
                                i -> invokeStatic(addList, syncList, 100 + i));
                        assertEquals(32, syncList.size());

                        Map<Object, Object> chm = new ConcurrentHashMap<>();
                        runTwoWorkersChecked(
                                i -> invokeStatic(mergeMap, chm, i % 4, 1, sumFn),
                                i -> invokeStatic(mergeMap, chm, i % 4, 1, sumFn));
                        for (int b = 0; b < 4; b++) {
                            assertEquals(8, chm.get(b));
                        }

                        Map<Object, Object> syncMapMerge = Collections.synchronizedMap(new HashMap<>());
                        runTwoWorkersChecked(
                                i -> invokeStatic(mergeMap, syncMapMerge, i % 4, 1, sumFn),
                                i -> invokeStatic(mergeMap, syncMapMerge, i % 4, 1, sumFn));
                        for (int b = 0; b < 4; b++) {
                            assertEquals(8, syncMapMerge.get(b));
                        }

                        Map<Object, Object> syncMapPut = Collections.synchronizedMap(new HashMap<>());
                        runTwoWorkersChecked(
                                i -> invokeStatic(putMap, syncMapPut, i, i),
                                i -> invokeStatic(putMap, syncMapPut, 100 + i, i));
                        assertEquals(32, syncMapPut.size());
                    });
            assertEquals("pass", res.status, "controls seed=" + seed + " failure=" + res.failure);
        }
    }

    @Test
    @SuppressWarnings("unchecked")
    void transformedMethodReferenceListAddAndParallelStreamExposeCme(@TempDir Path dir) throws Exception {
        String binName = "dev.rewind.testgen.MethodRefCollectionSample";
        String intName = binName.replace('.', '/');

        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V11, Opcodes.ACC_PUBLIC | Opcodes.ACC_FINAL, intName, null, "java/lang/Object", null);
        cw.visitSource("MethodRefCollectionSample.java", null);

        // static Consumer<Object> boundAdd(List list) { return list::add; }
        MethodVisitor mv1 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "boundAdd", "(Ljava/util/List;)Ljava/util/function/Consumer;", null, null);
        mv1.visitCode();
        mv1.visitVarInsn(Opcodes.ALOAD, 0);
        mv1.visitInvokeDynamicInsn(
                "accept",
                "(Ljava/util/List;)Ljava/util/function/Consumer;",
                JvmsemTestSupport.LMF_HANDLE,
                Type.getMethodType("(Ljava/lang/Object;)V"),
                new Handle(Opcodes.H_INVOKEINTERFACE, "java/util/List", "add", "(Ljava/lang/Object;)Z", true),
                Type.getMethodType("(Ljava/lang/Object;)V"));
        mv1.visitInsn(Opcodes.ARETURN);
        mv1.visitMaxs(0, 0);
        mv1.visitEnd();

        // static Consumer<Object> boundArrayListAdd(ArrayList list) { return list::add; }
        MethodVisitor mv2 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "boundArrayListAdd", "(Ljava/util/ArrayList;)Ljava/util/function/Consumer;", null, null);
        mv2.visitCode();
        mv2.visitVarInsn(Opcodes.ALOAD, 0);
        mv2.visitInvokeDynamicInsn(
                "accept",
                "(Ljava/util/ArrayList;)Ljava/util/function/Consumer;",
                JvmsemTestSupport.LMF_HANDLE,
                Type.getMethodType("(Ljava/lang/Object;)V"),
                new Handle(Opcodes.H_INVOKEVIRTUAL, "java/util/ArrayList", "add", "(Ljava/lang/Object;)Z", false),
                Type.getMethodType("(Ljava/lang/Object;)V"));
        mv2.visitInsn(Opcodes.ARETURN);
        mv2.visitMaxs(0, 0);
        mv2.visitEnd();

        cw.visitEnd();
        byte[] transformed = transformBytes(intName, cw.toByteArray());

        // Inspect generated bridge methods and invokedynamic handles
        ClassNode cn = parseClassNode(transformed);
        List<String> bridgeTargets = new ArrayList<>();
        for (MethodNode mn : cn.methods) {
            if ((mn.access & Opcodes.ACC_SYNTHETIC) != 0) {
                bridgeTargets.addAll(calledTargets(mn));
            }
        }
        assertTrue(bridgeTargets.contains(HOOKS_OWNER + ".unsafeCollectionAdd"),
                "generated bridges must call unsafeCollectionAdd: " + bridgeTargets);
        assertTrue(bridgeTargets.contains(COLLECTION_HOOKS_OWNER + ".collectionAdd"),
                "generated bridges must call collectionAdd: " + bridgeTargets);
        for (String mName : List.of("boundAdd", "boundArrayListAdd")) {
            MethodNode mn = findMethod(cn, mName);
            boolean hasBridgeHandle = false;
            for (AbstractInsnNode insn = mn.instructions.getFirst(); insn != null; insn = insn.getNext()) {
                if (insn instanceof InvokeDynamicInsnNode) {
                    for (Object arg : ((InvokeDynamicInsnNode) insn).bsmArgs) {
                        if (arg instanceof Handle && intName.equals(((Handle) arg).getOwner())) {
                            hasBridgeHandle = true;
                        }
                    }
                }
            }
            assertTrue(hasBridgeHandle, mName + " must rewrite method reference to synthetic bridge handle");
        }

        Class<?> sample = defineAndVerify(binName, transformed);
        Method boundAdd = sample.getMethod("boundAdd", List.class);
        Method boundArrayListAdd = sample.getMethod("boundArrayListAdd", ArrayList.class);

        // Concurrent RewindThreads invoking boundAdd(arrayList) -> CME
        assertTrue(runTwoThreadCmeCheck(dir, "mref-list-cme", () -> {
            List<Object> list = new ArrayList<>();
            Consumer<Object> consumer = (Consumer<Object>) invokeStatic(boundAdd, list);
            runTwoWorkers(consumer::accept, i -> consumer.accept(100 + i));
        }), "transformed boundAdd(List) on ArrayList must expose ConcurrentModificationException");

        // Concurrent RewindThreads invoking boundArrayListAdd(arrayList) -> CME
        assertTrue(runTwoThreadCmeCheck(dir, "mref-arraylist-cme", () -> {
            ArrayList<Object> list = new ArrayList<>();
            Consumer<Object> consumer = (Consumer<Object>) invokeStatic(boundArrayListAdd, list);
            runTwoWorkers(consumer::accept, i -> consumer.accept(100 + i));
        }), "transformed boundArrayListAdd(ArrayList) must expose ConcurrentModificationException");

        // Parallel stream invoking boundAdd(arrayList) -> CME
        assertTrue(runTwoThreadCmeCheck(dir, "mref-pstream-cme", () -> {
            List<Object> list = new ArrayList<>();
            Consumer<Object> consumer = (Consumer<Object>) invokeStatic(boundAdd, list);
            RewindHooks.streamParallel(IntStream.range(0, 64).boxed()).forEach(consumer);
        }), "parallel stream invoking boundAdd(ArrayList) must expose ConcurrentModificationException");

        // Controls on Collections.synchronizedList(new ArrayList<>()) -> zero CME
        for (long seed = 0L; seed < 8L; seed++) {
            RewindScheduler.SessionResult res = runSession(
                    dir.resolve("mref-sync-ctrl-" + seed),
                    seed,
                    RewindScheduler.Strategy.RANDOM,
                    () -> {
                        List<Object> syncList = Collections.synchronizedList(new ArrayList<>());
                        Consumer<Object> consumer = (Consumer<Object>) invokeStatic(boundAdd, syncList);
                        runTwoWorkersChecked(consumer::accept, i -> consumer.accept(100 + i));
                        assertEquals(32, syncList.size());

                        List<Object> pSyncList = Collections.synchronizedList(new ArrayList<>());
                        Consumer<Object> pConsumer = (Consumer<Object>) invokeStatic(boundAdd, pSyncList);
                        RewindHooks.streamParallel(IntStream.range(0, 64).boxed()).forEach(pConsumer);
                        assertEquals(64, pSyncList.size());
                    });
            assertEquals("pass", res.status, "mref control seed=" + seed + " failure=" + res.failure);
        }
    }

    private static boolean runTwoThreadCmeCheck(Path dir, String prefix, SessionBody body) throws Exception {
        for (long seed = 0L; seed < 16L; seed++) {
            AtomicBoolean cme = new AtomicBoolean(false);
            AtomicReference<Throwable> unexpected = new AtomicReference<>();
            RewindScheduler.SessionResult res = runSession(
                    dir.resolve(prefix + "-" + seed),
                    seed,
                    RewindScheduler.Strategy.RANDOM,
                    () -> {
                        try {
                            body.run();
                        } catch (ConcurrentModificationException e) {
                            cme.set(true);
                        } catch (Throwable t) {
                            unexpected.compareAndSet(null, t);
                        }
                    });
            assertEquals("pass", res.status, prefix + " seed=" + seed + " failure=" + res.failure);
            assertNull(unexpected.get(), prefix + " unexpected throwable: " + unexpected.get());
            if (cme.get()) {
                return true;
            }
        }
        return false;
    }

    private static void runTwoWorkers(IntConsumer worker1, IntConsumer worker2) throws InterruptedException {
        runWorkers(worker1, worker2, true);
    }

    private static void runTwoWorkersChecked(IntConsumer worker1, IntConsumer worker2) throws InterruptedException {
        runWorkers(worker1, worker2, false);
    }

    private static void runWorkers(
            IntConsumer worker1, IntConsumer worker2, boolean rethrowCme) throws InterruptedException {
        AtomicReference<ConcurrentModificationException> cme = new AtomicReference<>();
        AtomicReference<Throwable> unexpected = new AtomicReference<>();
        RewindThread t1 = new RewindThread(() -> runWorkerLoop(worker1, rethrowCme, cme, unexpected), "w1");
        RewindThread t2 = new RewindThread(() -> runWorkerLoop(worker2, rethrowCme, cme, unexpected), "w2");
        t1.start();
        t2.start();
        RewindHooks.threadJoin(t1, FILE, 608);
        RewindHooks.threadJoin(t2, FILE, 609);
        assertNull(unexpected.get(), "unexpected throwable in worker: " + unexpected.get());
        if (rethrowCme && cme.get() != null) {
            throw cme.get();
        }
    }

    private static void runWorkerLoop(
            IntConsumer worker,
            boolean captureCme,
            AtomicReference<ConcurrentModificationException> cme,
            AtomicReference<Throwable> unexpected) {
        try {
            for (int i = 0; i < 16; i++) {
                worker.accept(i);
            }
        } catch (ConcurrentModificationException e) {
            if (captureCme) {
                cme.compareAndSet(null, e);
            } else {
                unexpected.compareAndSet(null, e);
            }
        } catch (Throwable t) {
            unexpected.compareAndSet(null, t);
        }
    }
}
