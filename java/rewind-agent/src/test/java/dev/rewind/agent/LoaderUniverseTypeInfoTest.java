package dev.rewind.agent;

import org.junit.jupiter.api.Test;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Opcodes;

import java.io.InputStream;
import java.net.URL;
import java.net.URLClassLoader;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

/**
 * A1:CL-04: type metadata must come from the defining loader's own class universe. Loader caches are
 * keyed by identity, and a loader that cannot serve a class's bytes yields "unknown" instead of the
 * system loader's same-named class.
 */
public class LoaderUniverseTypeInfoTest {
    /** Present on the system class path with superclass {@link SysBase}. */
    public static class SysBase {
    }

    public static class SysWidget extends SysBase {
    }

    /** Distinct loaders that claim equality, as some framework loaders do. */
    static final class EqualLoader extends ClassLoader {
        EqualLoader() {
            super(null);
        }

        @Override
        public boolean equals(Object o) {
            return o instanceof EqualLoader;
        }

        @Override
        public int hashCode() {
            return 42;
        }
    }

    /** Defines classes from memory (child-first) and exposes no class-file resources. */
    static final class ResourceLessLoader extends ClassLoader {
        ResourceLessLoader() {
            super(null);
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

    private static final String SYS_WIDGET = LoaderUniverseTypeInfoTest.class.getName().replace('.', '/') + "$SysWidget";
    private static final String SYS_BASE = LoaderUniverseTypeInfoTest.class.getName().replace('.', '/') + "$SysBase";

    @Test
    void typeInfoCacheIsKeyedByLoaderIdentityNotEquality() {
        EqualLoader l1 = new EqualLoader();
        EqualLoader l2 = new EqualLoader();
        assertEquals(l1, l2);
        RewindTypeFilter.cacheTypeInfo(l1, "cl04/X", "cl04/OnlyInL1", new String[0], false);
        assertEquals("cl04/OnlyInL1", RewindTypeFilter.readTypeInfo(l1, "cl04/X").superName);
        assertNull(RewindTypeFilter.readTypeInfo(l2, "cl04/X"),
                "an equal-but-distinct loader must not see another loader's metadata");
    }

    @Test
    void fieldMetaCacheIsKeyedByLoaderIdentityNotEquality() {
        ClassWriter cw = new ClassWriter(0);
        cw.visit(Opcodes.V1_8, Opcodes.ACC_PUBLIC, "cl04/Y", null, "java/lang/Object", null);
        cw.visitField(Opcodes.ACC_PRIVATE | Opcodes.ACC_FINAL, "f", "I", null, null).visitEnd();
        cw.visitEnd();
        FieldMetaCache cache = new FieldMetaCache();
        EqualLoader l1 = new EqualLoader();
        EqualLoader l2 = new EqualLoader();
        cache.registerClassFromBytes(l1, "cl04/Y", cw.toByteArray());
        assertTrue(cache.shouldSkipField(l1, "cl04/Y", "f"));
        assertFalse(cache.shouldSkipField(l2, "cl04/Y", "f"),
                "final-field metadata of l1's cl04/Y must not leak to l2");
    }

    @Test
    void resourceLessLoaderGetsUnknownInsteadOfSystemCopy() {
        ResourceLessLoader loader = new ResourceLessLoader();
        assertNull(RewindTypeFilter.readTypeInfo(loader, SYS_WIDGET),
                "the system loader's same-named class is a different universe");
        assertFalse(RewindTypeFilter.isAssignableType(loader, SYS_WIDGET, SYS_BASE),
                "unknown hierarchy is never treated as an established subtype");
    }

    @Test
    void delegatingLoaderAndBootstrapTypesStillResolve() throws Exception {
        try (URLClassLoader child = new URLClassLoader(new URL[0], ClassLoader.getSystemClassLoader())) {
            RewindTypeFilter.TypeInfo info = RewindTypeFilter.readTypeInfo(child, SYS_WIDGET);
            assertNotNull(info, "a loader that delegates to the system loader serves its bytes");
            assertEquals(SYS_BASE, info.superName);
        }
        RewindTypeFilter.TypeInfo list = RewindTypeFilter.readTypeInfo(new ResourceLessLoader(), "java/util/ArrayList");
        assertNotNull(list, "java/* always resolves through the bootstrap universe");
        assertEquals("java/util/AbstractList", list.superName);
    }
}
