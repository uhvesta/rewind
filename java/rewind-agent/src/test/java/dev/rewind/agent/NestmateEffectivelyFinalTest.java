package dev.rewind.agent;

import org.junit.jupiter.api.Test;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;

import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertTrue;

/**
 * A1:BC-19 (F-JVMSEM-20): a private field is "locally effectively final" only when no other class file can write
 * it. Nestmates (class files 55+) write each other's private fields directly, so for a nest host or nest member the
 * local analysis must not prune the field's read hooks (it did: a nestmate write racing a getter read went
 * undetected by the race detector).
 */
class NestmateEffectivelyFinalTest {

    /** {@code class <name> { private int x; private static int s; int getX() { return x; } static int getS() ...}}. */
    private static byte[] sample(String name, String nestHost, String nestMember) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V11, Opcodes.ACC_PUBLIC | Opcodes.ACC_SUPER, name, null, "java/lang/Object", null);
        if (nestHost != null) {
            cw.visitNestHost(nestHost);
        }
        if (nestMember != null) {
            cw.visitNestMember(nestMember);
        }
        cw.visitField(Opcodes.ACC_PRIVATE, "x", "I", null, null).visitEnd();
        cw.visitField(Opcodes.ACC_PRIVATE | Opcodes.ACC_STATIC, "s", "I", null, null).visitEnd();
        MethodVisitor init = cw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(Opcodes.ALOAD, 0);
        init.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitInsn(Opcodes.RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();
        MethodVisitor get = cw.visitMethod(Opcodes.ACC_PUBLIC, "getX", "()I", null, null);
        get.visitCode();
        get.visitVarInsn(Opcodes.ALOAD, 0);
        get.visitFieldInsn(Opcodes.GETFIELD, name, "x", "I");
        get.visitInsn(Opcodes.IRETURN);
        get.visitMaxs(0, 0);
        get.visitEnd();
        MethodVisitor getS = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "getS", "()I", null, null);
        getS.visitCode();
        getS.visitFieldInsn(Opcodes.GETSTATIC, name, "s", "I");
        getS.visitInsn(Opcodes.IRETURN);
        getS.visitMaxs(0, 0);
        getS.visitEnd();
        cw.visitEnd();
        return cw.toByteArray();
    }

    private static TwoPassMethodAnalyzer.ClassAnalysis analyze(byte[] bytes) {
        return TwoPassMethodAnalyzer.analyze(bytes, ClassSummaryIndex.empty(), false, false, false, false, false, null);
    }

    @Test
    void privateFieldsOfANestAreNotLocallyEffectivelyFinal() {
        TwoPassMethodAnalyzer.ClassAnalysis lone = analyze(sample("nest/Lone", null, null));
        assertTrue(lone.isLocalEffectivelyFinal("x"), "control: no writer anywhere, no nest");
        assertTrue(lone.isLocalEffectivelyFinal("s"), "control: no writer anywhere, no nest");

        TwoPassMethodAnalyzer.ClassAnalysis host = analyze(sample("nest/Outer", null, "nest/Outer$Writer"));
        assertFalse(host.isLocalEffectivelyFinal("x"), "a nest member may write the host's private field");
        assertFalse(host.isLocalEffectivelyFinal("s"), "a nest member may write the host's private static field");

        TwoPassMethodAnalyzer.ClassAnalysis member = analyze(sample("nest/Outer$Inner", "nest/Outer", null));
        assertFalse(member.isLocalEffectivelyFinal("x"), "the host or another member may write a member's field");
        assertFalse(member.isLocalEffectivelyFinal("s"), "the host or another member may write a member's field");
    }
}
