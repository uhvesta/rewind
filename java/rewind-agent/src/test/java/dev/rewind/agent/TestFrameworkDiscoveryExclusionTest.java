package dev.rewind.agent;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Label;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.tree.AbstractInsnNode;
import org.objectweb.asm.tree.ClassNode;
import org.objectweb.asm.tree.MethodInsnNode;
import org.objectweb.asm.tree.MethodNode;

import java.util.Collections;
import java.util.HashMap;
import java.util.Map;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.objectweb.asm.Opcodes.ACC_PUBLIC;
import static org.objectweb.asm.Opcodes.ALOAD;
import static org.objectweb.asm.Opcodes.DUP;
import static org.objectweb.asm.Opcodes.GETFIELD;
import static org.objectweb.asm.Opcodes.IADD;
import static org.objectweb.asm.Opcodes.ICONST_1;
import static org.objectweb.asm.Opcodes.INVOKESPECIAL;
import static org.objectweb.asm.Opcodes.PUTFIELD;
import static org.objectweb.asm.Opcodes.RETURN;
import static org.objectweb.asm.Opcodes.V1_8;

/**
 * Regression tests for F-FRAME-02: test-framework discovery/engine packages are excluded from
 * user-code instrumentation while excluded TestEngine implementations still receive lifecycle hooks.
 */
@Timeout(20)
public class TestFrameworkDiscoveryExclusionTest {

    private static final String[] PROPS = {
            "rewind.include", "rewind.exclude", "rewind.granularity"
    };

    private final Map<String, String> savedProps = new HashMap<>();

    @BeforeEach
    void saveAndClear() {
        for (String p : PROPS) {
            savedProps.put(p, System.getProperty(p));
            System.clearProperty(p);
        }
    }

    @AfterEach
    void restore() {
        for (String p : PROPS) {
            String prev = savedProps.get(p);
            if (prev == null) {
                System.clearProperty(p);
            } else {
                System.setProperty(p, prev);
            }
        }
    }

    private static byte[] generateFakeKotestEngine(String internalName) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(
                V1_8,
                ACC_PUBLIC,
                internalName,
                null,
                "java/lang/Object",
                new String[] { "org/junit/platform/engine/TestEngine" }
        );
        cw.visitSource("FakeKotestEngine.java", null);
        cw.visitField(ACC_PUBLIC, "runs", "I", null, null).visitEnd();

        MethodVisitor init = cw.visitMethod(ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(ALOAD, 0);
        init.visitMethodInsn(INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitInsn(RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();

        MethodVisitor exec = cw.visitMethod(
                ACC_PUBLIC,
                "execute",
                "(Lorg/junit/platform/engine/ExecutionRequest;)V",
                null,
                null
        );
        exec.visitCode();
        Label l0 = new Label();
        exec.visitLabel(l0);
        exec.visitLineNumber(20, l0);
        exec.visitVarInsn(ALOAD, 0);
        exec.visitInsn(DUP);
        exec.visitFieldInsn(GETFIELD, internalName, "runs", "I");
        exec.visitInsn(ICONST_1);
        exec.visitInsn(IADD);
        exec.visitFieldInsn(PUTFIELD, internalName, "runs", "I");
        exec.visitInsn(RETURN);
        exec.visitMaxs(0, 0);
        exec.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }

    private static int countHooksCall(MethodNode m, String hookMethodName) {
        int count = 0;
        for (AbstractInsnNode insn = m.instructions.getFirst(); insn != null; insn = insn.getNext()) {
            if (insn instanceof MethodInsnNode) {
                MethodInsnNode min = (MethodInsnNode) insn;
                if ("dev/rewind/rt/RewindHooks".equals(min.owner) && hookMethodName.equals(min.name)) {
                    count++;
                }
            }
        }
        return count;
    }

    @Test
    void testFrameworkDiscoveryAndEnginePackagesAreExcludedByDefault() {
        assertTrue(RewindTypeFilter.isExcluded("nonapi/io/github/classgraph/fileslice/reader/ClassfileReader"));
        assertTrue(RewindTypeFilter.isExcluded("io/github/classgraph/ClassGraph"));
        assertTrue(RewindTypeFilter.isExcluded("io/kotest/engine/TestEngineLauncher"));
        assertTrue(RewindTypeFilter.isExcluded("net/jqwik/engine/JqwikTestEngine"));
        assertTrue(RewindTypeFilter.isExcluded("org/spockframework/runtime/SpecUtil"));
        assertTrue(RewindTypeFilter.isExcluded("org/spekframework/spek2/runtime/SpekRuntime"));

        assertFalse(RewindTypeFilter.isExcluded("com/acme/OrderService"));
    }

    @Test
    void explicitRewindIncludeOverridesDefaultTestFrameworkExclusion() {
        assertTrue(RewindTypeFilter.isExcluded("io/kotest/engine/TestEngineLauncher"));
        System.setProperty("rewind.include", "io.kotest");
        assertFalse(RewindTypeFilter.isExcluded("io/kotest/engine/TestEngineLauncher"));
    }

    @Test
    void excludedTestEngineGetsOnlyLifecycleHooksAndNoUserFieldOrLineInstrumentation() {
        String cls = "io/kotest/runner/FakeKotestEngine";
        byte[] raw = generateFakeKotestEngine(cls);

        System.setProperty("rewind.granularity", "full");
        RewindClassTransformer tx = new RewindClassTransformer(Collections.<String>emptySet(), "", "");
        byte[] out = tx.transform(
                TestFrameworkDiscoveryExclusionTest.class.getClassLoader(),
                cls,
                null,
                null,
                raw
        );
        assertNotNull(out, "Excluded TestEngine implementation should be rewritten with lifecycle hooks");

        ClassNode cn = new ClassNode();
        new ClassReader(out).accept(cn, 0);
        MethodNode exec = null;
        for (MethodNode m : cn.methods) {
            if ("execute".equals(m.name)) {
                exec = m;
                break;
            }
        }
        assertNotNull(exec);

        assertEquals(1, countHooksCall(exec, "onTestEngineExecuteEnter"),
                "Excluded TestEngine must receive onTestEngineExecuteEnter");
        assertTrue(countHooksCall(exec, "onTestEngineExecuteExit") >= 1,
                "Excluded TestEngine must receive onTestEngineExecuteExit");
        assertEquals(0, countHooksCall(exec, "onFieldAccess"),
                "Excluded TestEngine must NOT receive user field instrumentation");
        assertEquals(0, countHooksCall(exec, "onStep"),
                "Excluded TestEngine must NOT receive user line-step instrumentation");
    }
}
