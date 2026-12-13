package dev.rewind.agent;

import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassVisitor;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Handle;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.Type;

import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.util.ArrayList;
import java.util.List;

/** Small helpers shared by the JVMSEM semantics unit tests: generate, transform, define, inspect a sample class. */
final class JvmsemTestSupport {
    static final Handle LMF_HANDLE = new Handle(
            Opcodes.H_INVOKESTATIC,
            "java/lang/invoke/LambdaMetafactory",
            "metafactory",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;"
                    + "Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;Ljava/lang/invoke/MethodType;)"
                    + "Ljava/lang/invoke/CallSite;",
            false);

    private JvmsemTestSupport() {
    }

    static ClassWriter newSample(String internalName) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V11, Opcodes.ACC_PUBLIC | Opcodes.ACC_FINAL, internalName, null, "java/lang/Object", null);
        return cw;
    }

    /** {@code static <ret> name(<arg>) { return arg.<call>(); }} with one receiver argument. */
    static void emitReceiverCall(ClassWriter cw, String name, String argDesc, int opcode, String owner,
                                 String callName, String callDesc, int returnOpcode) {
        String desc = "(" + argDesc + ")" + Type.getReturnType(callDesc).getDescriptor();
        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, name, desc, null, null);
        mv.visitCode();
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitMethodInsn(opcode, owner, callName, callDesc, opcode == Opcodes.INVOKEINTERFACE);
        mv.visitInsn(returnOpcode);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
    }

    /** {@code static <fn> name() { return <impl>; }} through LambdaMetafactory. */
    static void emitMethodRef(ClassWriter cw, String name, String fnDesc, String samName, String samDesc,
                              Handle impl, String instantiatedDesc) {
        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, name, "()" + fnDesc, null, null);
        mv.visitCode();
        mv.visitInvokeDynamicInsn(samName, "()" + fnDesc, LMF_HANDLE,
                Type.getMethodType(samDesc), impl, Type.getMethodType(instantiatedDesc));
        mv.visitInsn(Opcodes.ARETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
    }

    static byte[] transform(String internalName, ClassWriter cw) throws Exception {
        cw.visitEnd();
        return new RewindClassTransformer().transform(
                null, JvmsemTestSupport.class.getClassLoader(), internalName, null, null, cw.toByteArray());
    }

    static Class<?> define(String binaryName, byte[] bytes) throws Exception {
        ClassLoader cl = new ClassLoader(JvmsemTestSupport.class.getClassLoader()) {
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

    /** Names of RewindHooks methods referenced anywhere in the class: call instructions and indy handle arguments. */
    static List<String> hookReferences(byte[] classBytes) {
        List<String> refs = new ArrayList<>();
        new ClassReader(classBytes).accept(new ClassVisitor(Opcodes.ASM9) {
            @Override
            public MethodVisitor visitMethod(int access, String name, String desc, String sig, String[] ex) {
                return new MethodVisitor(Opcodes.ASM9) {
                    @Override
                    public void visitMethodInsn(int op, String owner, String mName, String mDesc, boolean itf) {
                        if ("dev/rewind/rt/RewindHooks".equals(owner)) {
                            refs.add(mName);
                        }
                    }

                    @Override
                    public void visitInvokeDynamicInsn(String n, String d, Handle bsm, Object... args) {
                        for (Object a : args) {
                            if (a instanceof Handle && "dev/rewind/rt/RewindHooks".equals(((Handle) a).getOwner())) {
                                refs.add(((Handle) a).getName());
                            }
                        }
                    }
                };
            }
        }, 0);
        return refs;
    }

    /** The exception a static one-argument call throws, or an AssertionError naming what it returned. */
    static Throwable thrownBy(Method m, Object arg) {
        try {
            return new AssertionError("returned " + m.invoke(null, arg));
        } catch (InvocationTargetException e) {
            return e.getCause();
        } catch (IllegalAccessException e) {
            return e;
        }
    }
}
