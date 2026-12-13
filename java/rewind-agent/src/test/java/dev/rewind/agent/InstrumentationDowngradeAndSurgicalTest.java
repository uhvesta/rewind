package dev.rewind.agent;

import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindInstrumentationCoverage;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Label;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.tree.AbstractInsnNode;
import org.objectweb.asm.tree.ClassNode;
import org.objectweb.asm.tree.MethodInsnNode;
import org.objectweb.asm.tree.MethodNode;

import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.Collections;
import java.util.HashMap;
import java.util.List;
import java.util.Map;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotEquals;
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
 * Regression tests for F-JVMSEM-40 (PF-01, PF-02, PF-06, PF-07) and JVMS Modified UTF-8 decoding.
 */
@Timeout(30)
public class InstrumentationDowngradeAndSurgicalTest {

    private static final String[] PROPS = {
            "rewind.bytecodeCache", "rewind.bytecodeCacheDir", "rewind.granularity",
            "rewind.lineSteps", "rewind.staleReads", "rewind.staticUndoLog",
            "rewind.include", "rewind.exclude", "rewind.targetBciSet",
            "rewind.strategy", "rewind.jarCacheDir"
    };

    private final Map<String, String> savedProps = new HashMap<>();

    @BeforeEach
    void saveAndReset() {
        for (String p : PROPS) {
            savedProps.put(p, System.getProperty(p));
            System.clearProperty(p);
        }
        resetState();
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
        resetState();
    }

    private static void resetState() {
        RewindInstrumentationCoverage.resetForTest();
        RewindClassTransformer.resetSurgicalResolutionForTest();
        RewindClassTransformer.resetAgentFingerprintCacheForTest();
        ClassSummaryIndex.resetCacheForTest();
        RewindHooks.resetInvalidatedFieldsForTest();
        PreTransformedJarCache.resetForTests();
        BytecodeCache.resetForTests();
    }

    private static RewindClassTransformer newTransformer() {
        return new RewindClassTransformer(Collections.<String>emptySet(), "", "");
    }

    private static byte[] generateCounterClass(String internalName, String methodName, int repetitions) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(V1_8, ACC_PUBLIC, internalName, null, "java/lang/Object", null);
        cw.visitSource(internalName.substring(internalName.lastIndexOf('/') + 1) + ".java", null);
        cw.visitField(ACC_PUBLIC, "count", "I", null, null).visitEnd();

        MethodVisitor init = cw.visitMethod(ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(ALOAD, 0);
        init.visitMethodInsn(INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitInsn(RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();

        MethodVisitor mv = cw.visitMethod(ACC_PUBLIC, methodName, "()V", null, null);
        mv.visitCode();
        Label start = new Label();
        mv.visitLabel(start);
        mv.visitLineNumber(10, start);
        for (int i = 0; i < repetitions; i++) {
            mv.visitVarInsn(ALOAD, 0);
            mv.visitInsn(DUP);
            mv.visitFieldInsn(GETFIELD, internalName, "count", "I");
            mv.visitInsn(ICONST_1);
            mv.visitInsn(IADD);
            mv.visitFieldInsn(PUTFIELD, internalName, "count", "I");
        }
        mv.visitInsn(RETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }

    private static ClassNode parseClass(byte[] bytes) {
        ClassNode cn = new ClassNode();
        new ClassReader(bytes).accept(cn, 0);
        return cn;
    }

    private static MethodNode findMethod(ClassNode cn, String name) {
        for (MethodNode m : cn.methods) {
            if (name.equals(m.name)) {
                return m;
            }
        }
        throw new AssertionError("Missing method " + name + " in " + cn.name);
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

    private static boolean hasDegradedGap(String className, String reasonPrefix) {
        for (RewindInstrumentationCoverage.Gap gap : RewindInstrumentationCoverage.snapshot()) {
            if (className.equals(gap.className)
                    && RewindInstrumentationCoverage.KIND_DEGRADED.equals(gap.kind)
                    && gap.reason != null
                    && gap.reason.startsWith(reasonPrefix)) {
                return true;
            }
        }
        return false;
    }

    @Test
    void pf01HighVolumeUtilityDowngradeRecordsCoverageEvenOnWarmCacheAndRespectsInclude(@TempDir Path tmp) {
        String cls = "com/google/common/collect/FakeFastMap";
        byte[] raw = generateCounterClass(cls, "increment", 1);

        System.setProperty("rewind.granularity", "full");
        System.setProperty("rewind.bytecodeCache", "true");
        System.setProperty("rewind.bytecodeCacheDir", tmp.resolve("pf01").toString());

        ClassLoader loader = InstrumentationDowngradeAndSurgicalTest.class.getClassLoader();
        RewindClassTransformer tx = newTransformer();

        byte[] first = tx.transform(loader, cls, null, null, raw);
        assertNotNull(first);
        assertTrue(hasDegradedGap(cls, "high_volume_utility_library:"),
                "Expected high_volume_utility_library degraded gap on cold transform");
        MethodNode firstMethod = findMethod(parseClass(first), "increment");
        assertEquals(0, countHooksCall(firstMethod, "onFieldAccess"),
                "Downgraded utility class must not emit field access hooks");
        assertEquals(0, countHooksCall(firstMethod, "onStep"),
                "Downgraded utility class must not emit line step hooks");

        // Warm cache hit (L1/L2) must still record KIND_DEGRADED.
        RewindInstrumentationCoverage.resetForTest();
        BytecodeCache.resetForTests();
        byte[] warmHit = tx.transform(loader, cls, null, null, raw);
        assertNotNull(warmHit);
        assertTrue(hasDegradedGap(cls, "high_volume_utility_library:"),
                "Expected high_volume_utility_library degraded gap on warm cache hit");

        // Explicit rewind.include overrides the downgrade and uses a distinct cache key.
        RewindInstrumentationCoverage.resetForTest();
        System.setProperty("rewind.include", "com.google.common.collect");
        byte[] included = tx.transform(loader, cls, null, null, raw);
        assertNotNull(included);
        assertFalse(hasDegradedGap(cls, "high_volume_utility_library:"),
                "Explicitly included class must not record high_volume_utility_library downgrade");
        MethodNode includedMethod = findMethod(parseClass(included), "increment");
        assertTrue(countHooksCall(includedMethod, "onFieldAccess") > 0,
                "Explicitly included class must emit field access hooks");
        assertTrue(countHooksCall(includedMethod, "onStep") > 0,
                "Explicitly included class at full granularity must emit line step hooks");
    }

    @Test
    void pf02MethodTooLargeFallbackIsNotPoisoningWarmBytecodeCache(@TempDir Path tmp) {
        String cls = "com/acme/LargeMethodTarget";
        // 4500 * 10 = ~45KB raw (< 64KB), full instrumentation > 65535 -> MethodTooLargeException -> sync fallback.
        byte[] raw = generateCounterClass(cls, "bigWork", 4500);

        System.setProperty("rewind.granularity", "full");
        System.setProperty("rewind.bytecodeCache", "true");
        System.setProperty("rewind.bytecodeCacheDir", tmp.resolve("pf02").toString());

        ClassLoader loader = InstrumentationDowngradeAndSurgicalTest.class.getClassLoader();
        RewindClassTransformer tx = newTransformer();

        byte[] first = tx.transform(loader, cls, null, null, raw);
        assertNotNull(first);
        assertTrue(hasDegradedGap(cls, "method_too_large:"),
                "Expected method_too_large degraded gap on initial transform");

        // Simulate a second JVM with empty L1 cache & coverage ledger, but disk cache intact.
        RewindInstrumentationCoverage.resetForTest();
        BytecodeCache.resetForTests();

        byte[] second = tx.transform(loader, cls, null, null, raw);
        assertNotNull(second);
        assertTrue(hasDegradedGap(cls, "method_too_large:"),
                "Degraded fallback bytecode must not be served silently from BytecodeCache");
    }

    @Test
    void pf06SurgicalActivationRequiresSurgicalStrategyWhenStrategyIsExplicit() {
        String cls = "com/acme/SurgicalTarget";
        byte[] raw = generateCounterClass(cls, "step", 1);
        Map<String, int[]> bcisByMethod = TwoPassMethodAnalyzer.extractMethodBcis(raw);
        int[] bcis = bcisByMethod.get("step()V");
        assertNotNull(bcis);
        assertTrue(bcis.length >= 6);

        // bcis[2] = GETFIELD, bcis[5] = PUTFIELD
        String spec = cls + "#step#()V@" + bcis[2] + ":WINDOW_OPEN_AFTER,"
                + cls + "#step#()V@" + bcis[5] + ":CONFLICT_WRITE";

        ClassLoader loader = InstrumentationDowngradeAndSurgicalTest.class.getClassLoader();
        RewindClassTransformer tx = newTransformer();

        // Strategy is explicitly pct -> surgical targets ignored, normal instrumentation preserved.
        System.setProperty("rewind.targetBciSet", spec);
        System.setProperty("rewind.strategy", "pct");
        System.setProperty("rewind.granularity", "field");
        byte[] pctBytes = tx.transform(loader, cls, null, null, raw);
        assertNotNull(pctBytes);
        MethodNode pctStep = findMethod(parseClass(pctBytes), "step");
        assertEquals(0, countHooksCall(pctStep, "onSurgicalPoint"),
                "Non-surgical strategy must not emit onSurgicalPoint");
        assertTrue(countHooksCall(pctStep, "onFieldAccess") > 0,
                "Non-surgical strategy must preserve normal onFieldAccess hooks");

        // Strategy is explicitly surgical -> onSurgicalPoint emitted, non-volatile field hooks suppressed.
        System.setProperty("rewind.strategy", "surgical");
        byte[] surgicalBytes = tx.transform(loader, cls, null, null, raw);
        assertNotNull(surgicalBytes);
        MethodNode surgicalStep = findMethod(parseClass(surgicalBytes), "step");
        assertEquals(2, countHooksCall(surgicalStep, "onSurgicalPoint"),
                "Surgical strategy must emit onSurgicalPoint for both targets");
        assertEquals(0, countHooksCall(surgicalStep, "onFieldAccess"),
                "Surgical strategy must suppress non-volatile onFieldAccess hooks");
    }

    @Test
    void pf07UnmatchedSurgicalTargetsRecordCoverageGapAndManifest() {
        String cls = "com/acme/SurgicalTarget";
        byte[] raw = generateCounterClass(cls, "step", 1);
        Map<String, int[]> bcisByMethod = TwoPassMethodAnalyzer.extractMethodBcis(raw);
        int[] bcis = bcisByMethod.get("step()V");
        assertNotNull(bcis);

        String validKey = cls + "#step#()V@" + bcis[2] + ":WINDOW_OPEN_AFTER";
        String bogusBciKey = cls + "#step#()V@9999:WINDOW_OPEN_AFTER";
        String missingMethodKey = cls + "#missingMethod#()V@0:CONFLICT_WRITE";

        System.setProperty("rewind.strategy", "surgical");
        System.setProperty("rewind.targetBciSet", validKey + "," + bogusBciKey + "," + missingMethodKey);

        ClassLoader loader = InstrumentationDowngradeAndSurgicalTest.class.getClassLoader();
        byte[] out = newTransformer().transform(loader, cls, null, null, raw);
        assertNotNull(out);

        assertTrue(hasDegradedGap(cls, "surgical_target_unmatched:"),
                "Unmatched surgical target must record KIND_DEGRADED gap");
        assertTrue(RewindInstrumentationCoverage.totalCount() >= 2,
                "Both unmatched surgical targets must be counted");

        Map<String, Boolean> manifest = RewindClassTransformer.getSurgicalResolutionSnapshot();
        assertEquals(Boolean.TRUE, manifest.get(validKey));
        assertEquals(Boolean.FALSE, manifest.get(bogusBciKey));
        assertEquals(Boolean.FALSE, manifest.get(missingMethodKey));
    }

    @Test
    void modifiedUtf8DecodingHandlesNulMultiByteAndSurrogatePairs() {
        // 1. Embedded NUL (0xC0, 0x80)
        assertEquals("\u0000", TwoPassMethodAnalyzer.decodeModifiedUtf8(
                new byte[] { (byte) 0xC0, (byte) 0x80 }, 0, 2));

        // 2. 2-byte UTF-8 ("caf\u00e9")
        assertEquals("caf\u00e9", TwoPassMethodAnalyzer.decodeModifiedUtf8(
                new byte[] { 'c', 'a', 'f', (byte) 0xC3, (byte) 0xA9 }, 0, 5));

        // 3. 3-byte BMP char ("\u2603")
        assertEquals("\u2603", TwoPassMethodAnalyzer.decodeModifiedUtf8(
                new byte[] { (byte) 0xE2, (byte) 0x98, (byte) 0x83 }, 0, 3));

        // 4. Supplementary U+1F600 as 6-byte Modified UTF-8 surrogate pair
        byte[] grinModUtf8 = new byte[] {
                (byte) 0xED, (byte) 0xA0, (byte) 0xBD,
                (byte) 0xED, (byte) 0xB8, (byte) 0x80
        };
        assertEquals("\uD83D\uDE00", TwoPassMethodAnalyzer.decodeModifiedUtf8(grinModUtf8, 0, grinModUtf8.length));
        assertNotEquals("\uD83D\uDE00", new String(grinModUtf8, StandardCharsets.UTF_8),
                "Plain UTF-8 corrupts 6-byte Modified UTF-8 surrogate pairs");

        // End-to-end constant pool parsing with supplementary char in method name
        byte[] raw = generateCounterClass("com/acme/ModUtf8Target", "work\uD83D\uDE00", 1);
        Map<String, int[]> bcis = TwoPassMethodAnalyzer.extractMethodBcis(raw);
        assertTrue(bcis.containsKey("work\uD83D\uDE00()V"),
                "extractMethodBcis must decode Modified UTF-8 method names cleanly: " + bcis.keySet());
    }
}
