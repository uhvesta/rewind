package dev.rewind.agent;

import org.junit.jupiter.api.Test;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassVisitor;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Handle;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;

import java.util.ArrayList;
import java.util.HashSet;
import java.util.List;
import java.util.Set;

import static dev.rewind.agent.JvmsemTestSupport.define;
import static dev.rewind.agent.JvmsemTestSupport.emitMethodRef;
import static dev.rewind.agent.JvmsemTestSupport.newSample;
import static dev.rewind.agent.JvmsemTestSupport.transform;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

/**
 * A1:BC-15 (F-JVMSEM-20): generated location bridges ({@code $rewind$<hook>$<n>}) must not collide with methods the
 * class already declares (user code or an earlier Rewind pass); a collision was a ClassFormatError at define time.
 */
class BridgeNameCollisionTransformTest {

    public interface SleepFn {
        void sleep(long ms) throws InterruptedException;
    }

    private static List<String> methodKeys(byte[] bytes) {
        List<String> keys = new ArrayList<>();
        new ClassReader(bytes).accept(new ClassVisitor(Opcodes.ASM9) {
            @Override
            public MethodVisitor visitMethod(int access, String name, String desc, String sig, String[] ex) {
                keys.add(name + desc);
                return null;
            }
        }, ClassReader.SKIP_CODE);
        return keys;
    }

    @Test
    void bridgeNamesSkipNamesTheClassAlreadyDeclares() throws Exception {
        String binName = "dev.rewind.testgen.BridgeCollisionSample";
        String intName = binName.replace('.', '/');
        String fn = SleepFn.class.getName().replace('.', '/');
        ClassWriter cw = newSample(intName);
        for (int i = 0; i < 2; i++) {
            MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "$rewind$threadSleep$" + i,
                    "(J)V", null, null);
            mv.visitCode();
            mv.visitInsn(Opcodes.RETURN);
            mv.visitMaxs(0, 0);
            mv.visitEnd();
        }
        emitMethodRef(cw, "sleeper", "L" + fn + ";", "sleep", "(J)V",
                new Handle(Opcodes.H_INVOKESTATIC, "java/lang/Thread", "sleep", "(J)V", false), "(J)V");
        byte[] transformed = transform(intName, cw);
        assertTrue(transformed != null, "the class must be transformed (it has a Thread::sleep method reference)");

        List<String> keys = methodKeys(transformed);
        Set<String> unique = new HashSet<>(keys);
        assertEquals(unique.size(), keys.size(), "duplicate method in transformed class: " + keys);
        assertTrue(keys.contains("$rewind$threadSleep$2(J)V"), "bridge must take the next free name: " + keys);

        // A second pass over already-transformed bytes must not collide with the first pass's bridge either.
        ClassWriter again = new ClassWriter(0);
        new ClassReader(transformed).accept(again, 0);
        byte[] twice = new RewindClassTransformer().transform(
                null, JvmsemTestSupport.class.getClassLoader(), intName, null, null, again.toByteArray());
        if (twice != null) {
            List<String> keys2 = methodKeys(twice);
            assertEquals(new HashSet<>(keys2).size(), keys2.size(), "duplicate method after second pass: " + keys2);
        }

        Class<?> sample = define(binName, transformed);
        SleepFn f = (SleepFn) sample.getMethod("sleeper").invoke(null);
        f.sleep(0L);
        sample.getMethod("$rewind$threadSleep$0", long.class).invoke(null, 1L);
    }
}
