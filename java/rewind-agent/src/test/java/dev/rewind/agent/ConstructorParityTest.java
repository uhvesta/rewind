package dev.rewind.agent;

import dev.rewind.rt.RewindInstrumentationCoverage;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.MethodVisitor;

import java.io.File;
import java.io.InputStream;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.net.URL;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.objectweb.asm.Opcodes.*;

/**
 * A1:BC-01: JDK types are substituted by Rewind replacements (superclass, NEW, constructor calls, constructor
 * handles) only when the replacement declares every constructor the class uses, decided once per class; and the
 * replacements match the JDK constructor set on every JDK the harness can find.
 */
class ConstructorParityTest {

    @BeforeEach
    void resetCoverage() {
        RewindInstrumentationCoverage.resetForTest();
    }

    /** Defines classes from bytes it is handed; serves no class files as resources. */
    private static final class ResourcelessLoader extends ClassLoader {
        private final Map<String, byte[]> pending = new HashMap<>();

        ResourcelessLoader() {
            super(ConstructorParityTest.class.getClassLoader());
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

    private static RewindInstrumentationCoverage.Gap gapFor(String className) {
        for (RewindInstrumentationCoverage.Gap g : RewindInstrumentationCoverage.snapshot()) {
            if (className.equals(g.className)) {
                return g;
            }
        }
        return null;
    }

    // -------------------------------------------------------------------------
    // A1:BC-01: constructor substitution must be atomic and checked
    // -------------------------------------------------------------------------

    /** A JDK subclass whose only constructor calls {@code super.<init>(superCtorDesc)} with null arguments. */
    private static byte[] jdkSubclass(String name, String superName, String superCtorDesc, boolean extraUses) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(V1_8, ACC_PUBLIC | ACC_SUPER, name, null, superName, null);
        MethodVisitor init = cw.visitMethod(ACC_PUBLIC, "<init>", "()V", null, new String[]{"java/io/IOException"});
        init.visitCode();
        init.visitVarInsn(ALOAD, 0);
        for (org.objectweb.asm.Type arg : org.objectweb.asm.Type.getArgumentTypes(superCtorDesc)) {
            init.visitInsn(ACONST_NULL);
            init.visitTypeInsn(CHECKCAST, arg.getInternalName());
        }
        init.visitMethodInsn(INVOKESPECIAL, superName, "<init>", superCtorDesc, false);
        init.visitInsn(RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();
        if (extraUses) {
            // NEW + <init>()V and a constructor handle on the same owner.
            MethodVisitor m = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "make", "()Ljava/lang/Object;", null,
                    new String[]{"java/io/IOException"});
            m.visitCode();
            m.visitTypeInsn(NEW, superName);
            m.visitInsn(DUP);
            m.visitMethodInsn(INVOKESPECIAL, superName, "<init>", "()V", false);
            m.visitInsn(ARETURN);
            m.visitMaxs(0, 0);
            m.visitEnd();
            MethodVisitor f = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "factory", "()Ljava/util/concurrent/Callable;",
                    null, null);
            f.visitCode();
            f.visitInvokeDynamicInsn("call", "()Ljava/util/concurrent/Callable;",
                    new org.objectweb.asm.Handle(H_INVOKESTATIC, "java/lang/invoke/LambdaMetafactory", "metafactory",
                            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;"
                                    + "Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;"
                                    + "Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/CallSite;", false),
                    org.objectweb.asm.Type.getType("()Ljava/lang/Object;"),
                    new org.objectweb.asm.Handle(H_NEWINVOKESPECIAL, superName, "<init>", "()V", false),
                    org.objectweb.asm.Type.getType("()L" + superName + ";"));
            f.visitInsn(ARETURN);
            f.visitMaxs(0, 0);
            f.visitEnd();
        }
        cw.visitEnd();
        return cw.toByteArray();
    }

    private static String latin1(byte[] bytes) {
        return new String(bytes, java.nio.charset.StandardCharsets.ISO_8859_1);
    }

    @Test
    void socketImplConstructorIsSubstitutedNow() throws Exception {
        String name = "sound/Sock";
        byte[] out = new RewindClassTransformer().transform(
                new ResourcelessLoader(), name, null, null,
                jdkSubclass(name, "java/net/Socket", "(Ljava/net/SocketImpl;)V", false));
        assertNotNull(out);
        assertEquals("dev/rewind/rt/RewindSocket", new org.objectweb.asm.ClassReader(out).getSuperName());
        assertNull(gapFor(name), String.valueOf(RewindInstrumentationCoverage.snapshot()));
        ResourcelessLoader loader = new ResourcelessLoader();
        loader.add(name, out);
        Object sock = loader.loadClass("sound.Sock").getConstructor().newInstance();
        assertTrue(sock instanceof java.net.Socket);
        ((java.net.Socket) sock).close();
    }

    @Test
    void missingReplacementConstructorSkipsOwnerForWholeClass() throws Exception {
        org.junit.jupiter.api.Assumptions.assumeTrue(Runtime.version().feature() >= 12,
                "protected ServerSocket(SocketImpl) exists on JDK 12+");
        RewindInstrumentationCoverage.resetForTest();
        String name = "sound/Srv";
        byte[] out = new RewindClassTransformer().transform(
                new ResourcelessLoader(), name, null, null,
                jdkSubclass(name, "java/net/ServerSocket", "(Ljava/net/SocketImpl;)V", true));
        assertNotNull(out);
        assertEquals("java/net/ServerSocket", new org.objectweb.asm.ClassReader(out).getSuperName());
        assertTrue(!latin1(out).contains("RewindServerSocket"),
                "no half substitution: superclass, NEW, <init> and handle keep java/net/ServerSocket");
        RewindInstrumentationCoverage.Gap gap = gapFor(name);
        assertNotNull(gap, String.valueOf(RewindInstrumentationCoverage.snapshot()));
        assertEquals(RewindInstrumentationCoverage.KIND_DEGRADED, gap.kind);
        assertEquals("ctor_substitution_skipped: java/net/ServerSocket.<init>(Ljava/net/SocketImpl;)V", gap.reason);
        ResourcelessLoader loader = new ResourcelessLoader();
        loader.add(name, out);
        Class<?> srv = Class.forName("sound.Srv", true, loader); // links, so the class verifies
        Object made = srv.getMethod("make").invoke(null);
        assertEquals(java.net.ServerSocket.class, made.getClass());
        ((java.net.ServerSocket) made).close();
    }

    @Test
    void otherOwnersStillSubstitutedWhenOneIsSkipped() throws Exception {
        org.junit.jupiter.api.Assumptions.assumeTrue(Runtime.version().feature() >= 12);
        String name = "sound/Mixed";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(V1_8, ACC_PUBLIC | ACC_SUPER, name, null, "java/net/ServerSocket", null);
        MethodVisitor init = cw.visitMethod(ACC_PUBLIC, "<init>", "()V", null, new String[]{"java/io/IOException"});
        init.visitCode();
        init.visitVarInsn(ALOAD, 0);
        init.visitInsn(ACONST_NULL);
        init.visitMethodInsn(INVOKESPECIAL, "java/net/ServerSocket", "<init>", "(Ljava/net/SocketImpl;)V", false);
        init.visitInsn(RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();
        MethodVisitor m = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "lock", "()Ljava/lang/Object;", null, null);
        m.visitCode();
        m.visitTypeInsn(NEW, "java/util/concurrent/locks/ReentrantLock");
        m.visitInsn(DUP);
        m.visitMethodInsn(INVOKESPECIAL, "java/util/concurrent/locks/ReentrantLock", "<init>", "()V", false);
        m.visitInsn(ARETURN);
        m.visitMaxs(0, 0);
        m.visitEnd();
        cw.visitEnd();
        byte[] out = new RewindClassTransformer().transform(new ResourcelessLoader(), name, null, null,
                cw.toByteArray());
        assertNotNull(out);
        assertEquals("java/net/ServerSocket", new org.objectweb.asm.ClassReader(out).getSuperName());
        assertTrue(latin1(out).contains("dev/rewind/rt/RewindReentrantLock"), "unrelated owner still substituted");
    }

    /**
     * Per-JDK constructor parity of every (JDK type, replacement) pair the transformer substitutes, checked in a
     * subprocess on each JDK the differential harness can find, with the agent jar (multi-release) on the class
     * path. Only {@code ServerSocket(SocketImpl)} (protected, JDK 12+) may be missing; the guard above covers it.
     */
    @Test
    void replacementConstructorParityOnEveryJdk() throws Exception {
        Path agentJar = (Path) harness("locateAgentJar");
        org.junit.jupiter.api.Assumptions.assumeTrue(agentJar != null, "rewind-agent-all.jar not built");
        @SuppressWarnings("unchecked")
        Map<Integer, Object> jdks = (Map<Integer, Object>) harness("discoverJdks");
        assertTrue(!jdks.isEmpty());
        List<String> pairs = new ArrayList<>();
        for (Map.Entry<String, String> e : new java.util.TreeMap<>(RewindClassTransformer.constructorSubstitutions())
                .entrySet()) {
            pairs.add(e.getKey());
            pairs.add(e.getValue());
        }
        Path work = Files.createTempDirectory("ctor-parity-");
        List<String> failures = new ArrayList<>();
        for (Map.Entry<Integer, Object> jdk : jdks.entrySet()) {
            int major = jdk.getKey();
            Field homeField = jdk.getValue().getClass().getDeclaredField("home");
            homeField.setAccessible(true);
            Path home = (Path) homeField.get(jdk.getValue());
            Path dir = Files.createDirectories(work.resolve("jdk" + major));
            Path src = dir.resolve("CtorParity.java");
            Files.writeString(src, PARITY_MAIN);
            run(dir, List.of(home.resolve("bin/javac").toString(), "-d", dir.toString(), src.toString()));
            List<String> cmd = new ArrayList<>(List.of(home.resolve("bin/java").toString(), "-cp",
                    dir + File.pathSeparator + agentJar, "CtorParity"));
            cmd.addAll(pairs);
            String out = run(dir, cmd);
            List<String> missing = new ArrayList<>();
            for (String line : out.split("\\R")) {
                if (line.startsWith("MISSING ") || line.startsWith("UNRESOLVED ") || line.startsWith("NOT_SUBCLASS ")) {
                    missing.add(line);
                }
            }
            List<String> expected = major >= 12
                    ? List.of("MISSING java/net/ServerSocket (Ljava/net/SocketImpl;)V")
                    : List.of();
            System.out.println("ctor parity jdk" + major + ": " + missing);
            if (!out.contains("PARITY_DONE") || !missing.equals(expected)) {
                failures.add("jdk" + major + " (" + home + "): expected " + expected + " got " + missing + "\n" + out);
            }
        }
        assertTrue(failures.isEmpty(), String.join("\n", failures));
    }

    private static Object harness(String method) throws Exception {
        Method m = SemanticsDifferentialTest.class.getDeclaredMethod(method);
        m.setAccessible(true);
        return m.invoke(null);
    }

    private static String run(Path dir, List<String> cmd) throws Exception {
        Process p = new ProcessBuilder(cmd).directory(dir.toFile()).redirectErrorStream(true).start();
        String out = new String(p.getInputStream().readAllBytes(), java.nio.charset.StandardCharsets.UTF_8);
        assertTrue(p.waitFor(60, java.util.concurrent.TimeUnit.SECONDS), "timeout: " + cmd);
        assertEquals(0, p.exitValue(), cmd + "\n" + out);
        return out;
    }

    private static final String PARITY_MAIN = String.join("\n",
            "import java.lang.reflect.Constructor;",
            "import java.lang.reflect.Modifier;",
            "import java.util.HashSet;",
            "import java.util.Set;",
            "public class CtorParity {",
            "    public static void main(String[] a) throws Exception {",
            "        for (int i = 0; i + 1 < a.length; i += 2) {",
            "            Class<?> o = Class.forName(a[i].replace('/', '.'), false, null);",
            "            Class<?> r;",
            "            try {",
            "                r = Class.forName(a[i + 1].replace('/', '.'), false, CtorParity.class.getClassLoader());",
            "            } catch (Throwable t) {",
            "                System.out.println(\"UNRESOLVED \" + a[i + 1] + \" \" + t);",
            "                continue;",
            "            }",
            "            if (!o.isAssignableFrom(r)) System.out.println(\"NOT_SUBCLASS \" + a[i + 1]);",
            "            Set<String> have = new HashSet<String>();",
            "            for (Constructor<?> c : r.getDeclaredConstructors()) if (visible(c)) have.add(desc(c));",
            "            for (Constructor<?> c : o.getDeclaredConstructors()) {",
            "                if (visible(c) && !have.contains(desc(c))) System.out.println(\"MISSING \" + a[i] + \" \" + desc(c));",
            "            }",
            "        }",
            "        System.out.println(\"PARITY_DONE \" + System.getProperty(\"java.version\"));",
            "    }",
            "    static boolean visible(Constructor<?> c) {",
            "        return (c.getModifiers() & (Modifier.PUBLIC | Modifier.PROTECTED)) != 0;",
            "    }",
            "    static String desc(Constructor<?> c) {",
            "        StringBuilder sb = new StringBuilder(\"(\");",
            "        for (Class<?> p : c.getParameterTypes()) sb.append(d(p));",
            "        return sb.append(\")V\").toString();",
            "    }",
            "    static String d(Class<?> p) {",
            "        if (p.isArray()) return \"[\" + d(p.getComponentType());",
            "        if (p == int.class) return \"I\";",
            "        if (p == long.class) return \"J\";",
            "        if (p == boolean.class) return \"Z\";",
            "        if (p == byte.class) return \"B\";",
            "        if (p == char.class) return \"C\";",
            "        if (p == short.class) return \"S\";",
            "        if (p == float.class) return \"F\";",
            "        if (p == double.class) return \"D\";",
            "        return \"L\" + p.getName().replace('.', '/') + \";\";",
            "    }",
            "}",
            "");
}
