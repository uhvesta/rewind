package dev.rewind.agent;

import dev.rewind.rt.RewindHooks;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.MethodVisitor;

import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.HashMap;
import java.util.Map;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.objectweb.asm.Opcodes.ACC_PUBLIC;
import static org.objectweb.asm.Opcodes.ALOAD;
import static org.objectweb.asm.Opcodes.INVOKESPECIAL;
import static org.objectweb.asm.Opcodes.RETURN;
import static org.objectweb.asm.Opcodes.V1_8;

/**
 * Regression tests for F-JVMSEM-42: bytecode and jar cache keys always include the
 * SHA-256 fingerprint of the transformer and transform-helper class bytes.
 */
@Timeout(20)
public class BytecodeCacheTransformerKeyTest {

    private static final String FIXED_JAR_SHA256 =
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    private static final String[] PROPS = {
            "rewind.bytecodeCache", "rewind.bytecodeCacheDir", "rewind.granularity", "rewind.jarCacheDir"
    };

    private final Map<String, String> savedProps = new HashMap<>();

    @BeforeEach
    void saveAndReset() {
        for (String p : PROPS) {
            savedProps.put(p, System.getProperty(p));
            System.clearProperty(p);
        }
        resetCaches();
    }

    @AfterEach
    void restoreAndReset() {
        for (String p : PROPS) {
            String prev = savedProps.get(p);
            if (prev == null) {
                System.clearProperty(p);
            } else {
                System.setProperty(p, prev);
            }
        }
        resetCaches();
    }

    private static void resetCaches() {
        RewindClassTransformer.resetAgentFingerprintCacheForTest();
        ClassSummaryIndex.resetCacheForTest();
        RewindHooks.resetInvalidatedFieldsForTest();
        PreTransformedJarCache.resetForTests();
        BytecodeCache.resetForTests();
    }

    private static byte[] minimalClassBytes(String internalName) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(V1_8, ACC_PUBLIC, internalName, null, "java/lang/Object", null);
        MethodVisitor mv = cw.visitMethod(ACC_PUBLIC, "<init>", "()V", null, null);
        mv.visitCode();
        mv.visitVarInsn(ALOAD, 0);
        mv.visitMethodInsn(INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        mv.visitInsn(RETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
        cw.visitEnd();
        return cw.toByteArray();
    }

    private static ClassLoader loaderWithMutatedClass(ClassLoader delegate, String classSimpleName) {
        final String targetRes = "dev/rewind/agent/" + classSimpleName + ".class";
        return new ClassLoader(delegate) {
            @Override
            public InputStream getResourceAsStream(String name) {
                if (!targetRes.equals(name)) {
                    return delegate.getResourceAsStream(name);
                }
                try (InputStream in = delegate.getResourceAsStream(name)) {
                    if (in == null) {
                        return new ByteArrayInputStream(new byte[] { 1, 2, 3, 4 });
                    }
                    ByteArrayOutputStream baos = new ByteArrayOutputStream();
                    byte[] buf = new byte[4096];
                    int n;
                    while ((n = in.read(buf)) >= 0) {
                        if (n > 0) {
                            baos.write(buf, 0, n);
                        }
                    }
                    byte[] orig = baos.toByteArray();
                    byte[] mutated = new byte[orig.length + 1];
                    System.arraycopy(orig, 0, mutated, 0, orig.length);
                    mutated[orig.length] = (byte) 0x5A;
                    return new ByteArrayInputStream(mutated);
                } catch (IOException e) {
                    throw new RuntimeException(e);
                }
            }
        };
    }

    @Test
    void currentAgentFingerprintIncludesTransformerDigestAndIsStable() {
        String fp1 = RewindClassTransformer.currentAgentFingerprint();
        String fp2 = RewindClassTransformer.currentAgentFingerprint();
        assertNotNull(fp1);
        assertTrue(fp1.contains(":tx="), "expected :tx= in fingerprint: " + fp1);
        assertEquals(fp1, fp2);
        int idx = fp1.indexOf(":tx=");
        String txPart = fp1.substring(idx + 4);
        assertEquals(32, txPart.length(), "expected 32 hex chars in tx digest: " + fp1);
    }

    @Test
    void transformerAndHelperByteChangesInvalidateCacheKeysEvenWithFixedJarFingerprint() {
        ClassLoader baseLoader = RewindClassTransformer.class.getClassLoader();
        String fpBaseline = RewindClassTransformer.computeEffectiveAgentFingerprint(FIXED_JAR_SHA256, baseLoader);
        assertTrue(fpBaseline.startsWith(FIXED_JAR_SHA256 + ":tx="), fpBaseline);

        byte[] rawClass = minimalClassBytes("com/acme/CacheKeyTarget");
        byte[] fakeJar = "jar-bytes".getBytes(StandardCharsets.UTF_8);
        String flags = RewindClassTransformer.currentJarTransformFlags();

        String baseBcKey = BytecodeCache.computeKey(rawClass, fpBaseline, flags);
        String baseJarKey = PreTransformedJarCache.computeJarKey(fakeJar, fpBaseline, flags);

        String[] watchedClasses = {
                "RewindClassTransformer",
                "RewindClassTransformer$RewindMethodVisitor",
                "TwoPassMethodAnalyzer"
        };
        for (String watched : watchedClasses) {
            ClassLoader mutatedLoader = loaderWithMutatedClass(baseLoader, watched);
            String fpMutated = RewindClassTransformer.computeEffectiveAgentFingerprint(FIXED_JAR_SHA256, mutatedLoader);
            assertTrue(fpMutated.startsWith(FIXED_JAR_SHA256 + ":tx="), fpMutated);
            assertNotEquals(fpBaseline, fpMutated, "Mutating " + watched + " must change effective fingerprint");
            assertNotEquals(baseBcKey, BytecodeCache.computeKey(rawClass, fpMutated, flags),
                    "Mutating " + watched + " must change BytecodeCache key");
            assertNotEquals(baseJarKey, PreTransformedJarCache.computeJarKey(fakeJar, fpMutated, flags),
                    "Mutating " + watched + " must change PreTransformedJarCache key");
        }
    }

    @Test
    void diskBytecodeCacheDoesNotServeStaleBytesWhenTransformerChanges(@TempDir Path tmp) {
        System.setProperty("rewind.bytecodeCache", "true");
        System.setProperty("rewind.bytecodeCacheDir", tmp.toString());

        ClassLoader loaderA = RewindClassTransformer.class.getClassLoader();
        ClassLoader loaderB = loaderWithMutatedClass(loaderA, "RewindClassTransformer$RewindMethodVisitor");

        String fpOld = RewindClassTransformer.computeEffectiveAgentFingerprint(FIXED_JAR_SHA256, loaderA);
        String fpNew = RewindClassTransformer.computeEffectiveAgentFingerprint(FIXED_JAR_SHA256, loaderB);
        assertNotEquals(fpOld, fpNew);

        byte[] rawClass = minimalClassBytes("com/acme/DiskCacheTarget");
        byte[] transformedClass = minimalClassBytes("com/acme/DiskCacheTargetTransformed");
        String flags = RewindClassTransformer.currentJarTransformFlags();

        String oldKey = BytecodeCache.computeKey(rawClass, fpOld, flags);
        String newKey = BytecodeCache.computeKey(rawClass, fpNew, flags);
        assertNotEquals(oldKey, newKey);

        BytecodeCache.put(oldKey, transformedClass);
        // Simulate a fresh JVM by clearing L1 while keeping disk cache intact.
        BytecodeCache.resetForTests();

        assertNotNull(BytecodeCache.get(oldKey), "L2 disk cache should serve matching fingerprint key");
        assertNull(BytecodeCache.get(newKey), "L2 disk cache must miss when transformer fingerprint changes");
    }
}
