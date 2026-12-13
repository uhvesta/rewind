package dev.rewind.agent;

import dev.rewind.rt.RewindInstrumentationCoverage;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.MethodVisitor;

import java.io.InputStream;
import java.net.URL;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.objectweb.asm.Opcodes.*;

/**
 * A1:BC-02: serializable lambdas ({@code altMetafactory} with {@code FLAG_SERIALIZABLE}) keep their implementation
 * handle, because the serialized form names it; the skipped rewrite is recorded as a degraded coverage gap.
 */
class SerializableLambdaRewriteTest {

    @BeforeEach
    void resetCoverage() {
        RewindInstrumentationCoverage.resetForTest();
    }

    /** Defines classes from bytes it is handed; serves no class files as resources. */
    private static final class ResourcelessLoader extends ClassLoader {
        private final Map<String, byte[]> pending = new HashMap<>();

        ResourcelessLoader() {
            super(SerializableLambdaRewriteTest.class.getClassLoader());
        }

        void add(String internalName, byte[] bytes) {
            pending.put(internalName.replace('/', '.'), bytes);
        }

        @Override
        protected Class<?> findClass(String name) throws ClassNotFoundException {
            byte[] b = pending.get(name);
            if (b == null) {
                throw new ClassNotFoundException(name);
            }
            return defineClass(name, b, 0, b.length);
        }

        @Override
        public URL getResource(String name) {
            return null;
        }

        @Override
        public InputStream getResourceAsStream(String name) {
            return null;
        }
    }

    // -------------------------------------------------------------------------
    // A1:BC-02: serializable lambdas keep their implementation handle
    // -------------------------------------------------------------------------

    private static final org.objectweb.asm.Handle METAFACTORY = new org.objectweb.asm.Handle(H_INVOKESTATIC,
            "java/lang/invoke/LambdaMetafactory", "metafactory",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;"
                    + "Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;Ljava/lang/invoke/MethodType;)"
                    + "Ljava/lang/invoke/CallSite;", false);
    private static final org.objectweb.asm.Handle ALT_METAFACTORY = new org.objectweb.asm.Handle(H_INVOKESTATIC,
            "java/lang/invoke/LambdaMetafactory", "altMetafactory",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;"
                    + "[Ljava/lang/Object;)Ljava/lang/invoke/CallSite;", false);

    private static void indy(ClassWriter cw, String method, String sam, String samDesc, String iface,
                             org.objectweb.asm.Handle impl, boolean serializable) {
        MethodVisitor m = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, method, "()L" + iface + ";", null, null);
        m.visitCode();
        org.objectweb.asm.Type samType = org.objectweb.asm.Type.getMethodType(samDesc);
        if (serializable) {
            m.visitInvokeDynamicInsn(sam, "()L" + iface + ";", ALT_METAFACTORY,
                    samType, impl, samType, Integer.valueOf(java.lang.invoke.LambdaMetafactory.FLAG_SERIALIZABLE));
        } else {
            m.visitInvokeDynamicInsn(sam, "()L" + iface + ";", METAFACTORY, samType, impl, samType);
        }
        m.visitInsn(ARETURN);
        m.visitMaxs(0, 0);
        m.visitEnd();
    }

    @Test
    void serializableLambdaKeepsImplementationHandle() {
        String name = "sound/Lambdas";
        org.objectweb.asm.Handle nano = new org.objectweb.asm.Handle(
                H_INVOKESTATIC, "java/lang/System", "nanoTime", "()J", false);
        org.objectweb.asm.Handle park = new org.objectweb.asm.Handle(
                H_INVOKESTATIC, "java/util/concurrent/locks/LockSupport", "park", "()V", false);
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS);
        cw.visit(V1_8, ACC_PUBLIC | ACC_SUPER, name, null, "java/lang/Object", null);
        indy(cw, "serNano", "getAsLong", "()J", "java/util/function/LongSupplier", nano, true);
        indy(cw, "plainNano", "getAsLong", "()J", "java/util/function/LongSupplier", nano, false);
        // park would be rewritten to a synthetic location bridge: the probe must not leave one behind.
        indy(cw, "serPark", "run", "()V", "java/lang/Runnable", park, true);
        cw.visitEnd();

        byte[] out = new RewindClassTransformer().transform(new ResourcelessLoader(), name, null, null,
                cw.toByteArray());
        assertTrue(out != null, "transformed");
        org.objectweb.asm.tree.ClassNode node = new org.objectweb.asm.tree.ClassNode();
        new org.objectweb.asm.ClassReader(out).accept(node, 0);
        Map<String, org.objectweb.asm.Handle> implByMethod = new HashMap<>();
        for (org.objectweb.asm.tree.MethodNode m : node.methods) {
            assertTrue(!m.name.startsWith("$rewind$"), "orphan bridge " + m.name);
            for (org.objectweb.asm.tree.AbstractInsnNode i : m.instructions) {
                if (i instanceof org.objectweb.asm.tree.InvokeDynamicInsnNode) {
                    implByMethod.put(m.name,
                            (org.objectweb.asm.Handle) ((org.objectweb.asm.tree.InvokeDynamicInsnNode) i).bsmArgs[1]);
                }
            }
        }
        assertEquals(nano, implByMethod.get("serNano"));
        assertEquals(park, implByMethod.get("serPark"));
        assertEquals("dev/rewind/rt/RewindHooks", implByMethod.get("plainNano").getOwner(),
                "non-serializable call sites are still rewritten");

        List<String> reasons = new ArrayList<>();
        for (RewindInstrumentationCoverage.Gap g : RewindInstrumentationCoverage.snapshot()) {
            if (name.equals(g.className)) {
                assertEquals(RewindInstrumentationCoverage.KIND_DEGRADED, g.kind);
                reasons.add(g.reason);
            }
        }
        assertEquals(List.of("serializable_lambda_not_rewritten: java/lang/System.nanoTime()J"), reasons);
    }
}
