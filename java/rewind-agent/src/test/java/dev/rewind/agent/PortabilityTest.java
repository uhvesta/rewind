package dev.rewind.agent;

import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindScheduler;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Handle;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.Type;

import java.io.IOException;
import java.io.InputStream;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.ZoneId;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.TimeZone;
import java.util.concurrent.ForkJoinPool;
import java.util.function.Supplier;
import java.util.function.ToIntFunction;
import java.util.jar.Attributes;
import java.util.jar.JarEntry;
import java.util.jar.JarOutputStream;
import java.util.jar.Manifest;
import java.util.stream.Stream;

import static org.junit.jupiter.api.Assertions.*;

class PortabilityTest {

    private static final Handle LMF_HANDLE = new Handle(
            Opcodes.H_INVOKESTATIC,
            "java/lang/invoke/LambdaMetafactory",
            "metafactory",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;"
                    + "Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;Ljava/lang/invoke/MethodType;)"
                    + "Ljava/lang/invoke/CallSite;",
            false
    );

    private static Class<?> defineClass(String binaryName, byte[] bytes, ClassLoader parent) {
        return new ClassLoader(parent) {
            Class<?> define() {
                return defineClass(binaryName, bytes, 0, bytes.length);
            }
        }.define();
    }

    private static Class<?> defineTransformedHostEnvSample() throws Exception {
        String internalName = "sample/HostEnvSample";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES | ClassWriter.COMPUTE_MAXS);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC | Opcodes.ACC_SUPER, internalName, null, "java/lang/Object", null);

        MethodVisitor cpusMv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "cpus", "()I", null, null);
        cpusMv.visitCode();
        cpusMv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Runtime", "getRuntime", "()Ljava/lang/Runtime;", false);
        cpusMv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/Runtime", "availableProcessors", "()I", false);
        cpusMv.visitInsn(Opcodes.IRETURN);
        cpusMv.visitMaxs(1, 0);
        cpusMv.visitEnd();

        MethodVisitor zoneMv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "zone", "()Ljava/time/ZoneId;", null, null);
        zoneMv.visitCode();
        zoneMv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/time/ZoneId", "systemDefault", "()Ljava/time/ZoneId;", false);
        zoneMv.visitInsn(Opcodes.ARETURN);
        zoneMv.visitMaxs(1, 0);
        zoneMv.visitEnd();

        MethodVisitor tzMv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "tz", "()Ljava/util/TimeZone;", null, null);
        tzMv.visitCode();
        tzMv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/TimeZone", "getDefault", "()Ljava/util/TimeZone;", false);
        tzMv.visitInsn(Opcodes.ARETURN);
        tzMv.visitMaxs(1, 0);
        tzMv.visitEnd();

        MethodVisitor locMv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "loc", "()Ljava/util/Locale;", null, null);
        locMv.visitCode();
        locMv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/Locale", "getDefault", "()Ljava/util/Locale;", false);
        locMv.visitInsn(Opcodes.ARETURN);
        locMv.visitMaxs(1, 0);
        locMv.visitEnd();

        // Method reference Runtime::availableProcessors
        MethodVisitor cpusRefMv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "cpusRef", "()Ljava/util/function/ToIntFunction;", null, null);
        cpusRefMv.visitCode();
        cpusRefMv.visitInvokeDynamicInsn(
                "applyAsInt",
                "()Ljava/util/function/ToIntFunction;",
                LMF_HANDLE,
                Type.getMethodType("(Ljava/lang/Object;)I"),
                new Handle(Opcodes.H_INVOKEVIRTUAL, "java/lang/Runtime", "availableProcessors", "()I", false),
                Type.getMethodType("(Ljava/lang/Runtime;)I")
        );
        cpusRefMv.visitInsn(Opcodes.ARETURN);
        cpusRefMv.visitMaxs(1, 0);
        cpusRefMv.visitEnd();

        // Method reference ZoneId::systemDefault
        MethodVisitor zoneRefMv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "zoneRef", "()Ljava/util/function/Supplier;", null, null);
        zoneRefMv.visitCode();
        zoneRefMv.visitInvokeDynamicInsn(
                "get",
                "()Ljava/util/function/Supplier;",
                LMF_HANDLE,
                Type.getMethodType("()Ljava/lang/Object;"),
                new Handle(Opcodes.H_INVOKESTATIC, "java/time/ZoneId", "systemDefault", "()Ljava/time/ZoneId;", false),
                Type.getMethodType("()Ljava/time/ZoneId;")
        );
        zoneRefMv.visitInsn(Opcodes.ARETURN);
        zoneRefMv.visitMaxs(1, 0);
        zoneRefMv.visitEnd();

        cw.visitEnd();
        byte[] transformed = new RewindClassTransformer().transform(
                null, PortabilityTest.class.getClassLoader(), internalName, null, null, cw.toByteArray()
        );
        assertNotNull(transformed);
        return defineClass("sample.HostEnvSample", transformed, PortabilityTest.class.getClassLoader());
    }

    @Test
    @SuppressWarnings("unchecked")
    void hostNormalizationRewritesDirectCallsAndMethodRefsAndRespectsSessionConfig(@TempDir Path dir)
            throws Exception {
        Class<?> sample = defineTransformedHostEnvSample();

        // Outside session: falls back to real JVM runtime values
        assertFalse(RewindScheduler.isActive());
        assertEquals(Runtime.getRuntime().availableProcessors(), (int) sample.getMethod("cpus").invoke(null));
        assertEquals(ZoneId.systemDefault(), sample.getMethod("zone").invoke(null));
        assertEquals(TimeZone.getDefault(), sample.getMethod("tz").invoke(null));
        assertEquals(Locale.getDefault(), sample.getMethod("loc").invoke(null));

        // Inside session with defaults (virtualCpus=4, timezone="UTC", locale="ROOT")
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("default-host");
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        try {
            assertEquals(4, (int) sample.getMethod("cpus").invoke(null));
            assertEquals(ZoneId.of("UTC"), sample.getMethod("zone").invoke(null));
            assertEquals("UTC", ((TimeZone) sample.getMethod("tz").invoke(null)).getID());
            assertEquals(Locale.ROOT, sample.getMethod("loc").invoke(null));

            ToIntFunction<Runtime> cpusFn = (ToIntFunction<Runtime>) sample.getMethod("cpusRef").invoke(null);
            Supplier<ZoneId> zoneFn = (Supplier<ZoneId>) sample.getMethod("zoneRef").invoke(null);
            assertEquals(4, cpusFn.applyAsInt(Runtime.getRuntime()));
            assertEquals(ZoneId.of("UTC"), zoneFn.get());
            assertEquals(ZoneId.of("UTC"), RewindHooks.clockSystemDefaultZone().getZone());
        } finally {
            sched.endSession(null);
        }

        // Inside session with custom virtual host parameters
        RewindScheduler.SessionConfig custom = new RewindScheduler.SessionConfig();
        custom.runDir = dir.resolve("custom-host");
        custom.virtualCpus = 2;
        custom.timezone = "America/New_York";
        custom.locale = "en_US";
        RewindScheduler customSched = RewindScheduler.startSession(custom);
        try {
            assertEquals(2, (int) sample.getMethod("cpus").invoke(null));
            assertEquals(ZoneId.of("America/New_York"), sample.getMethod("zone").invoke(null));
            assertEquals("America/New_York", ((TimeZone) sample.getMethod("tz").invoke(null)).getID());
            assertEquals(Locale.US, sample.getMethod("loc").invoke(null));
        } finally {
            customSched.endSession(null);
        }
    }

    @Test
    void identicalEventHashAcrossTzAndActiveProcessorCount(@TempDir Path dir) throws Exception {
        Path agentJar = buildAgentJar(dir.resolve("agent.jar"));

        RunOutcome hostA = runPortabilityWorker(
                agentJar,
                dir.resolve("run-a"),
                "dev.rewind.testtarget.PortabilityTarget#run",
                77L,
                2000L,
                "UTC",
                "C",
                List.of("-XX:ActiveProcessorCount=2", "-Duser.timezone=UTC", "-Duser.language=", "-Duser.country=")
        );

        RunOutcome hostB = runPortabilityWorker(
                agentJar,
                dir.resolve("run-b"),
                "dev.rewind.testtarget.PortabilityTarget#run",
                77L,
                2000L,
                "Asia/Tokyo",
                "ja_JP.UTF-8",
                List.of("-XX:ActiveProcessorCount=8", "-Duser.timezone=Asia/Tokyo", "-Duser.language=ja", "-Duser.country=JP")
        );

        assertEquals("pass", hostA.status, "Host A failed: " + hostA.output);
        assertEquals("pass", hostB.status, "Host B failed: " + hostB.output);
        assertEquals(0, hostA.exitCode);
        assertEquals(0, hostB.exitCode);
        assertTrue(hostA.eventCount > 0, "Expected recorded events");
        assertEquals(hostA.eventCount, hostB.eventCount);
        assertEquals(hostA.eventHash, hostB.eventHash,
                "Cross-host eventHash must be identical across TZ and ActiveProcessorCount");
    }

    @Test
    void slowedXintJvmPureJavaProgressDoesNotTripUnmanagedBlocking(@TempDir Path dir) throws Exception {
        Path agentJar = buildAgentJar(dir.resolve("agent.jar"));

        RunOutcome out = runPortabilityWorker(
                agentJar,
                dir.resolve("run-xint"),
                "dev.rewind.testtarget.PortabilityTarget#slowPureJavaAfterStep",
                11L,
                150L,
                "UTC",
                "C",
                List.of("-Xint")
        );

        assertEquals("pass", out.status, "Slowed -Xint JVM falsely tripped: " + out.output);
        assertEquals(0, out.exitCode);
    }

    private static final class RunOutcome {
        final String status;
        final int exitCode;
        final long eventCount;
        final String eventHash;
        final String output;

        RunOutcome(String status, int exitCode, long eventCount, String eventHash, String output) {
            this.status = status;
            this.exitCode = exitCode;
            this.eventCount = eventCount;
            this.eventHash = eventHash;
            this.output = output;
        }
    }

    private static RunOutcome runPortabilityWorker(
            Path agentJar,
            Path runDir,
            String target,
            long seed,
            long unmanagedBlockMs,
            String tzEnv,
            String langEnv,
            List<String> extraJvmArgs) throws Exception {
        Files.createDirectories(runDir);
        Path cfgPath = runDir.resolve("config.json");
        String cfgJson = "{\n"
                + "  \"runId\": \"portability\",\n"
                + "  \"runDir\": \"" + escapeJson(runDir.toAbsolutePath().toString()) + "\",\n"
                + "  \"mode\": \"run\",\n"
                + "  \"strategy\": \"pct\",\n"
                + "  \"seed\": " + seed + ",\n"
                + "  \"depth\": 3,\n"
                + "  \"maxSteps\": 10000,\n"
                + "  \"timeoutVirtualNs\": 30000000000,\n"
                + "  \"unmanagedBlockMs\": " + unmanagedBlockMs + ",\n"
                + "  \"target\": \"" + escapeJson(target) + "\",\n"
                + "  \"targetKind\": \"method\",\n"
                + "  \"preemptOn\": \"line\",\n"
                + "  \"virtualCpus\": 4,\n"
                + "  \"timezone\": \"UTC\",\n"
                + "  \"locale\": \"ROOT\"\n"
                + "}\n";
        Files.writeString(cfgPath, cfgJson, StandardCharsets.UTF_8);

        String javaExe = Path.of(System.getProperty("java.home"), "bin", "java").toString();
        String cp = System.getProperty("java.class.path");

        List<String> cmd = new ArrayList<>();
        cmd.add(javaExe);
        cmd.add("-javaagent:" + agentJar.toAbsolutePath());
        cmd.addAll(extraJvmArgs);
        cmd.add("-cp");
        cmd.add(cp);
        cmd.add("dev.rewind.agent.RewindRunner");

        ProcessBuilder pb = new ProcessBuilder(cmd);
        pb.redirectErrorStream(true);
        Path outFile = runDir.resolve("portability-worker.log");
        pb.redirectOutput(outFile.toFile());
        Map<String, String> env = pb.environment();
        env.put("REWIND_CONFIG", cfgPath.toAbsolutePath().toString());
        env.put("REWIND_HOME", runDir.resolve("rewind-home").toAbsolutePath().toString());
        env.put("TZ", tzEnv);
        env.put("LANG", langEnv);
        env.put("LC_ALL", langEnv);

        Process p = pb.start();
        boolean finished = p.waitFor(60, java.util.concurrent.TimeUnit.SECONDS);
        String procOutput = Files.exists(outFile) ? Files.readString(outFile, StandardCharsets.UTF_8) : "";
        if (!finished) {
            p.destroyForcibly();
            p.waitFor(5, java.util.concurrent.TimeUnit.SECONDS);
            fail("PortabilityTest worker timed out:\n" + procOutput);
        }
        int code = p.exitValue();

        Path resultFile = runDir.resolve(".worker_result.json");
        assertTrue(Files.isRegularFile(resultFile),
                "Missing .worker_result.json (exit=" + code + "): " + procOutput);
        String resultJson = Files.readString(resultFile, StandardCharsets.UTF_8);
        Map<String, Object> parsed = RewindRunner.parseFlatJsonObject(resultJson);

        String status = String.valueOf(parsed.get("status"));
        long exitCode = ((Number) parsed.get("exitCode")).longValue();
        long eventCount = ((Number) parsed.get("eventCount")).longValue();
        String eventHash = String.valueOf(parsed.get("eventHash"));
        return new RunOutcome(status, (int) exitCode, eventCount, eventHash, procOutput);
    }

    private static Path buildAgentJar(Path jarPath) throws Exception {
        URI mainLoc = RewindAgent.class.getProtectionDomain().getCodeSource().getLocation().toURI();
        Path classesDir = Path.of(mainLoc);
        if (Files.isRegularFile(classesDir)) {
            return classesDir;
        }
        Manifest manifest = new Manifest();
        Attributes attrs = manifest.getMainAttributes();
        attrs.put(Attributes.Name.MANIFEST_VERSION, "1.0");
        attrs.put(new Attributes.Name("Premain-Class"), "dev.rewind.agent.RewindAgent");
        attrs.put(new Attributes.Name("Can-Redefine-Classes"), "false");
        attrs.put(new Attributes.Name("Can-Retransform-Classes"), "false");
        attrs.put(new Attributes.Name("Multi-Release"), "true");

        try (JarOutputStream jos = new JarOutputStream(Files.newOutputStream(jarPath), manifest)) {
            try (Stream<Path> walk = Files.walk(classesDir)) {
                List<Path> files = walk.filter(Files::isRegularFile).sorted().toList();
                for (Path file : files) {
                    String entryName = classesDir.relativize(file).toString().replace('\\', '/');
                    jos.putNextEntry(new JarEntry(entryName));
                    jos.write(Files.readAllBytes(file));
                    jos.closeEntry();
                }
            }
            for (String ver : new String[]{"9", "11"}) {
                Path verDir = classesDir.resolveSibling("java" + ver);
                if (Files.isDirectory(verDir)) {
                    try (Stream<Path> walkVer = Files.walk(verDir)) {
                        List<Path> filesVer = walkVer.filter(Files::isRegularFile).sorted().toList();
                        for (Path file : filesVer) {
                            String entryName = "META-INF/versions/" + ver + "/"
                                    + verDir.relativize(file).toString().replace('\\', '/');
                            jos.putNextEntry(new JarEntry(entryName));
                            jos.write(Files.readAllBytes(file));
                            jos.closeEntry();
                        }
                    }
                }
            }
        }
        return jarPath;
    }

    private static String escapeJson(String s) {
        return s.replace("\\", "\\\\").replace("\"", "\\\"");
    }
}
