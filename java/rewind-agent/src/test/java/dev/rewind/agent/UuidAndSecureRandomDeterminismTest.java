package dev.rewind.agent;

import dev.rewind.rt.RewindRandomHooks;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassVisitor;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Handle;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.Type;

import java.lang.reflect.Method;
import java.nio.file.Path;
import java.security.SecureRandom;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.UUID;
import java.util.function.BiConsumer;
import java.util.function.Function;
import java.util.function.Supplier;

import static org.junit.jupiter.api.Assertions.*;

/**
 * Verifies OSS-P0-3: {@link UUID#randomUUID()} and {@link SecureRandom} instrumentation
 * via {@link RewindRandomHooks} is deterministic by default across runs/replays and
 * delegates cleanly to the JDK outside active sessions.
 */
class UuidAndSecureRandomDeterminismTest {

    private static final String RANDOM_HOOKS = "dev/rewind/rt/RewindRandomHooks";

    private static final Handle LMF_HANDLE = new Handle(
            Opcodes.H_INVOKESTATIC,
            "java/lang/invoke/LambdaMetafactory",
            "metafactory",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;"
                    + "Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;Ljava/lang/invoke/MethodType;)"
                    + "Ljava/lang/invoke/CallSite;",
            false);

    private static byte[] buildSampleTargetClass(String internalName) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V11, Opcodes.ACC_PUBLIC | Opcodes.ACC_FINAL, internalName, null, "java/lang/Object", null);

        // public static List<String> sampleAll()
        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "sampleAll", "()Ljava/util/List;", null, null);
        mv.visitCode();
        mv.visitTypeInsn(Opcodes.NEW, "java/util/ArrayList");
        mv.visitInsn(Opcodes.DUP);
        mv.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/ArrayList", "<init>", "()V", false);
        mv.visitVarInsn(Opcodes.ASTORE, 0);

        // UUID.randomUUID() twice
        for (int i = 0; i < 2; i++) {
            mv.visitVarInsn(Opcodes.ALOAD, 0);
            mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/UUID", "randomUUID", "()Ljava/util/UUID;", false);
            mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/util/UUID", "toString", "()Ljava/lang/String;", false);
            mv.visitMethodInsn(Opcodes.INVOKEINTERFACE, "java/util/List", "add", "(Ljava/lang/Object;)Z", true);
            mv.visitInsn(Opcodes.POP);
        }

        // SecureRandom sr = new SecureRandom();
        mv.visitTypeInsn(Opcodes.NEW, "java/security/SecureRandom");
        mv.visitInsn(Opcodes.DUP);
        mv.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/security/SecureRandom", "<init>", "()V", false);
        mv.visitVarInsn(Opcodes.ASTORE, 1);

        // byte[] buf = new byte[16]; sr.nextBytes(buf);
        mv.visitIntInsn(Opcodes.BIPUSH, 16);
        mv.visitIntInsn(Opcodes.NEWARRAY, Opcodes.T_BYTE);
        mv.visitVarInsn(Opcodes.ASTORE, 2);
        mv.visitVarInsn(Opcodes.ALOAD, 1);
        mv.visitVarInsn(Opcodes.ALOAD, 2);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/security/SecureRandom", "nextBytes", "([B)V", false);
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitVarInsn(Opcodes.ALOAD, 2);
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/Arrays", "toString", "([B)Ljava/lang/String;", false);
        mv.visitMethodInsn(Opcodes.INVOKEINTERFACE, "java/util/List", "add", "(Ljava/lang/Object;)Z", true);
        mv.visitInsn(Opcodes.POP);

        // sr.generateSeed(8)
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitVarInsn(Opcodes.ALOAD, 1);
        mv.visitIntInsn(Opcodes.BIPUSH, 8);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/security/SecureRandom", "generateSeed", "(I)[B", false);
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/Arrays", "toString", "([B)Ljava/lang/String;", false);
        mv.visitMethodInsn(Opcodes.INVOKEINTERFACE, "java/util/List", "add", "(Ljava/lang/Object;)Z", true);
        mv.visitInsn(Opcodes.POP);

        // SecureRandom.getSeed(8)
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitIntInsn(Opcodes.BIPUSH, 8);
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/security/SecureRandom", "getSeed", "(I)[B", false);
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/Arrays", "toString", "([B)Ljava/lang/String;", false);
        mv.visitMethodInsn(Opcodes.INVOKEINTERFACE, "java/util/List", "add", "(Ljava/lang/Object;)Z", true);
        mv.visitInsn(Opcodes.POP);

        // sr.nextInt()
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitVarInsn(Opcodes.ALOAD, 1);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/security/SecureRandom", "nextInt", "()I", false);
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Integer", "toString", "(I)Ljava/lang/String;", false);
        mv.visitMethodInsn(Opcodes.INVOKEINTERFACE, "java/util/List", "add", "(Ljava/lang/Object;)Z", true);
        mv.visitInsn(Opcodes.POP);

        // sr.nextInt(1000)
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitVarInsn(Opcodes.ALOAD, 1);
        mv.visitIntInsn(Opcodes.SIPUSH, 1000);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/security/SecureRandom", "nextInt", "(I)I", false);
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Integer", "toString", "(I)Ljava/lang/String;", false);
        mv.visitMethodInsn(Opcodes.INVOKEINTERFACE, "java/util/List", "add", "(Ljava/lang/Object;)Z", true);
        mv.visitInsn(Opcodes.POP);

        // sr.nextLong()
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitVarInsn(Opcodes.ALOAD, 1);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/security/SecureRandom", "nextLong", "()J", false);
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Long", "toString", "(J)Ljava/lang/String;", false);
        mv.visitMethodInsn(Opcodes.INVOKEINTERFACE, "java/util/List", "add", "(Ljava/lang/Object;)Z", true);
        mv.visitInsn(Opcodes.POP);

        // sr.nextDouble()
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitVarInsn(Opcodes.ALOAD, 1);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/security/SecureRandom", "nextDouble", "()D", false);
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Double", "toString", "(D)Ljava/lang/String;", false);
        mv.visitMethodInsn(Opcodes.INVOKEINTERFACE, "java/util/List", "add", "(Ljava/lang/Object;)Z", true);
        mv.visitInsn(Opcodes.POP);

        // sr.nextBoolean()
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitVarInsn(Opcodes.ALOAD, 1);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/security/SecureRandom", "nextBoolean", "()Z", false);
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Boolean", "toString", "(Z)Ljava/lang/String;", false);
        mv.visitMethodInsn(Opcodes.INVOKEINTERFACE, "java/util/List", "add", "(Ljava/lang/Object;)Z", true);
        mv.visitInsn(Opcodes.POP);

        // sr.nextFloat()
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitVarInsn(Opcodes.ALOAD, 1);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/security/SecureRandom", "nextFloat", "()F", false);
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Float", "toString", "(F)Ljava/lang/String;", false);
        mv.visitMethodInsn(Opcodes.INVOKEINTERFACE, "java/util/List", "add", "(Ljava/lang/Object;)Z", true);
        mv.visitInsn(Opcodes.POP);

        // sr.nextGaussian()
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitVarInsn(Opcodes.ALOAD, 1);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/security/SecureRandom", "nextGaussian", "()D", false);
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Double", "toString", "(D)Ljava/lang/String;", false);
        mv.visitMethodInsn(Opcodes.INVOKEINTERFACE, "java/util/List", "add", "(Ljava/lang/Object;)Z", true);
        mv.visitInsn(Opcodes.POP);

        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitInsn(Opcodes.ARETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();

        // public static Supplier<UUID> uuidMethodRef()
        emitMethodRef(cw, "uuidMethodRef", "Ljava/util/function/Supplier;",
                "get", "()Ljava/lang/Object;",
                new Handle(Opcodes.H_INVOKESTATIC, "java/util/UUID", "randomUUID", "()Ljava/util/UUID;", false),
                "()Ljava/util/UUID;");

        // public static Function<SecureRandom, Integer> srNextIntMethodRef()
        emitMethodRef(cw, "srNextIntMethodRef", "Ljava/util/function/Function;",
                "apply", "(Ljava/lang/Object;)Ljava/lang/Object;",
                new Handle(Opcodes.H_INVOKEVIRTUAL, "java/security/SecureRandom", "nextInt", "()I", false),
                "(Ljava/security/SecureRandom;)Ljava/lang/Integer;");

        // public static BiConsumer<SecureRandom, byte[]> srNextBytesMethodRef()
        emitMethodRef(cw, "srNextBytesMethodRef", "Ljava/util/function/BiConsumer;",
                "accept", "(Ljava/lang/Object;Ljava/lang/Object;)V",
                new Handle(Opcodes.H_INVOKEVIRTUAL, "java/security/SecureRandom", "nextBytes", "([B)V", false),
                "(Ljava/security/SecureRandom;[B)V");

        cw.visitEnd();
        return cw.toByteArray();
    }

    private static void emitMethodRef(ClassWriter cw, String name, String fnDesc,
                                      String samName, String samDesc,
                                      Handle impl, String instantiatedDesc) {
        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, name, "()" + fnDesc, null, null);
        mv.visitCode();
        mv.visitInvokeDynamicInsn(samName, "()" + fnDesc, LMF_HANDLE,
                Type.getMethodType(samDesc), impl, Type.getMethodType(instantiatedDesc));
        mv.visitInsn(Opcodes.ARETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
    }

    private static Class<?> define(String binaryName, byte[] bytes) throws Exception {
        ClassLoader cl = new ClassLoader(UuidAndSecureRandomDeterminismTest.class.getClassLoader()) {
            @Override
            protected Class<?> findClass(String name) throws ClassNotFoundException {
                if (name.equals(binaryName)) {
                    return defineClass(name, bytes, 0, bytes.length);
                }
                throw new ClassNotFoundException(name);
            }
        };
        return cl.loadClass(binaryName);
    }

    private static final class RunCapture {
        final List<String> values;
        final SessionResult sessionResult;

        RunCapture(List<String> values, SessionResult sessionResult) {
            this.values = values;
            this.sessionResult = sessionResult;
        }
    }

    @SuppressWarnings("unchecked")
    private static RunCapture executeInSession(
            SessionConfig cfg,
            Method sampleAll,
            Supplier<UUID> uuidRef,
            Function<SecureRandom, Integer> srNextIntRef,
            BiConsumer<SecureRandom, byte[]> srNextBytesRef
    ) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        List<String> captured = new ArrayList<>();
        try {
            List<String> sampled = (List<String>) sampleAll.invoke(null);
            captured.addAll(sampled);

            UUID refUuid = uuidRef.get();
            assertEquals(4, refUuid.version(), "method-ref UUID must be RFC 4122 v4");
            assertEquals(2, refUuid.variant(), "method-ref UUID must be RFC 4122 variant 2");
            captured.add(refUuid.toString());

            SecureRandom sr = new SecureRandom();
            captured.add(Integer.toString(srNextIntRef.apply(sr)));
            byte[] buf = new byte[12];
            srNextBytesRef.accept(sr, buf);
            captured.add(Arrays.toString(buf));
        } catch (Throwable t) {
            err = t;
        }
        SessionResult res = sched.endSession(err);
        if (err != null) {
            throw new AssertionError("Session execution failed", err);
        }
        return new RunCapture(captured, res);
    }

    @Test
    @SuppressWarnings("unchecked")
    void transformedUuidAndSecureRandomAreDeterministicByDefaultAndReplayable(@TempDir Path dir) throws Exception {
        String binaryName = "sample.UuidSecureRandomTarget";
        String internalName = binaryName.replace('.', '/');
        byte[] raw = buildSampleTargetClass(internalName);
        byte[] transformed = new RewindClassTransformer().transform(
                null,
                UuidAndSecureRandomDeterminismTest.class.getClassLoader(),
                internalName,
                null,
                null,
                raw
        );
        assertNotNull(transformed, "Target class outside dev/rewind/ must be transformed");

        List<String> callHookNames = new ArrayList<>();
        List<String> indyHookNames = new ArrayList<>();
        List<String> unrewrittenCalls = new ArrayList<>();
        List<String> unrewrittenIndy = new ArrayList<>();

        new ClassReader(transformed).accept(new ClassVisitor(Opcodes.ASM9) {
            @Override
            public MethodVisitor visitMethod(int access, String name, String desc, String sig, String[] ex) {
                return new MethodVisitor(Opcodes.ASM9) {
                    @Override
                    public void visitMethodInsn(int opcode, String owner, String mName, String mDesc, boolean itf) {
                        if (RANDOM_HOOKS.equals(owner)) {
                            callHookNames.add(mName);
                        } else if ("java/util/UUID".equals(owner) && "randomUUID".equals(mName)) {
                            unrewrittenCalls.add(owner + "." + mName + mDesc);
                        } else if ("java/security/SecureRandom".equals(owner) && !"<init>".equals(mName)) {
                            unrewrittenCalls.add(owner + "." + mName + mDesc);
                        }
                    }

                    @Override
                    public void visitInvokeDynamicInsn(String n, String d, Handle bsm, Object... args) {
                        for (Object a : args) {
                            if (a instanceof Handle) {
                                Handle h = (Handle) a;
                                if (RANDOM_HOOKS.equals(h.getOwner())) {
                                    indyHookNames.add(h.getName());
                                } else if ("java/util/UUID".equals(h.getOwner()) && "randomUUID".equals(h.getName())) {
                                    unrewrittenIndy.add(h.getOwner() + "." + h.getName() + h.getDesc());
                                } else if ("java/security/SecureRandom".equals(h.getOwner())) {
                                    unrewrittenIndy.add(h.getOwner() + "." + h.getName() + h.getDesc());
                                }
                            }
                        }
                    }
                };
            }
        }, 0);

        assertEquals(List.of(), unrewrittenCalls, "Zero unrewritten UUID/SecureRandom calls must remain");
        assertEquals(List.of(), unrewrittenIndy, "Zero unrewritten UUID/SecureRandom INDY handles must remain");
        assertTrue(callHookNames.containsAll(List.of(
                "randomUUID",
                "secureRandomNextBytes",
                "secureRandomGenerateSeed",
                "secureRandomGetSeed",
                "secureRandomNextInt",
                "secureRandomNextIntBound",
                "secureRandomNextLong",
                "secureRandomNextDouble",
                "secureRandomNextBoolean",
                "secureRandomNextFloat",
                "secureRandomNextGaussian"
        )), "Unexpected call hooks: " + callHookNames);
        assertTrue(indyHookNames.containsAll(List.of(
                "randomUUID",
                "secureRandomNextInt",
                "secureRandomNextBytes"
        )), "Unexpected INDY hooks: " + indyHookNames);

        Class<?> target = define(binaryName, transformed);
        Method sampleAll = target.getMethod("sampleAll");
        Supplier<UUID> uuidRef = (Supplier<UUID>) target.getMethod("uuidMethodRef").invoke(null);
        Function<SecureRandom, Integer> srNextIntRef =
                (Function<SecureRandom, Integer>) target.getMethod("srNextIntMethodRef").invoke(null);
        BiConsumer<SecureRandom, byte[]> srNextBytesRef =
                (BiConsumer<SecureRandom, byte[]>) target.getMethod("srNextBytesMethodRef").invoke(null);

        // Run A1 (seed = 42, default SessionConfig with seedEntropy=false)
        Path dirA1 = dir.resolve("run-a1");
        SessionConfig cfgA1 = new SessionConfig();
        cfgA1.runDir = dirA1;
        cfgA1.seed = 42L;
        assertFalse(cfgA1.seedEntropy, "Default SessionConfig should keep seedEntropy=false");
        RunCapture runA1 = executeInSession(cfgA1, sampleAll, uuidRef, srNextIntRef, srNextBytesRef);
        assertEquals("pass", runA1.sessionResult.status);

        UUID uuid1 = UUID.fromString(runA1.values.get(0));
        UUID uuid2 = UUID.fromString(runA1.values.get(1));
        assertEquals(4, uuid1.version());
        assertEquals(2, uuid1.variant());
        assertEquals(4, uuid2.version());
        assertEquals(2, uuid2.variant());
        assertNotEquals(uuid1, uuid2, "Consecutive UUIDs within one session must be distinct");

        // Run A2 (seed = 42, fresh session with default SessionConfig)
        SessionConfig cfgA2 = new SessionConfig();
        cfgA2.runDir = dir.resolve("run-a2");
        cfgA2.seed = 42L;
        RunCapture runA2 = executeInSession(cfgA2, sampleAll, uuidRef, srNextIntRef, srNextBytesRef);
        assertEquals("pass", runA2.sessionResult.status);
        assertEquals(runA1.values, runA2.values, "Same seed must yield identical UUID and SecureRandom values");
        assertEquals(runA1.sessionResult.eventHash, runA2.sessionResult.eventHash,
                "Same seed must yield identical eventHash");

        // Replay of A1
        SessionConfig cfgReplay = new SessionConfig();
        cfgReplay.runDir = dir.resolve("run-replay");
        cfgReplay.mode = Mode.REPLAY;
        cfgReplay.seed = 42L;
        cfgReplay.parentSchedulePath = dirA1.resolve("schedule.bin");
        cfgReplay.parentEventsPath = dirA1.resolve("events.jsonl");
        RunCapture runReplay = executeInSession(cfgReplay, sampleAll, uuidRef, srNextIntRef, srNextBytesRef);
        assertEquals("pass", runReplay.sessionResult.status);
        assertEquals(runA1.values, runReplay.values, "Replay must yield identical UUID and SecureRandom values");
        assertEquals(runA1.sessionResult.eventHash, runReplay.sessionResult.eventHash,
                "Replay must yield identical eventHash");

        // Run B (seed = 43)
        SessionConfig cfgB = new SessionConfig();
        cfgB.runDir = dir.resolve("run-b");
        cfgB.seed = 43L;
        RunCapture runB = executeInSession(cfgB, sampleAll, uuidRef, srNextIntRef, srNextBytesRef);
        assertEquals("pass", runB.sessionResult.status);
        assertNotEquals(runA1.values, runB.values, "Different seed must yield different UUID/SecureRandom values");
    }

    @Test
    void delegatesToRealJdkWhenNoSessionActive() {
        assertFalse(RewindScheduler.isActive(), "Precondition: no active Rewind session");

        UUID u1 = RewindRandomHooks.randomUUID();
        UUID u2 = RewindRandomHooks.randomUUID();
        assertEquals(4, u1.version());
        assertEquals(2, u1.variant());
        assertEquals(4, u2.version());
        assertEquals(2, u2.variant());
        assertNotEquals(u1, u2);

        SecureRandom sr = new SecureRandom();
        byte[] buf = new byte[16];
        RewindRandomHooks.secureRandomNextBytes(sr, buf);
        RewindRandomHooks.secureRandomNextBytes(sr, new byte[0]);

        byte[] genSeed = RewindRandomHooks.secureRandomGenerateSeed(sr, 8);
        assertEquals(8, genSeed.length);
        byte[] getSeed = RewindRandomHooks.secureRandomGetSeed(8);
        assertEquals(8, getSeed.length);

        RewindRandomHooks.secureRandomNextInt(sr);
        int bounded = RewindRandomHooks.secureRandomNextIntBound(sr, 10);
        assertTrue(bounded >= 0 && bounded < 10, "bounded int out of range: " + bounded);
        int bounded2 = RewindRandomHooks.secureRandomNextInt(sr, 10);
        assertTrue(bounded2 >= 0 && bounded2 < 10, "bounded2 int out of range: " + bounded2);

        RewindRandomHooks.secureRandomNextLong(sr);
        double d = RewindRandomHooks.secureRandomNextDouble(sr);
        assertTrue(d >= 0.0 && d < 1.0, "nextDouble out of range: " + d);
        RewindRandomHooks.secureRandomNextBoolean(sr);
        float f = RewindRandomHooks.secureRandomNextFloat(sr);
        assertTrue(f >= 0.0f && f < 1.0f, "nextFloat out of range: " + f);
        double g = RewindRandomHooks.secureRandomNextGaussian(sr);
        assertTrue(Double.isFinite(g), "nextGaussian must be finite: " + g);

        assertThrows(NullPointerException.class, () -> RewindRandomHooks.secureRandomNextBytes(null, new byte[1]));
        assertThrows(NullPointerException.class, () -> RewindRandomHooks.secureRandomNextBytes(sr, null));
        assertThrows(NullPointerException.class, () -> RewindRandomHooks.secureRandomGenerateSeed(null, 8));
        assertThrows(IllegalArgumentException.class, () -> RewindRandomHooks.secureRandomGenerateSeed(sr, -1));
        assertThrows(IllegalArgumentException.class, () -> RewindRandomHooks.secureRandomGetSeed(-1));
        assertThrows(NullPointerException.class, () -> RewindRandomHooks.secureRandomNextInt(null));
        assertThrows(NullPointerException.class, () -> RewindRandomHooks.secureRandomNextIntBound(null, 10));
        assertThrows(IllegalArgumentException.class, () -> RewindRandomHooks.secureRandomNextIntBound(sr, 0));
        assertThrows(IllegalArgumentException.class, () -> RewindRandomHooks.secureRandomNextIntBound(sr, -5));
        assertThrows(NullPointerException.class, () -> RewindRandomHooks.secureRandomNextInt(null, 10));
        assertThrows(IllegalArgumentException.class, () -> RewindRandomHooks.secureRandomNextInt(sr, 0));
        assertThrows(NullPointerException.class, () -> RewindRandomHooks.secureRandomNextLong(null));
        assertThrows(NullPointerException.class, () -> RewindRandomHooks.secureRandomNextDouble(null));
        assertThrows(NullPointerException.class, () -> RewindRandomHooks.secureRandomNextBoolean(null));
        assertThrows(NullPointerException.class, () -> RewindRandomHooks.secureRandomNextFloat(null));
        assertThrows(NullPointerException.class, () -> RewindRandomHooks.secureRandomNextGaussian(null));
    }
}
