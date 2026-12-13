package dev.rewind.agent;

import dev.rewind.rt.RewindProcessSupport;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.FailureInfo;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import dev.rewind.rt.RewindWallTimeout;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.TimeUnit;

import static org.junit.jupiter.api.Assertions.*;

/**
 * F-FRAME-01: the in-JVM wall-clock watchdog records a {@code wall_timeout} verdict (limit, phase, steps, stack)
 * before it halts, and (A1:MR-04) the parent guard halts only on confirmed parent death.
 */
class WallTimeoutWatchdogTest {

    /** Subprocess target: parks far beyond the wall-clock limit. */
    public static final class SleepForever {
        public static void main(String[] args) throws Exception {
            Thread.sleep(120_000L);
        }
    }

    private static SessionConfig config(Path dir, String target) {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = dir;
        cfg.workerResultPath = dir.resolve(".worker_result.json");
        cfg.seed = 1L;
        cfg.targetName = target;
        return cfg;
    }

    @Test
    void setupPhaseVerdictNamesLimitPhaseStepsAndStack(@TempDir Path dir) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(config(dir, "com.example.Stuck"));
        String line;
        String second;
        try {
            line = sched.recordWallTimeout(300L, Thread.currentThread(), 200L);
            second = sched.recordWallTimeout(300L, Thread.currentThread(), 200L);
        } finally {
            sched.endSession(null);
        }
        assertNotNull(line);
        assertTrue(line.startsWith("wall-clock timeout of 300ms exceeded during setup (test framework discovery /"
                + " class loading; target not started) after "), line);
        assertTrue(line.contains("scheduler steps; "), line);
        assertTrue(line.contains("setupPhaseVerdictNamesLimitPhaseStepsAndStack"), "stack of the stuck thread: " + line);
        assertNull(second, "the verdict is written once");

        String json = new String(Files.readAllBytes(dir.resolve(".worker_result.json")), StandardCharsets.UTF_8);
        assertTrue(json.contains("\"status\":\"timeout\""), json);
        assertTrue(json.contains("\"kind\":\"wall_timeout\""), json);
        assertTrue(json.contains("wall-clock timeout of 300ms"), json);
        assertTrue(json.contains("\"exitCode\":124"), json);
    }

    @Test
    void targetPhaseVerdictNamesTheTarget(@TempDir Path dir) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(config(dir, "com.example.Stuck"));
        String line;
        try {
            sched.markTargetStart("com.example.Stuck#spins", "method");
            line = sched.recordWallTimeout(5000L, Thread.currentThread(), 200L);
        } finally {
            sched.endSession(null);
        }
        assertNotNull(line);
        assertTrue(line.startsWith("wall-clock timeout of 5000ms exceeded during target com.example.Stuck#spins after "),
                line);
    }

    @Test
    void knownVerdictStaysPrimaryAndGainsWallTimeoutNote() {
        SessionResult r = new SessionResult();
        r.status = "deadlock";
        r.exitCode = 1;
        FailureInfo prior = new FailureInfo();
        prior.kind = "deadlock";
        prior.message = "deadlock among T1, T2";
        RewindWallTimeout.apply(r, prior, "wall-clock timeout of 100ms exceeded during target X", 7L, "T1", null, null);
        assertEquals("deadlock", r.status);
        assertEquals("deadlock", r.failure.kind);
        assertEquals("deadlock among T1, T2 (then the worker did not unwind: wall-clock timeout of 100ms exceeded"
                + " during target X)", r.failure.message);
        assertEquals("deadlock among T1, T2", prior.message, "the scheduler's own verdict object is not mutated");
        assertFalse(r.validCompletion);

        SessionResult fresh = new SessionResult();
        StackTraceElement frame = new StackTraceElement("com.example.Stuck", "spin", "Stuck.java", 42);
        RewindWallTimeout.apply(fresh, null, "wall-clock timeout of 100ms exceeded", 7L, "T1", frame, "where");
        assertEquals("timeout", fresh.status);
        assertEquals(124, fresh.exitCode);
        assertEquals("wall_timeout", fresh.failure.kind);
        assertEquals("com.example.Stuck.spin", fresh.failure.locFunction);
        assertEquals(Integer.valueOf(42), fresh.failure.locLine);
        assertEquals(Long.valueOf(7L), fresh.failure.step);
    }

    @Test
    void whereSkipsNothingButCapsFrames() {
        StackTraceElement[] frames = new StackTraceElement[12];
        for (int i = 0; i < frames.length; i++) {
            frames[i] = new StackTraceElement("c.K" + i, "m", "K.java", i + 1);
        }
        String w = RewindWallTimeout.where("T3", "worker", frames, 8);
        assertTrue(w.startsWith("T3 \"worker\" at c.K0.m(K.java:1) <- c.K1.m(K.java:2)"), w);
        assertTrue(w.contains("c.K7.m(K.java:8)"), w);
        assertFalse(w.contains("c.K8.m"), w);
        assertTrue(w.endsWith("<- ... 4 more"), w);
    }

    /** Fake liveness sequence; repeats the last value once exhausted. */
    private static ParentDeathDetector.Inspector seq(final int... states) {
        return new ParentDeathDetector.Inspector() {
            private int i = 0;

            @Override
            public int liveness(long pid) {
                int s = states[Math.min(i, states.length - 1)];
                i++;
                return s;
            }
        };
    }

    private static int pollsUntilDeath(ParentDeathDetector d, int maxPolls) {
        for (int i = 1; i <= maxPolls; i++) {
            if (d.pollConfirmsDeath()) {
                return i;
            }
        }
        return -1;
    }

    @Test
    void parentGuardNeverHaltsOnInspectionFailure() {
        int a = RewindProcessSupport.ALIVE;
        int d = RewindProcessSupport.DEAD;
        int u = RewindProcessSupport.UNKNOWN;
        assertEquals(-1, pollsUntilDeath(new ParentDeathDetector(42L, seq(u)), 100), "UNKNOWN never halts");
        assertEquals(3, pollsUntilDeath(new ParentDeathDetector(42L, seq(d)), 100), "three confirmed polls");
        assertEquals(-1, pollsUntilDeath(new ParentDeathDetector(42L, seq(d, d, a, d, d, a)), 100),
                "ALIVE resets the count");
        assertEquals(4, pollsUntilDeath(new ParentDeathDetector(42L, seq(d, u, d, d)), 100),
                "UNKNOWN neither confirms nor resets");
        assertEquals(-1, pollsUntilDeath(new ParentDeathDetector(0L, seq(d)), 100), "no parent pid, no guard");
        ParentDeathDetector.Inspector throwing = new ParentDeathDetector.Inspector() {
            @Override
            public int liveness(long pid) {
                throw new IllegalStateException("inspection unavailable");
            }
        };
        assertEquals(-1, pollsUntilDeath(new ParentDeathDetector(42L, throwing), 100));
    }

    @Test
    void ownProcessIsAliveAndInvalidPidIsUnknown() {
        assertEquals(RewindProcessSupport.ALIVE, RewindProcessSupport.processLiveness(RewindProcessSupport.currentPid()));
        assertEquals(RewindProcessSupport.UNKNOWN, RewindProcessSupport.processLiveness(0L));
    }

    /**
     * End to end in a fresh worker JVM: the guard fires at the wall-clock limit, writes the verdict and halts 137.
     * This necessarily waits for a real wall-clock watchdog (about 3 s); the asserted outcome is deterministic.
     */
    @Test
    void freshWorkerWallTimeoutWritesVerdictAndExits137(@TempDir Path dir) throws Exception {
        Path cfgPath = dir.resolve("config.json");
        String runDir = dir.toAbsolutePath().toString().replace("\\", "\\\\");
        String cfgJson = "{\"runId\":\"wall\",\"runDir\":\"" + runDir + "\",\"mode\":\"run\",\"strategy\":\"pct\","
                + "\"seed\":1,\"depth\":3,\"maxSteps\":10000,\"timeoutVirtualNs\":30000000000,"
                + "\"unmanagedBlockMs\":600000,\"target\":\"" + SleepForever.class.getName() + "\","
                + "\"targetKind\":\"main\",\"timezone\":\"UTC\",\"locale\":\"ROOT\"}\n";
        Files.write(cfgPath, cfgJson.getBytes(StandardCharsets.UTF_8));

        List<String> cmd = new ArrayList<>();
        cmd.add(Path.of(System.getProperty("java.home"), "bin", "java").toString());
        cmd.add("-cp");
        cmd.add(System.getProperty("java.class.path"));
        cmd.add("dev.rewind.agent.RewindRunner");
        ProcessBuilder pb = new ProcessBuilder(cmd);
        pb.redirectErrorStream(true);
        Path log = dir.resolve("worker.log");
        pb.redirectOutput(log.toFile());
        Map<String, String> env = pb.environment();
        env.put("REWIND_CONFIG", cfgPath.toString());
        env.put("REWIND_HOME", dir.resolve("rewind-home").toString());
        env.put("REWIND_WALL_TIMEOUT_MS", "3000");
        env.put("REWIND_PARENT_PID", Long.toString(ProcessHandle.current().pid()));
        Process p = pb.start();
        boolean done = p.waitFor(90L, TimeUnit.SECONDS);
        String out = Files.exists(log) ? new String(Files.readAllBytes(log), StandardCharsets.UTF_8) : "";
        if (!done) {
            p.destroyForcibly();
            fail("worker was not halted by its wall-clock watchdog:\n" + out);
        }
        assertEquals(137, p.exitValue(), out);
        Path result = dir.resolve(".worker_result.json");
        assertTrue(Files.isRegularFile(result), "watchdog must write a result before halting:\n" + out);
        String json = new String(Files.readAllBytes(result), StandardCharsets.UTF_8);
        assertTrue(json.contains("\"status\":\"timeout\""), json);
        assertTrue(json.contains("\"kind\":\"wall_timeout\""), json);
        assertTrue(json.contains("wall-clock timeout of 3000ms exceeded during "), json);
        assertTrue(out.contains("[rewind-runner] wall-clock timeout of 3000ms exceeded during "), out);
        if (json.contains("exceeded during target ")) {
            assertTrue(json.contains("SleepForever.main"), "stack names the stuck frame: " + json);
        }
    }

    /** Same in a warm worker: the per-run limit fires, the run's result file carries the verdict. */
    @Test
    void warmWorkerWallTimeoutWritesVerdictAndExits137(@TempDir Path dir) throws Exception {
        Path runDir = dir.resolve("run");
        Files.createDirectories(runDir);
        String cfgJson = "{\"runId\":\"warm-wall\",\"runDir\":\""
                + runDir.toAbsolutePath().toString().replace("\\", "\\\\") + "\",\"mode\":\"run\","
                + "\"strategy\":\"pct\",\"seed\":1,\"depth\":3,\"maxSteps\":10000,"
                + "\"timeoutVirtualNs\":30000000000,\"unmanagedBlockMs\":600000,\"wallTimeoutMs\":2000,"
                + "\"target\":\"" + SleepForever.class.getName() + "\",\"targetKind\":\"main\"}";

        List<String> cmd = new ArrayList<>();
        cmd.add(Path.of(System.getProperty("java.home"), "bin", "java").toString());
        cmd.add("-cp");
        cmd.add(System.getProperty("java.class.path"));
        cmd.add("dev.rewind.agent.RewindRunner");
        cmd.add("--server");
        ProcessBuilder pb = new ProcessBuilder(cmd);
        pb.redirectErrorStream(true);
        Path log = dir.resolve("warm.log");
        pb.redirectOutput(log.toFile());
        pb.environment().put("REWIND_HOME", dir.resolve("rewind-home").toString());
        pb.environment().put("REWIND_PARENT_PID", Long.toString(ProcessHandle.current().pid()));
        Process p = pb.start();
        try {
            java.io.OutputStream stdin = p.getOutputStream();
            stdin.write(("{\"op\":\"ping\"}\n{\"op\":\"run\",\"config\":" + cfgJson + ",\"env\":{}}\n")
                    .getBytes(StandardCharsets.UTF_8));
            stdin.flush();
            boolean done = p.waitFor(90L, TimeUnit.SECONDS);
            String out = Files.exists(log) ? new String(Files.readAllBytes(log), StandardCharsets.UTF_8) : "";
            assertTrue(done, "warm worker was not halted by its wall-clock watchdog:\n" + out);
            assertEquals(137, p.exitValue(), out);
            Path result = runDir.resolve(".worker_result.json");
            assertTrue(Files.isRegularFile(result), "watchdog must write the run's result:\n" + out);
            String json = new String(Files.readAllBytes(result), StandardCharsets.UTF_8);
            assertTrue(json.contains("\"status\":\"timeout\""), json);
            assertTrue(json.contains("\"kind\":\"wall_timeout\""), json);
            assertTrue(json.contains("wall-clock timeout of 2000ms exceeded during "), json);
        } finally {
            p.destroyForcibly();
        }
    }
}
