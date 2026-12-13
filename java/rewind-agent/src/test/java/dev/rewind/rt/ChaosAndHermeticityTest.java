package dev.rewind.rt;

import dev.rewind.agent.RewindClassTransformer;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.io.File;
import java.io.FileFilter;
import java.io.FilenameFilter;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.lang.reflect.InvocationTargetException;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Instant;
import java.time.LocalDate;
import java.time.ZoneOffset;
import java.time.ZonedDateTime;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashSet;
import java.util.List;
import java.util.Set;
import java.util.concurrent.TimeUnit;

import static org.junit.jupiter.api.Assertions.*;

class ChaosAndHermeticityTest {

    private static final String TARGET_CLASS = "dev.rewind.testtarget.ChaosTarget";

    private static Class<?> loadTransformedTarget() throws Exception {
        RewindClassTransformer transformer = new RewindClassTransformer();
        String resource = TARGET_CLASS.replace('.', '/') + ".class";
        byte[] raw;
        try (InputStream in = ChaosAndHermeticityTest.class.getClassLoader().getResourceAsStream(resource)) {
            assertNotNull(in, "Missing test target class bytes: " + resource);
            raw = in.readAllBytes();
        }
        byte[] transformed = transformer.transform(
                null,
                ChaosAndHermeticityTest.class.getClassLoader(),
                TARGET_CLASS.replace('.', '/'),
                null,
                null,
                raw
        );
        assertNotNull(transformed, "Transformer must instrument " + TARGET_CLASS);

        ClassLoader loader = new ClassLoader(ChaosAndHermeticityTest.class.getClassLoader()) {
            @Override
            protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
                if (TARGET_CLASS.equals(name)) {
                    Class<?> existing = findLoadedClass(name);
                    if (existing != null) return existing;
                    Class<?> defined = defineClass(name, transformed, 0, transformed.length);
                    if (resolve) resolveClass(defined);
                    return defined;
                }
                return super.loadClass(name, resolve);
            }
        };
        return Class.forName(TARGET_CLASS, true, loader);
    }

    private static Object invokeStatic(Class<?> target, String method, Class<?>[] paramTypes, Object... args)
            throws Throwable {
        try {
            return target.getMethod(method, paramTypes).invoke(null, args);
        } catch (InvocationTargetException e) {
            throw e.getCause();
        }
    }

    private static int findFreeLoopbackPort() throws IOException {
        try (ServerSocket ss = new ServerSocket(0, 1, InetAddress.getLoopbackAddress())) {
            return ss.getLocalPort();
        }
    }

    // ---- 1. clockEpochPreset & clockChaos ----

    @Test
    void clockEpochPresetsConfigureExpectedBaseEpochsAndRejectInvalid(@TempDir Path dir) throws Throwable {
        Class<?> target = loadTransformedTarget();

        assertPresetEpoch(target, dir.resolve("midnight"), "midnight", "2026-06-15T23:59:59.500Z", 2026, 6, 15);
        assertPresetEpoch(target, dir.resolve("leap1"), "leap_day", "2024-02-29T23:59:59.500Z", 2024, 2, 29);
        assertPresetEpoch(target, dir.resolve("leap2"), "leap-day", "2024-02-29T23:59:59.500Z", 2024, 2, 29);
        assertPresetEpoch(target, dir.resolve("y2038"), "y2038", "2038-01-19T03:14:06.500Z", 2038, 1, 19);
        assertPresetEpoch(target, dir.resolve("dst"), "dst", "2025-11-02T05:59:59.500Z", 2025, 11, 2);

        RewindScheduler.SessionConfig badCfg = new RewindScheduler.SessionConfig();
        badCfg.runDir = dir.resolve("bad-preset");
        badCfg.clockEpochPreset = "not_a_preset";
        assertThrows(IllegalArgumentException.class, () -> RewindScheduler.startSession(badCfg));
        assertFalse(RewindScheduler.isActive());
    }

    private void assertPresetEpoch(
            Class<?> target, Path runDir, String preset, String expectedIso, int year, int month, int day)
            throws Throwable {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = 5L;
        cfg.clockEpochPreset = preset;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            long expectedMs = Instant.parse(expectedIso).toEpochMilli();
            long ms = (Long) invokeStatic(target, "readMillis", new Class<?>[0]);
            assertEquals(expectedMs, ms);

            long dateMs = (Long) invokeStatic(target, "readNewDateMillis", new Class<?>[0]);
            assertEquals(expectedMs, dateMs);

            Instant inst = (Instant) invokeStatic(target, "readInstant", new Class<?>[0]);
            assertEquals(expectedMs, inst.toEpochMilli());

            LocalDate ld = (LocalDate) invokeStatic(target, "readLocalDate", new Class<?>[0]);
            assertEquals(LocalDate.of(year, month, day), ld);

            ZonedDateTime zdt = (ZonedDateTime) invokeStatic(target, "readZonedDateTime", new Class<?>[0]);
            assertEquals(ZoneOffset.UTC, zdt.getOffset());
            assertEquals(year, zdt.getYear());
            assertEquals(month, zdt.getMonthValue());
            assertEquals(day, zdt.getDayOfMonth());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void clockChaosPerturbsWallClockDeterministicallyWhileNanoTimeRemainsMonotonic(@TempDir Path dir)
            throws Throwable {
        Class<?> target = loadTransformedTarget();

        ClockTrace run1 = executeClockChaosRun(target, dir.resolve("cc1"), RewindScheduler.Mode.RUN, null, 777L);
        ClockTrace run2 = executeClockChaosRun(target, dir.resolve("cc2"), RewindScheduler.Mode.RUN, null, 777L);
        ClockTrace replay = executeClockChaosRun(
                target, dir.resolve("cc-replay"), RewindScheduler.Mode.REPLAY, dir.resolve("cc1/schedule.bin"), 777L);

        assertEquals(run1.millisReads, run2.millisReads);
        assertEquals(run1.instantNanos, run2.instantNanos);
        assertEquals(run1.nanoReads, run2.nanoReads);
        assertEquals(run1.eventHash, run2.eventHash);

        assertEquals(run1.millisReads, replay.millisReads);
        assertEquals(run1.instantNanos, replay.instantNanos);
        assertEquals(run1.nanoReads, replay.nanoReads);
        assertEquals(run1.eventHash, replay.eventHash);

        // First read has skew=0
        assertEquals(1_770_000_000_000L, run1.millisReads.get(0));

        // Verify backward and/or forward jumps occurred and wall.chaos events were emitted
        boolean sawJump = false;
        for (int i = 1; i < run1.millisReads.size(); i++) {
            if (!run1.millisReads.get(i).equals(run1.millisReads.get(0))) {
                sawJump = true;
                break;
            }
        }
        assertTrue(sawJump, "Expected clockChaos to perturb wall clock reads");

        // Verify nanoTime remained strictly monotonic across every read
        for (int i = 1; i < run1.nanoReads.size(); i++) {
            assertTrue(run1.nanoReads.get(i) > run1.nanoReads.get(i - 1),
                    "nanoTime must stay strictly monotonic even during wall clock chaos");
        }

        List<EventLog.CanonicalEvent> events = EventLog.readAll(dir.resolve("cc1/events.jsonl"));
        assertTrue(events.stream().anyMatch(e ->
                e.kind == EventLog.EventKind.CLOCK_JUMP && "wall.chaos".equals(e.op)));
    }

    private static final class ClockTrace {
        final List<Long> millisReads;
        final List<Long> instantNanos;
        final List<Long> nanoReads;
        final String eventHash;

        ClockTrace(List<Long> millisReads, List<Long> instantNanos, List<Long> nanoReads, String eventHash) {
            this.millisReads = millisReads;
            this.instantNanos = instantNanos;
            this.nanoReads = nanoReads;
            this.eventHash = eventHash;
        }
    }

    private ClockTrace executeClockChaosRun(
            Class<?> target, Path runDir, RewindScheduler.Mode mode, Path parentSchedule, long seed)
            throws Throwable {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.mode = mode;
        cfg.parentSchedulePath = parentSchedule;
        cfg.seed = seed;
        cfg.clockChaos = true;

        List<Long> millisReads = new ArrayList<>();
        List<Long> instantNanos = new ArrayList<>();
        List<Long> nanoReads = new ArrayList<>();

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        RewindScheduler.SessionResult res;
        try {
            for (int i = 0; i < 12; i++) {
                millisReads.add((Long) invokeStatic(target, "readMillis", new Class<?>[0]));
                Instant inst = (Instant) invokeStatic(target, "readInstant", new Class<?>[0]);
                instantNanos.add(inst.getEpochSecond() * 1_000_000_000L + inst.getNano());
                nanoReads.add((Long) invokeStatic(target, "readNano", new Class<?>[0]));
            }
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
        return new ClockTrace(millisReads, instantNanos, nanoReads, res.eventHash);
    }

    // ---- 2. listdirShuffle ----

    @Test
    @SuppressWarnings("unchecked")
    void listdirShuffleIsDeterministicBySeedAndPreservesNull(@TempDir Path dir) throws Throwable {
        Class<?> target = loadTransformedTarget();
        Path sampleDir = dir.resolve("entries");
        Files.createDirectories(sampleDir);
        for (String name : List.of("alpha.txt", "beta.txt", "gamma.txt", "delta.txt", "epsilon.txt", "zeta.txt")) {
            Files.writeString(sampleDir.resolve(name), name);
        }
        Path missingDir = dir.resolve("does-not-exist");

        List<List<String>> seed1A = runListdirSweep(target, dir.resolve("ld-1a"), sampleDir, missingDir, 101L);
        List<List<String>> seed1B = runListdirSweep(target, dir.resolve("ld-1b"), sampleDir, missingDir, 101L);
        assertEquals(seed1A, seed1B, "Same seed must produce identical shuffled directory listings");

        Set<List<String>> distinctAcrossSeeds = new HashSet<>();
        for (long s = 1L; s <= 10L; s++) {
            List<List<String>> res = runListdirSweep(target, dir.resolve("ld-s" + s), sampleDir, missingDir, s);
            distinctAcrossSeeds.add(res.get(0));
        }
        assertTrue(distinctAcrossSeeds.size() > 1, "Different seeds must produce different listdir orders");

        List<EventLog.CanonicalEvent> events = EventLog.readAll(dir.resolve("ld-1a/events.jsonl"));
        long shuffleEvents = events.stream()
                .filter(e -> e.kind == EventLog.EventKind.RANDOM && "fs.listdir_shuffle".equals(e.op))
                .count();
        assertEquals(10L, shuffleEvents);
    }

    @SuppressWarnings("unchecked")
    private List<List<String>> runListdirSweep(
            Class<?> target, Path runDir, Path sampleDir, Path missingDir, long seed) throws Throwable {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.listdirShuffle = true;

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            File d = sampleDir.toFile();
            List<List<String>> out = new ArrayList<>();
            out.add(Arrays.asList((String[]) invokeStatic(target, "listNames", new Class<?>[]{File.class}, d)));
            out.add(Arrays.asList((String[]) invokeStatic(target, "listNamesFiltered",
                    new Class<?>[]{File.class, FilenameFilter.class}, d, (FilenameFilter) (dir, name) -> true)));
            out.add((List<String>) invokeStatic(target, "listFileNames", new Class<?>[]{File.class}, d));
            out.add((List<String>) invokeStatic(target, "listFileNamesFiltered",
                    new Class<?>[]{File.class, FilenameFilter.class}, d, (FilenameFilter) (dir, name) -> true));
            out.add((List<String>) invokeStatic(target, "listFileNamesFileFilter",
                    new Class<?>[]{File.class, FileFilter.class}, d, (FileFilter) f -> true));
            out.add((List<String>) invokeStatic(target, "listFilesMethodRef", new Class<?>[]{File.class}, d));
            out.add((List<String>) invokeStatic(target, "filesListNames", new Class<?>[]{Path.class}, sampleDir));
            out.add((List<String>) invokeStatic(target, "newDirStreamNames", new Class<?>[]{Path.class}, sampleDir));
            out.add((List<String>) invokeStatic(target, "newDirStreamGlob",
                    new Class<?>[]{Path.class, String.class}, sampleDir, "*.txt"));
            out.add((List<String>) invokeStatic(target, "newDirStreamFilter", new Class<?>[]{Path.class}, sampleDir));

            // Null preservation on non-existent File
            assertNull(invokeStatic(target, "listNames", new Class<?>[]{File.class}, missingDir.toFile()));
            assertNull(invokeStatic(target, "listFileNames", new Class<?>[]{File.class}, missingDir.toFile()));
            return out;
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    // ---- 3. hermeticFs & failOnUnhermeticFs ----

    @Test
    void hermeticFsAllowsWorkspaceAndTempAndBlocksOutsideAccess(@TempDir Path dir) throws Throwable {
        Class<?> target = loadTransformedTarget();
        Path workspace = dir.resolve("workspace");
        Files.createDirectories(workspace);

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("hermetic-fail");
        cfg.seed = 9L;
        cfg.projectRoot = workspace;
        cfg.hermeticFs = true;
        cfg.failOnUnhermeticFs = true;

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            // Allowed: projectRoot, non-existent subpath under projectRoot, java.io.tmpdir, /tmp
            Path inWorkspace = workspace.resolve("sub/allowed.txt");
            invokeStatic(target, "createDirectoriesNio", new Class<?>[]{Path.class}, inWorkspace.getParent());
            invokeStatic(target, "writeStringNio", new Class<?>[]{Path.class, String.class}, inWorkspace, "ok");
            assertEquals("ok", invokeStatic(target, "readStringNio", new Class<?>[]{Path.class}, inWorkspace));
            invokeStatic(target, "openFileOutputStream",
                    new Class<?>[]{String.class, byte[].class}, inWorkspace.toString(), new byte[]{65});
            assertEquals(65, invokeStatic(target, "openFileInputStream",
                    new Class<?>[]{String.class}, inWorkspace.toString()));
            invokeStatic(target, "openFileWriter",
                    new Class<?>[]{String.class, String.class}, inWorkspace.toString(), "hello");
            assertEquals('h', (int) (Integer) invokeStatic(target, "openFileReader",
                    new Class<?>[]{String.class}, inWorkspace.toString()));
            assertTrue((Long) invokeStatic(target, "openRandomAccessFile",
                    new Class<?>[]{String.class, String.class}, inWorkspace.toString(), "rw") >= 0L);

            Path tmpFile = Path.of("/tmp", "rewind-hermetic-allowed-" + ProcessHandle.current().pid() + ".txt");
            try {
                invokeStatic(target, "writeStringNio", new Class<?>[]{Path.class, String.class}, tmpFile, "tmp-ok");
                assertEquals("tmp-ok", invokeStatic(target, "readStringNio", new Class<?>[]{Path.class}, tmpFile));
            } finally {
                Files.deleteIfExists(tmpFile);
            }

            // Outside reads (/etc/hosts exists on both macOS and Linux) -> SecurityException
            Path etcHosts = Path.of("/etc/hosts");
            assertThrows(SecurityException.class, () ->
                    invokeStatic(target, "readStringNio", new Class<?>[]{Path.class}, etcHosts));
            assertThrows(SecurityException.class, () ->
                    invokeStatic(target, "openFileInputStream", new Class<?>[]{String.class}, "/etc/hosts"));
            assertThrows(SecurityException.class, () ->
                    invokeStatic(target, "openFileReader", new Class<?>[]{String.class}, "/etc/hosts"));
            assertThrows(SecurityException.class, () ->
                    invokeStatic(target, "openRandomAccessFile", new Class<?>[]{String.class, String.class}, "/etc/hosts", "r"));
            assertThrows(SecurityException.class, () ->
                    invokeStatic(target, "fileChannelRead", new Class<?>[]{Path.class}, etcHosts));

            // Outside writes/mkdir/delete/rename -> SecurityException before touching disk
            Path outsideWrite = Path.of("/etc/rewind-should-not-exist-test.txt");
            assertThrows(SecurityException.class, () ->
                    invokeStatic(target, "writeStringNio", new Class<?>[]{Path.class, String.class}, outsideWrite, "bad"));
            assertThrows(SecurityException.class, () ->
                    invokeStatic(target, "openFileOutputStream",
                            new Class<?>[]{String.class, byte[].class}, outsideWrite.toString(), new byte[]{1}));
            assertThrows(SecurityException.class, () ->
                    invokeStatic(target, "createDirectoryNio", new Class<?>[]{Path.class},
                            Path.of("/etc/rewind-should-not-exist-dir")));
            assertThrows(SecurityException.class, () ->
                    invokeStatic(target, "deleteNio", new Class<?>[]{Path.class}, outsideWrite));
            assertThrows(SecurityException.class, () ->
                    invokeStatic(target, "fileCreateNewFile", new Class<?>[]{File.class}, outsideWrite.toFile()));
            assertThrows(SecurityException.class, () ->
                    invokeStatic(target, "fileMkdir", new Class<?>[]{File.class},
                            new File("/etc/rewind-should-not-exist-dir")));
            assertThrows(SecurityException.class, () ->
                    invokeStatic(target, "fileDelete", new Class<?>[]{File.class}, outsideWrite.toFile()));
            assertThrows(SecurityException.class, () ->
                    invokeStatic(target, "fileRenameTo", new Class<?>[]{File.class, File.class},
                            inWorkspace.toFile(), outsideWrite.toFile()));
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }

        List<EventLog.CanonicalEvent> fsEvents = EventLog.readAll(cfg.runDir.resolve("events.jsonl")).stream()
                .filter(e -> e.kind == EventLog.EventKind.EXTERNAL_IO && "fs".equals(e.res))
                .toList();
        assertFalse(fsEvents.isEmpty());
        assertTrue(fsEvents.stream().anyMatch(e -> "fs.read".equals(e.op)));
        assertTrue(fsEvents.stream().anyMatch(e -> "fs.write".equals(e.op)));
        assertTrue(fsEvents.stream().anyMatch(e -> "fs.mkdir".equals(e.op)));
        assertTrue(fsEvents.stream().anyMatch(e -> "fs.delete".equals(e.op)));
        // Allowed workspace/tmp ops must not appear in EXTERNAL_IO events
        assertTrue(fsEvents.stream().noneMatch(e -> e.detail.contains("allowed.txt")));
    }

    @Test
    void hermeticFsAuditOnlyModeEmitsEventsWithoutThrowing(@TempDir Path dir) throws Throwable {
        Class<?> target = loadTransformedTarget();
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("hermetic-audit");
        cfg.seed = 10L;
        cfg.hermeticFs = true;
        cfg.failOnUnhermeticFs = false;

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            String hosts = (String) invokeStatic(target, "readStringNio", new Class<?>[]{Path.class}, Path.of("/etc/hosts"));
            assertNotNull(hosts);
            assertFalse((Boolean) invokeStatic(target, "deleteIfExistsNio",
                    new Class<?>[]{Path.class}, Path.of("/rewind-nonexistent-audit-path-xyz")));
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }

        List<String> ops = EventLog.readAll(cfg.runDir.resolve("events.jsonl")).stream()
                .filter(e -> e.kind == EventLog.EventKind.EXTERNAL_IO && "fs".equals(e.res))
                .map(e -> e.op)
                .toList();
        assertEquals(List.of("fs.read", "fs.delete"), ops);
    }

    // ---- 4. gcChaos ----

    @Test
    void gcChaosEvictsWeakRefDeterministicallyWithZeroDeadlock(@TempDir Path dir) throws Throwable {
        Class<?> target = loadTransformedTarget();

        String hash1 = runGcChaosCase(target, dir.resolve("gc1"), 55L);
        String hash2 = runGcChaosCase(target, dir.resolve("gc2"), 55L);
        assertEquals(hash1, hash2);

        List<EventLog.CanonicalEvent> events = EventLog.readAll(dir.resolve("gc1/events.jsonl"));
        long gcCount = events.stream()
                .filter(e -> e.kind == EventLog.EventKind.STEP && "gc.collect".equals(e.op))
                .count();
        assertTrue(gcCount > 0 && gcCount <= 16, "Expected bounded gc.collect events, got " + gcCount);
    }

    private String runGcChaosCase(Class<?> target, Path runDir, long seed) throws Throwable {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.gcChaos = true;

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        RewindScheduler.SessionResult res;
        try {
            boolean evicted = (Boolean) invokeStatic(target, "exerciseWeakRefEviction", new Class<?>[]{int.class}, 300);
            assertTrue(evicted, "WeakReference should be evicted under gcChaos");
            invokeStatic(target, "multiThreadGcChaosWithLock", new Class<?>[0]);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
        return res.eventHash;
    }

    // ---- 5. detectSubprocess orphan cleanup, hardcoded bind(), tcp_partial_read, synonyms ----

    @Test
    void detectSubprocessKillsOrphanedGrandchildAndFailsSession(@TempDir Path dir) throws Throwable {
        Class<?> target = loadTransformedTarget();
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("orphan");
        cfg.seed = 33L;
        cfg.detectSubprocess = true;

        long orphanPid = -1L;
        final boolean[] aliveAfterEnd = {false};
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        RewindScheduler.SessionResult res;
        try {
            Process shProc = (Process) invokeStatic(target, "spawnShellCommand",
                    new Class<?>[]{String.class}, "sleep 30 >/dev/null 2>&1 & echo $!");
            String pidOut;
            try (InputStream in = shProc.getInputStream()) {
                pidOut = new String(in.readAllBytes(), StandardCharsets.UTF_8).trim();
            }
            assertTrue(shProc.waitFor(5, TimeUnit.SECONDS));
            assertFalse(shProc.isAlive(), "Direct shell child must have already exited to create an orphan");
            orphanPid = Long.parseLong(pidOut);
            assertTrue(ProcessHandle.of(orphanPid).map(ProcessHandle::isAlive).orElse(false),
                    "Orphaned grandchild should be alive before endSession()");
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            try {
                res = sched.endSession(err);
            } finally {
                if (orphanPid > 0) {
                    final long pid = orphanPid;
                    aliveAfterEnd[0] = ProcessHandle.of(pid).map(ProcessHandle::isAlive).orElse(false);
                    ProcessHandle.of(pid).ifPresent(ProcessHandle::destroyForcibly);
                }
            }
        }

        assertEquals("fail", res.status);
        assertEquals(1, res.exitCode);
        assertNotNull(res.failure);
        assertEquals("external_io", res.failure.kind);
        // The orphan (re-parented, its shell exited) is no longer a descendant of this JVM, so A2:WARM-11 lets
        // the group scan kill it only when this JVM leads a dedicated process group (the CLI's fresh and warm
        // workers). Under a shared group (Gradle test worker) it must be reported but left running.
        long selfPid = ProcessHandle.current().pid();
        boolean dedicated = psPgid(selfPid) == selfPid;
        final String orphanRes = "pid=" + orphanPid;
        List<EventLog.CanonicalEvent> events = EventLog.readAll(cfg.runDir.resolve("events.jsonl"));
        assertTrue(events.stream().anyMatch(e ->
                e.kind == EventLog.EventKind.EXTERNAL_IO && "subprocess.orphan".equals(e.op)
                        && orphanRes.equals(e.res)));
        if (dedicated) {
            assertFalse(aliveAfterEnd[0], "Orphan in a dedicated process group must be destroyed by endSession()");
        } else {
            assertTrue(aliveAfterEnd[0], "Orphan of unproven ownership in a shared group must NOT be killed");
            assertTrue(res.failure.message.contains("not killed"), res.failure.message);
        }
    }

    static long psPgid(long pid) throws IOException, InterruptedException {
        Process p = new ProcessBuilder("ps", "-o", "pgid=", "-p", Long.toString(pid)).start();
        String out;
        try (InputStream in = p.getInputStream()) {
            out = new String(in.readAllBytes(), StandardCharsets.UTF_8).trim();
        }
        p.waitFor(5, TimeUnit.SECONDS);
        return Long.parseLong(out);
    }

    @Test
    void hardcodedBindPortIsFlaggedWhileEphemeralPortZeroIsAllowed(@TempDir Path dir) throws Throwable {
        Class<?> target = loadTransformedTarget();
        int freePort1 = findFreeLoopbackPort();
        int freePort2 = findFreeLoopbackPort();

        // 1) Ephemeral port 0 must NOT trigger socket.bind or fail under failOnExternalIo
        RewindScheduler.SessionConfig zeroCfg = new RewindScheduler.SessionConfig();
        zeroCfg.runDir = dir.resolve("bind-zero");
        zeroCfg.seed = 41L;
        zeroCfg.detectExternalIo = true;
        zeroCfg.failOnExternalIo = true;

        RewindScheduler zeroSched = RewindScheduler.startSession(zeroCfg);
        Throwable zeroErr = null;
        try {
            invokeStatic(target, "bindSocket", new Class<?>[]{int.class}, 0);
            assertTrue((Integer) invokeStatic(target, "bindServerSocket", new Class<?>[]{int.class}, 0) > 0);
            assertTrue((Integer) invokeStatic(target, "newServerSocketCtor", new Class<?>[]{int.class}, 0) > 0);
            assertTrue((Integer) invokeStatic(target, "bindServerSocketChannel", new Class<?>[]{int.class}, 0) > 0);
            assertTrue((Integer) invokeStatic(target, "bindSocketChannel", new Class<?>[]{int.class}, 0) > 0);
        } catch (Throwable t) {
            zeroErr = t;
            throw t;
        } finally {
            assertEquals("pass", zeroSched.endSession(zeroErr).status);
        }
        assertTrue(EventLog.readAll(zeroCfg.runDir.resolve("events.jsonl")).stream()
                .noneMatch(e -> "socket.bind".equals(e.op)));

        // 2) Hardcoded non-zero port throws IOException when failOnExternalIo=true and emits socket.bind
        RewindScheduler.SessionConfig failCfg = new RewindScheduler.SessionConfig();
        failCfg.runDir = dir.resolve("bind-fail");
        failCfg.seed = 42L;
        failCfg.detectExternalIo = true;
        failCfg.failOnExternalIo = true;

        RewindScheduler failSched = RewindScheduler.startSession(failCfg);
        Throwable failErr = null;
        try (java.nio.channels.DatagramChannel preOpenedDc = java.nio.channels.DatagramChannel.open()) {
            assertThrows(IOException.class, () -> invokeStatic(target, "bindSocket", new Class<?>[]{int.class}, freePort1));
            assertThrows(IOException.class, () -> invokeStatic(target, "bindServerSocket", new Class<?>[]{int.class}, freePort1));
            assertThrows(IOException.class, () -> invokeStatic(target, "newServerSocketCtor", new Class<?>[]{int.class}, freePort1));
            assertThrows(IOException.class, () -> invokeStatic(target, "bindServerSocketChannel", new Class<?>[]{int.class}, freePort1));
            assertThrows(IOException.class, () -> invokeStatic(target, "bindSocketChannel", new Class<?>[]{int.class}, freePort1));
            assertThrows(IOException.class, () -> invokeStatic(
                    target, "bindExistingDatagramChannel",
                    new Class<?>[]{java.nio.channels.DatagramChannel.class, int.class}, preOpenedDc, freePort2));
        } catch (Throwable t) {
            failErr = t;
            throw t;
        } finally {
            assertEquals("pass", failSched.endSession(failErr).status);
        }

        long bindEvents = EventLog.readAll(failCfg.runDir.resolve("events.jsonl")).stream()
                .filter(e -> e.kind == EventLog.EventKind.EXTERNAL_IO
                        && "socket.bind".equals(e.op)
                        && e.detail.contains("hardcoded_port="))
                .count();
        assertEquals(6L, bindEvents);
    }

    @Test
    void tcpPartialReadFaultInjectIsDeterministicAndZeroOverheadWhenDisabled(@TempDir Path dir) throws Throwable {
        Class<?> target = loadTransformedTarget();
        byte[] payload = "0123456789abcdef0123456789abcdef".getBytes(StandardCharsets.UTF_8);

        try (ServerSocket server = new ServerSocket(0, 16, InetAddress.getLoopbackAddress())) {
            int port = server.getLocalPort();
            Thread acceptor = new Thread(() -> {
                while (!server.isClosed()) {
                    try (Socket conn = server.accept();
                         OutputStream out = conn.getOutputStream()) {
                        out.write(payload);
                        out.flush();
                    } catch (IOException ignored) {
                        if (server.isClosed()) break;
                    }
                }
            }, "rewind-test-tcp-server");
            acceptor.setDaemon(true);
            acceptor.start();

            // Disabled: full 32 bytes read in single call, zero socket.partial_read events
            RewindScheduler.SessionConfig offCfg = new RewindScheduler.SessionConfig();
            offCfg.runDir = dir.resolve("partial-off");
            offCfg.seed = 1L;
            RewindScheduler offSched = RewindScheduler.startSession(offCfg);
            Throwable offErr = null;
            try {
                assertEquals(new String(payload, StandardCharsets.UTF_8),
                        invokeStatic(target, "readSocketSingleCall", new Class<?>[]{int.class, int.class}, port, 32));
                assertEquals(new String(payload, StandardCharsets.UTF_8),
                        invokeStatic(target, "readSocketChannelSingleCall", new Class<?>[]{int.class, int.class}, port, 32));
            } catch (Throwable t) {
                offErr = t;
                throw t;
            } finally {
                assertEquals("pass", offSched.endSession(offErr).status);
            }
            assertTrue(EventLog.readAll(offCfg.runDir.resolve("events.jsonl")).stream()
                    .noneMatch(e -> "socket.partial_read".equals(e.op)));

            // Enabled via tcp_partial_read: deterministic partial reads < 32
            List<String> runA = runPartialReadPair(target, dir.resolve("partial-a"), port, "tcp_partial_read", 88L);
            List<String> runB = runPartialReadPair(target, dir.resolve("partial-b"), port, "tcp-partial-read", 88L);
            assertEquals(runA, runB);
            assertTrue(runA.get(0).length() >= 1 && runA.get(0).length() < 32,
                    "Expected partial Socket read, got len=" + runA.get(0).length());
            assertTrue(runA.get(1).length() >= 1 && runA.get(1).length() < 32,
                    "Expected partial SocketChannel read, got len=" + runA.get(1).length());
            assertTrue("0123456789abcdef0123456789abcdef".startsWith(runA.get(0)));
            assertTrue("0123456789abcdef0123456789abcdef".startsWith(runA.get(1)));

            long partialEvents = EventLog.readAll(dir.resolve("partial-a/events.jsonl")).stream()
                    .filter(e -> e.kind == EventLog.EventKind.EXTERNAL_IO && "socket.partial_read".equals(e.op))
                    .count();
            assertEquals(2L, partialEvents);
        }
    }

    private List<String> runPartialReadPair(
            Class<?> target, Path runDir, int port, String faultToken, long seed) throws Throwable {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.faultInject = List.of(faultToken);

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            String s1 = (String) invokeStatic(target, "readSocketSingleCall", new Class<?>[]{int.class, int.class}, port, 32);
            String s2 = (String) invokeStatic(target, "readSocketChannelSingleCall", new Class<?>[]{int.class, int.class}, port, 32);
            return List.of(s1, s2);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void subprocessSlowAndFailFaultSynonymsWork(@TempDir Path dir) throws Throwable {
        Class<?> target = loadTransformedTarget();
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("subproc-synonyms");
        cfg.seed = 99L;
        cfg.faultInject = List.of("subprocess_slow", "subprocess_fail");

        int errors = 0;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        RewindScheduler.SessionResult res;
        try {
            for (int i = 0; i < 10; i++) {
                try {
                    Process p = (Process) invokeStatic(target, "spawnShellCommand",
                            new Class<?>[]{String.class}, "true");
                    p.waitFor(5, TimeUnit.SECONDS);
                } catch (IOException e) {
                    assertTrue(e.getMessage().contains("rewind injected subprocess fault"));
                    errors++;
                }
            }
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
        assertTrue(errors > 0 && errors < 10, "Expected ~40% subprocess_fail faults, got " + errors);
        assertTrue(res.virtualTimeNs >= 10_000_000L * 10, "Expected subprocess_slow latency advance");
    }
}
