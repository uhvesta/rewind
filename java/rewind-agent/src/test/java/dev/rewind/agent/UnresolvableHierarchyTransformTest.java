package dev.rewind.agent;

import dev.rewind.rt.RewindInstrumentationCoverage;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Label;
import org.objectweb.asm.MethodVisitor;

import java.io.InputStream;
import java.lang.reflect.Method;
import java.net.URL;
import java.util.HashMap;
import java.util.Map;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.objectweb.asm.Opcodes.*;

/**
 * A1:BC-04: frame computation must never guess {@code java/lang/Object} as a common superclass. When the defining
 * loader cannot describe a type, the transform is abandoned (class defined as supplied) and a coverage gap recorded.
 */
class UnresolvableHierarchyTransformTest {

    @BeforeEach
    void resetCoverage() {
        RewindInstrumentationCoverage.resetForTest();
    }

    // -------------------------------------------------------------------------
    // A1:BC-04: never guess java/lang/Object as a common superclass
    // -------------------------------------------------------------------------

    private static final String BASE = "sound/Base";
    private static final String SUB_B = "sound/B";
    private static final String SUB_C = "sound/C";
    private static final String MERGE = "sound/Merge";

    /** Defines classes from bytes it is handed; serves no class files as resources (like many custom loaders). */
    private static final class ResourcelessLoader extends ClassLoader {
        private final Map<String, byte[]> pending = new HashMap<>();

        ResourcelessLoader() {
            super(UnresolvableHierarchyTransformTest.class.getClassLoader());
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

    private static byte[] simpleClass(String name, String superName, boolean withN) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS);
        cw.visit(V1_8, ACC_PUBLIC | ACC_SUPER, name, null, superName, null);
        MethodVisitor init = cw.visitMethod(ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(ALOAD, 0);
        init.visitMethodInsn(INVOKESPECIAL, superName, "<init>", "()V", false);
        init.visitInsn(RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();
        if (withN) {
            MethodVisitor n = cw.visitMethod(ACC_PUBLIC, "n", "()I", null, null);
            n.visitCode();
            n.visitInsn(ICONST_4);
            n.visitInsn(IRETURN);
            n.visitMaxs(0, 0);
            n.visitEnd();
        }
        cw.visitEnd();
        return cw.toByteArray();
    }

    /** {@code static synchronized int go(boolean c) { Base b = c ? new B() : new C(); return b.n(); }} */
    private static byte[] mergeClass() {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES) {
            @Override
            protected String getCommonSuperClass(String a, String b) {
                return BASE;
            }
        };
        cw.visit(V1_8, ACC_PUBLIC | ACC_SUPER, MERGE, null, "java/lang/Object", null);
        MethodVisitor m = cw.visitMethod(ACC_PUBLIC | ACC_STATIC | ACC_SYNCHRONIZED, "go", "(Z)I", null, null);
        m.visitCode();
        Label elseL = new Label();
        Label join = new Label();
        m.visitVarInsn(ILOAD, 0);
        m.visitJumpInsn(IFEQ, elseL);
        m.visitTypeInsn(NEW, SUB_B);
        m.visitInsn(DUP);
        m.visitMethodInsn(INVOKESPECIAL, SUB_B, "<init>", "()V", false);
        m.visitJumpInsn(GOTO, join);
        m.visitLabel(elseL);
        m.visitTypeInsn(NEW, SUB_C);
        m.visitInsn(DUP);
        m.visitMethodInsn(INVOKESPECIAL, SUB_C, "<init>", "()V", false);
        m.visitLabel(join);
        m.visitVarInsn(ASTORE, 1);
        m.visitVarInsn(ALOAD, 1);
        m.visitMethodInsn(INVOKEVIRTUAL, BASE, "n", "()I", false);
        m.visitInsn(IRETURN);
        m.visitMaxs(0, 0);
        m.visitEnd();
        cw.visitEnd();
        return cw.toByteArray();
    }

    private static byte[] transformOrOriginal(RewindClassTransformer t, ResourcelessLoader loader, String name,
                                              byte[] bytes) {
        byte[] out = t.transform(loader, name, null, null, bytes);
        return out != null ? out : bytes;
    }

    private static int invokeGo(ClassLoader loader, boolean choose) throws Exception {
        Method go = loader.loadClass(MERGE.replace('/', '.')).getMethod("go", boolean.class);
        return (Integer) go.invoke(null, choose);
    }

    private static RewindInstrumentationCoverage.Gap gapFor(String className) {
        for (RewindInstrumentationCoverage.Gap g : RewindInstrumentationCoverage.snapshot()) {
            if (className.equals(g.className)) {
                return g;
            }
        }
        return null;
    }

    @Test
    void unknownHierarchyAbandonsTransformAndRecordsGap() throws Exception {
        RewindClassTransformer t = new RewindClassTransformer();
        ResourcelessLoader loader = new ResourcelessLoader();
        byte[] merge = mergeClass();

        // Merge is defined before B and C: the loader cannot describe them, so nothing may be guessed.
        assertNull(t.transform(loader, MERGE, null, null, merge), "transform must leave the class as supplied");
        RewindInstrumentationCoverage.Gap gap = gapFor(MERGE);
        assertNotNull(gap, "coverage gap recorded: " + RewindInstrumentationCoverage.snapshot());
        assertTrue(gap.isUninstrumented());
        assertTrue(gap.reason.startsWith("unresolvable_hierarchy: "), gap.reason);
        assertTrue(gap.reason.contains(SUB_B) && gap.reason.contains(SUB_C), gap.reason);

        loader.add(BASE, transformOrOriginal(t, loader, BASE, simpleClass(BASE, "java/lang/Object", true)));
        loader.add(SUB_B, transformOrOriginal(t, loader, SUB_B, simpleClass(SUB_B, BASE, false)));
        loader.add(SUB_C, transformOrOriginal(t, loader, SUB_C, simpleClass(SUB_C, BASE, false)));
        loader.add(MERGE, merge);
        // The untransformed class verifies and runs.
        assertEquals(4, invokeGo(loader, true));
        assertEquals(4, invokeGo(loader, false));
    }

    @Test
    void hierarchyDescribedBySameLoaderTransforms() throws Exception {
        RewindClassTransformer t = new RewindClassTransformer();
        ResourcelessLoader loader = new ResourcelessLoader();
        // Base, B and C pass through the transformer first, which caches their hierarchy for this loader.
        loader.add(BASE, transformOrOriginal(t, loader, BASE, simpleClass(BASE, "java/lang/Object", true)));
        loader.add(SUB_B, transformOrOriginal(t, loader, SUB_B, simpleClass(SUB_B, BASE, false)));
        loader.add(SUB_C, transformOrOriginal(t, loader, SUB_C, simpleClass(SUB_C, BASE, false)));
        byte[] transformed = t.transform(loader, MERGE, null, null, mergeClass());
        assertNotNull(transformed, "hierarchy is known, the class must be instrumented: "
                + RewindInstrumentationCoverage.snapshot());
        assertNull(gapFor(MERGE));
        loader.add(MERGE, transformed);
        assertEquals(4, invokeGo(loader, true));
        assertEquals(4, invokeGo(loader, false));
    }

    @Test
    void commonSuperClassNeverGuessesObject() {
        ClassLoader loader = new ClassLoader(null) {};
        RewindTypeFilter.cacheTypeInfo(loader, "cs/Base", "java/lang/Object", new String[0], false);
        RewindTypeFilter.cacheTypeInfo(loader, "cs/B", "cs/Base", new String[0], false);
        RewindTypeFilter.cacheTypeInfo(loader, "cs/C", "cs/Base", new String[0], false);
        RewindTypeFilter.cacheTypeInfo(loader, "cs/Iface", "java/lang/Object", new String[0], true);
        // cs/X extends cs/Missing (unknown) extends ...: the walk must not stop early and answer Object.
        RewindTypeFilter.cacheTypeInfo(loader, "cs/X", "cs/Missing", new String[0], false);
        RewindClassTransformer.LoaderAwareClassWriter w =
                new RewindClassTransformer.LoaderAwareClassWriter(0, loader);

        assertEquals("cs/Base", w.getCommonSuperClass("cs/B", "cs/C"));
        assertEquals("cs/Base", w.getCommonSuperClass("cs/B", "cs/Base"));
        assertEquals("java/lang/Object", w.getCommonSuperClass("cs/B", "java/lang/String"));
        assertEquals("java/lang/Object", w.getCommonSuperClass("cs/Iface", "cs/Unknown"));
        assertThrows(RewindClassTransformer.UnresolvableHierarchyException.class,
                () -> w.getCommonSuperClass("cs/Unknown1", "cs/Unknown2"));
        assertThrows(RewindClassTransformer.UnresolvableHierarchyException.class,
                () -> w.getCommonSuperClass("cs/B", "cs/Unknown"));
        assertThrows(RewindClassTransformer.UnresolvableHierarchyException.class,
                () -> w.getCommonSuperClass("cs/X", "cs/B"));
        assertThrows(RewindClassTransformer.UnresolvableHierarchyException.class,
                () -> w.getCommonSuperClass("cs/B", "cs/X"));
    }
}
