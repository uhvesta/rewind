package dev.rewind.rt;

import dev.rewind.agent.BytecodeCache;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.io.IOException;
import java.lang.ref.Cleaner;
import java.lang.ref.Reference;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.MessageDigest;
import java.security.SecureRandom;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashSet;
import java.util.List;
import java.util.Set;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertTrue;

class PerfAndWarmRuntimeTest {

    @FunctionalInterface
    private interface SessionBody {
        void run(RewindScheduler sched) throws Exception;
    }

    private static final class SessionOutcome {
        final RewindScheduler.SessionResult result;
        final Throwable error;

        SessionOutcome(RewindScheduler.SessionResult result, Throwable error) {
            this.result = result;
            this.error = error;
        }
    }

    private static RewindScheduler.SessionConfig newConfig(Path runDir, long seed) {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.strategy = RewindScheduler.Strategy.PCT;
        cfg.depth = 3;
        cfg.maxSteps = 50_000L;
        cfg.recordManifest = false;
        return cfg;
    }

    private static SessionOutcome runSession(RewindScheduler.SessionConfig cfg, SessionBody body) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        RewindScheduler.SessionResult res;
        try {
            body.run(sched);
        } catch (Throwable t) {
            err = t;
        } finally {
            res = sched.endSession(err);
        }
        return new SessionOutcome(res, err);
    }

    private static List<EventLog.CanonicalEvent> eventsWithOp(Path runDir, String op) throws IOException {
        List<EventLog.CanonicalEvent> all = EventLog.readAll(runDir.resolve("events.jsonl"));
        List<EventLog.CanonicalEvent> filtered = new ArrayList<>();
        for (EventLog.CanonicalEvent ev : all) {
            if (op.equals(ev.op)) {
                filtered.add(ev);
            }
        }
        return filtered;
    }

    private static String sha256Hex(byte[] data) throws Exception {
        MessageDigest md = MessageDigest.getInstance("SHA-256");
        return EventLog.toLowerHex(md.digest(data));
    }

    private static void restoreProperty(String key, String prev) {
        if (prev == null) {
            System.clearProperty(key);
        } else {
            System.setProperty(key, prev);
        }
    }

    private static void deleteRecursively(Path root) {
        if (root == null || !Files.exists(root)) {
            return;
        }
        try (java.util.stream.Stream<Path> walk = Files.walk(root)) {
            List<Path> paths = walk.sorted(java.util.Comparator.reverseOrder())
                    .collect(java.util.stream.Collectors.toList());
            for (Path p : paths) {
                Files.deleteIfExists(p);
            }
        } catch (IOException ignored) {
        }
    }

    // ---- 1. BytecodeCache ----

    @Test
    void bytecodeCacheKeysHitsMissesMagicDisablementAndConcurrency(@TempDir Path dir) throws Exception {
        String prevDir = System.getProperty("rewind.bytecodeCacheDir");
        String prevEnabled = System.getProperty("rewind.bytecodeCache");
        Path cacheDir = dir.resolve("bc-cache");
        BytecodeCache.resetForTests();
        try {
            System.setProperty("rewind.bytecodeCacheDir", cacheDir.toString());
            System.clearProperty("rewind.bytecodeCache");
            assertTrue(BytecodeCache.isEnabled());
            assertEquals(cacheDir, BytecodeCache.resolveCacheDir());

            byte[] raw1 = new byte[]{(byte) 0xCA, (byte) 0xFE, (byte) 0xBA, (byte) 0xBE, 1, 2, 3, 4};
            byte[] raw2 = new byte[]{(byte) 0xCA, (byte) 0xFE, (byte) 0xBA, (byte) 0xBE, 1, 2, 3, 5};
            String keyBase = BytecodeCache.computeKey(raw1, "1.0.0", "flags=a");
            assertEquals(64, keyBase.length());
            assertEquals(keyBase, BytecodeCache.computeKey(raw1, "1.0.0", "flags=a"));
            assertNotEquals(keyBase, BytecodeCache.computeKey(raw2, "1.0.0", "flags=a"));
            assertNotEquals(keyBase, BytecodeCache.computeKey(raw1, "1.0.1", "flags=a"));
            assertNotEquals(keyBase, BytecodeCache.computeKey(raw1, "1.0.0", "flags=b"));

            assertNull(BytecodeCache.get(keyBase));
            assertNull(BytecodeCache.get(""));
            assertNull(BytecodeCache.get(null));
            assertEquals(0L, BytecodeCache.getHits());
            assertEquals(3L, BytecodeCache.getMisses());

            byte[] transformed = new byte[]{(byte) 0xCA, (byte) 0xFE, (byte) 0xBA, (byte) 0xBE, 9, 8, 7, 6};
            BytecodeCache.put(keyBase, transformed);
            Path diskEntry = cacheDir.resolve(keyBase + ".class");
            assertTrue(Files.isRegularFile(diskEntry));
            assertArrayEquals(transformed, Files.readAllBytes(diskEntry));

            // L1 hit
            assertArrayEquals(transformed, BytecodeCache.get(keyBase));
            assertEquals(1L, BytecodeCache.getHits());
            assertEquals(3L, BytecodeCache.getMisses());

            // Clear L1 + counters -> verify L2 hit repopulates L1, followed by L1 hit
            BytecodeCache.resetForTests();
            assertEquals(0L, BytecodeCache.getHits());
            assertEquals(0L, BytecodeCache.getMisses());
            assertArrayEquals(transformed, BytecodeCache.get(keyBase));
            assertEquals(1L, BytecodeCache.getHits());
            assertEquals(0L, BytecodeCache.getMisses());
            assertArrayEquals(transformed, BytecodeCache.get(keyBase));
            assertEquals(2L, BytecodeCache.getHits());
            assertEquals(0L, BytecodeCache.getMisses());

            // Corrupt 0xCAFEBABE validation: ignore corrupt or truncated entries cleanly
            String corruptKey1 = BytecodeCache.computeKey(raw2, "1.0.0", "corrupt1");
            String corruptKey2 = BytecodeCache.computeKey(raw2, "1.0.0", "corrupt2");
            String shortPutKey = BytecodeCache.computeKey(raw2, "1.0.0", "short");
            Files.write(cacheDir.resolve(corruptKey1 + ".class"), new byte[]{0x00, 0x01, 0x02, 0x03, 0x04});
            Files.write(cacheDir.resolve(corruptKey2 + ".class"), new byte[]{(byte) 0xCA, (byte) 0xFE, (byte) 0xBA});
            BytecodeCache.put(shortPutKey, new byte[]{(byte) 0xCA, (byte) 0xFE, (byte) 0xBA});
            assertFalse(Files.exists(cacheDir.resolve(shortPutKey + ".class")));

            assertNull(BytecodeCache.get(corruptKey1));
            assertNull(BytecodeCache.get(corruptKey2));
            assertNull(BytecodeCache.get(shortPutKey));
            assertEquals(2L, BytecodeCache.getHits());
            assertEquals(3L, BytecodeCache.getMisses());

            // Disablement via rewind.bytecodeCache=false / 0
            String disabledKey = BytecodeCache.computeKey(raw2, "1.0.0", "disabled");
            String prePopulatedKey = BytecodeCache.computeKey(raw2, "1.0.0", "prepop");
            Files.write(cacheDir.resolve(prePopulatedKey + ".class"), transformed);
            System.setProperty("rewind.bytecodeCache", "false");
            assertFalse(BytecodeCache.isEnabled());
            BytecodeCache.resetForTests();

            assertNull(BytecodeCache.get(prePopulatedKey));
            assertEquals(1L, BytecodeCache.getMisses());
            BytecodeCache.put(disabledKey, transformed);
            assertFalse(Files.exists(cacheDir.resolve(disabledKey + ".class")));

            System.setProperty("rewind.bytecodeCache", "0");
            assertFalse(BytecodeCache.isEnabled());

            // Re-enable for concurrent write/read safety test
            System.clearProperty("rewind.bytecodeCache");
            assertTrue(BytecodeCache.isEnabled());
            BytecodeCache.resetForTests();

            String raceKey = BytecodeCache.computeKey(raw1, "1.0.0", "concurrent");
            byte[] payloadA = new byte[128];
            byte[] payloadB = new byte[128];
            payloadA[0] = payloadB[0] = (byte) 0xCA;
            payloadA[1] = payloadB[1] = (byte) 0xFE;
            payloadA[2] = payloadB[2] = (byte) 0xBA;
            payloadA[3] = payloadB[3] = (byte) 0xBE;
            for (int i = 4; i < 128; i++) {
                payloadA[i] = 0x11;
                payloadB[i] = 0x22;
            }

            int threadCount = 8;
            CountDownLatch startGate = new CountDownLatch(1);
            CountDownLatch doneGate = new CountDownLatch(threadCount);
            AtomicReference<Throwable> threadErr = new AtomicReference<>();
            List<Thread> workers = new ArrayList<>();
            for (int t = 0; t < threadCount; t++) {
                final int idx = t;
                Thread worker = new Thread(() -> {
                    try {
                        startGate.await();
                        byte[] mine = (idx % 2 == 0) ? payloadA : payloadB;
                        for (int iter = 0; iter < 50; iter++) {
                            BytecodeCache.put(raceKey, mine);
                            byte[] got = BytecodeCache.get(raceKey);
                            assertNotNull(got);
                            assertEquals(128, got.length);
                            byte expectedFill = got[4];
                            assertTrue(expectedFill == 0x11 || expectedFill == 0x22);
                            for (int b = 4; b < got.length; b++) {
                                assertEquals(expectedFill, got[b], "Torn read at byte " + b);
                            }
                        }
                    } catch (Throwable err) {
                        threadErr.compareAndSet(null, err);
                    } finally {
                        doneGate.countDown();
                    }
                });
                workers.add(worker);
                worker.start();
            }
            startGate.countDown();
            assertTrue(doneGate.await(15, TimeUnit.SECONDS));
            for (Thread w : workers) {
                w.join(2000);
            }
            if (threadErr.get() != null) {
                throw new AssertionError("Concurrent BytecodeCache failure", threadErr.get());
            }
            byte[] diskRaceBytes = Files.readAllBytes(cacheDir.resolve(raceKey + ".class"));
            assertEquals(128, diskRaceBytes.length);
            byte fill = diskRaceBytes[4];
            assertTrue(fill == 0x11 || fill == 0x22);
            for (int b = 4; b < diskRaceBytes.length; b++) {
                assertEquals(fill, diskRaceBytes[b]);
            }
            try (java.util.stream.Stream<Path> files = Files.list(cacheDir)) {
                assertEquals(0L, files.filter(p -> p.getFileName().toString().endsWith(".tmp")).count());
            }
        } finally {
            BytecodeCache.resetForTests();
            restoreProperty("rewind.bytecodeCacheDir", prevDir);
            restoreProperty("rewind.bytecodeCache", prevEnabled);
        }
    }

    // ---- 2. EventLog Zero-Alloc Streaming SHA-256 & passFast ----

    @Test
    void eventLogStreamingSha256ByteParityAcrossEncodings(@TempDir Path dir) throws Exception {
        List<EventLog.CanonicalEvent> events = new ArrayList<>();
        events.add(new EventLog.CanonicalEvent(
                0L, 0L, "T0", EventLog.EventKind.RUN_START, "session.start", "", "", "seed=42 ascii"));
        events.add(new EventLog.CanonicalEvent(
                1L, 123L, "T1", EventLog.EventKind.MEM_WRITE, "putfield", "Foo.java:10", "Foo#x",
                "quotes=\"hi\" slash=\\ nl=\n cr=\r tab=\t bs=\b ff=\f"));
        events.add(new EventLog.CanonicalEvent(
                2L, 456L, "T1", EventLog.EventKind.STEP, "ctrl", "Foo.java:11", "ctrl\u0001\u0007\u001f",
                "nul=\u0000 soh=\u0001 us=\u001f"));
        events.add(new EventLog.CanonicalEvent(
                3L, 789L, "T2", EventLog.EventKind.MEM_READ, "getfield", "日本語.java:12", "日本語#項目",
                "BMP=中文日本語한국어 supp=😀🎉🚀𐍈"));

        // Exceed DEFERRED_CHUNK_SIZE (16384 bytes) to exercise multi-chunk deferred storage & cached fields
        StringBuilder longDetail = new StringBuilder();
        for (int i = 0; i < 40; i++) {
            longDetail.append("chunk-😀-\"esc\"-日本語-\\-");
        }
        for (int i = 4; i < 60; i++) {
            events.add(new EventLog.CanonicalEvent(
                    i, i * 1000L, "T" + (i % 3), EventLog.EventKind.STEP, "line",
                    "Loc" + (i % 4) + ".java:" + i, "res-" + i, longDetail.toString() + "#" + i));
        }

        Path normalPath = dir.resolve("normal-events.jsonl");
        Path deferredPath = dir.resolve("deferred-events.jsonl");
        String normalHash;
        String deferredHash;

        try (EventLog normalLog = new EventLog(normalPath, false);
             EventLog deferredLog = new EventLog(deferredPath, true)) {
            for (EventLog.CanonicalEvent ev : events) {
                normalLog.append(ev);
                deferredLog.append(ev);
            }
            assertTrue(Files.exists(normalPath));
            assertFalse(Files.exists(deferredPath));
            assertEquals(events.size(), normalLog.getEventCount());
            assertEquals(events.size(), deferredLog.getEventCount());

            normalHash = normalLog.getEventHash();
            deferredHash = deferredLog.getEventHash();
            assertEquals(normalHash, deferredHash);

            deferredLog.materializeIfDeferred();
        }

        assertTrue(Files.exists(deferredPath));
        byte[] normalBytes = Files.readAllBytes(normalPath);
        byte[] deferredBytes = Files.readAllBytes(deferredPath);
        assertTrue(normalBytes.length > 32_768);
        assertArrayEquals(normalBytes, deferredBytes);

        String expectedDigest = "sha256:" + sha256Hex(normalBytes);
        assertEquals(expectedDigest, normalHash);
        assertEquals(expectedDigest, deferredHash);

        StringBuilder canonicalConcat = new StringBuilder();
        for (EventLog.CanonicalEvent ev : events) {
            canonicalConcat.append(ev.toCanonicalLine());
        }
        assertArrayEquals(canonicalConcat.toString().getBytes(StandardCharsets.UTF_8), normalBytes);
    }

    @Test
    void schedulerPassFastDefersOnPassAndMaterializesOnFailReplayForkAndDebug(@TempDir Path dir) throws Exception {
        SessionBody passingWorkload = sched -> {
            Object lock = new Object();
            RewindThread t1 = new RewindThread(() -> {
                RewindHooks.monitorEnter(lock, "PassFast.java", 10);
                try {
                    RewindHooks.onStep("PassFast", "PassFast.java", 11, "line");
                } finally {
                    RewindHooks.monitorExit(lock, "PassFast.java", 12);
                }
            });
            t1.start();
            RewindHooks.monitorEnter(lock, "PassFast.java", 20);
            try {
                RewindHooks.onStep("PassFast", "PassFast.java", 21, "line");
            } finally {
                RewindHooks.monitorExit(lock, "PassFast.java", 22);
            }
            RewindHooks.threadJoin(t1, "PassFast.java", 23);
        };

        SessionBody failingWorkload = sched -> {
            passingWorkload.run(sched);
            throw new AssertionError("expected passFast failure");
        };

        // 1. Normal RUN (passFast=false, PASS)
        Path normalRunDir = dir.resolve("run-normal");
        RewindScheduler.SessionConfig normalCfg = newConfig(normalRunDir, 42L);
        normalCfg.passFast = false;
        SessionOutcome normalOut = runSession(normalCfg, passingWorkload);
        assertEquals("pass", normalOut.result.status);
        assertTrue(Files.isRegularFile(normalRunDir.resolve("events.jsonl")));

        // 2. passFast=true + PASS -> events.jsonl NOT on disk, identical eventHash & eventCount
        Path passFastDir = dir.resolve("run-passfast");
        RewindScheduler.SessionConfig passFastCfg = newConfig(passFastDir, 42L);
        passFastCfg.passFast = true;
        SessionOutcome passFastOut = runSession(passFastCfg, passingWorkload);
        assertEquals("pass", passFastOut.result.status);
        assertFalse(Files.exists(passFastDir.resolve("events.jsonl")));
        assertEquals(normalOut.result.eventHash, passFastOut.result.eventHash);
        assertEquals(normalOut.result.eventCount, passFastOut.result.eventCount);

        // 3. passFast=true + FAIL -> events.jsonl materialized on disk matching passFast=false + FAIL
        Path failNormalDir = dir.resolve("fail-normal");
        RewindScheduler.SessionConfig failNormalCfg = newConfig(failNormalDir, 42L);
        failNormalCfg.passFast = false;
        SessionOutcome failNormalOut = runSession(failNormalCfg, failingWorkload);
        assertEquals("fail", failNormalOut.result.status);

        Path failFastDir = dir.resolve("fail-passfast");
        RewindScheduler.SessionConfig failFastCfg = newConfig(failFastDir, 42L);
        failFastCfg.passFast = true;
        SessionOutcome failFastOut = runSession(failFastCfg, failingWorkload);
        assertEquals("fail", failFastOut.result.status);
        assertTrue(Files.isRegularFile(failFastDir.resolve("events.jsonl")));
        assertEquals(failNormalOut.result.eventHash, failFastOut.result.eventHash);
        assertEquals("sha256:" + sha256Hex(Files.readAllBytes(failFastDir.resolve("events.jsonl"))),
                failFastOut.result.eventHash);

        // 4. passFast=true + debug=true + PASS -> events.jsonl written on disk with identical hash
        Path debugDir = dir.resolve("debug-passfast");
        RewindScheduler.SessionConfig debugCfg = newConfig(debugDir, 42L);
        debugCfg.passFast = true;
        debugCfg.debug = true;
        SessionOutcome debugOut = runSession(debugCfg, passingWorkload);
        assertEquals("pass", debugOut.result.status);
        assertTrue(Files.isRegularFile(debugDir.resolve("events.jsonl")));
        assertEquals(normalOut.result.eventHash, debugOut.result.eventHash);

        // 5. passFast=true + Mode.REPLAY -> events.jsonl written on disk with identical hash
        Path replayDir = dir.resolve("replay-passfast");
        RewindScheduler.SessionConfig replayCfg = newConfig(replayDir, 42L);
        replayCfg.passFast = true;
        replayCfg.mode = RewindScheduler.Mode.REPLAY;
        replayCfg.parentSchedulePath = normalRunDir.resolve("schedule.bin");
        SessionOutcome replayOut = runSession(replayCfg, passingWorkload);
        assertEquals("pass", replayOut.result.status);
        assertTrue(Files.isRegularFile(replayDir.resolve("events.jsonl")));
        assertEquals(normalOut.result.eventHash, replayOut.result.eventHash);

        // 6. passFast=true + Mode.FORK -> events.jsonl written on disk matching passFast=false + Mode.FORK
        Path forkNormalDir = dir.resolve("fork-normal");
        RewindScheduler.SessionConfig forkNormalCfg = newConfig(forkNormalDir, 99L);
        forkNormalCfg.passFast = false;
        forkNormalCfg.mode = RewindScheduler.Mode.FORK;
        forkNormalCfg.forkFromStep = 1L;
        forkNormalCfg.parentSchedulePath = normalRunDir.resolve("schedule.bin");
        SessionOutcome forkNormalOut = runSession(forkNormalCfg, passingWorkload);
        assertEquals("pass", forkNormalOut.result.status);

        Path forkFastDir = dir.resolve("fork-passfast");
        RewindScheduler.SessionConfig forkFastCfg = newConfig(forkFastDir, 99L);
        forkFastCfg.passFast = true;
        forkFastCfg.mode = RewindScheduler.Mode.FORK;
        forkFastCfg.forkFromStep = 1L;
        forkFastCfg.parentSchedulePath = normalRunDir.resolve("schedule.bin");
        SessionOutcome forkFastOut = runSession(forkFastCfg, passingWorkload);
        assertEquals("pass", forkFastOut.result.status);
        assertTrue(Files.isRegularFile(forkFastDir.resolve("events.jsonl")));
        assertEquals(forkNormalOut.result.eventHash, forkFastOut.result.eventHash);
        assertEquals("sha256:" + sha256Hex(Files.readAllBytes(forkFastDir.resolve("events.jsonl"))),
                forkFastOut.result.eventHash);
    }

    // ---- 3. FastTrack Single-long Epoch + Flat long[] Vector Clocks ----

    @Test
    void fastTrackSynchronizedAccessesProduceZeroDataRaces(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = newConfig(dir.resolve("ft-sync"), 17L);
        cfg.detectRaces = true;
        cfg.staleReads = true;

        SessionOutcome out = runSession(cfg, sched -> {
            // 1. RewindReentrantLock synchronization across 2 threads
            Object lockTarget = new Object();
            RewindReentrantLock lock = new RewindReentrantLock();
            int[] lockShared = {0};
            RewindThread l1 = new RewindThread(() -> {
                lock.lock();
                try {
                    RewindHooks.onFieldAccess(lockTarget, "pkg/LockBox", "val", true, false, "LockBox.java", 10);
                    lockShared[0] = 42;
                } finally {
                    lock.unlock();
                }
            });
            RewindThread l2 = new RewindThread(() -> {
                lock.lock();
                try {
                    RewindHooks.onFieldAccess(lockTarget, "pkg/LockBox", "val", false, false, "LockBox.java", 20);
                    int v = lockShared[0];
                    assertTrue(v == 0 || v == 42);
                } finally {
                    lock.unlock();
                }
            });
            l1.start();
            l2.start();
            RewindHooks.threadJoin(l1, "LockBox.java", 21);
            RewindHooks.threadJoin(l2, "LockBox.java", 22);

            // 2. Atomic happens-before synchronization across 2 threads
            Object atomicBox = new Object();
            AtomicInteger atomicFlag = new AtomicInteger(0);
            int[] atomicPayload = {0};
            RewindThread a1 = new RewindThread(() -> {
                RewindHooks.onFieldAccess(atomicBox, "pkg/AtomicBox", "data", true, false, "AtomicBox.java", 30);
                atomicPayload[0] = 7;
                atomicFlag.set(1);
                RewindHooks.onAtomicAfter(atomicFlag, "set", true);
            });
            RewindThread a2 = new RewindThread(() -> {
                while (true) {
                    int f = atomicFlag.get();
                    RewindHooks.onAtomicAfter(atomicFlag, "get", true);
                    if (f == 1) {
                        break;
                    }
                    RewindHooks.onStep("AtomicBox", "AtomicBox.java", 35, "line");
                }
                RewindHooks.onFieldAccess(atomicBox, "pkg/AtomicBox", "data", false, false, "AtomicBox.java", 37);
                assertEquals(7, atomicPayload[0]);
            });
            a1.start();
            a2.start();
            RewindHooks.threadJoin(a1, "AtomicBox.java", 38);
            RewindHooks.threadJoin(a2, "AtomicBox.java", 39);

            // 3. Volatile happens-before synchronization across 2 threads
            Object volBox = new Object();
            boolean[] volFlag = {false};
            int[] volPayload = {0};
            RewindThread v1 = new RewindThread(() -> {
                RewindHooks.onFieldAccess(volBox, "pkg/VolBox", "payload", true, false, "VolBox.java", 40);
                volPayload[0] = 99;
                volFlag[0] = true;
                RewindHooks.onFieldAccess(volBox, "pkg/VolBox", "ready", true, true, "VolBox.java", 42);
            });
            RewindThread v2 = new RewindThread(() -> {
                while (true) {
                    RewindHooks.onFieldAccess(volBox, "pkg/VolBox", "ready", false, true, "VolBox.java", 45);
                    if (volFlag[0]) {
                        break;
                    }
                    RewindHooks.onStep("VolBox", "VolBox.java", 46, "line");
                }
                RewindHooks.onFieldAccess(volBox, "pkg/VolBox", "payload", false, false, "VolBox.java", 48);
                assertEquals(99, volPayload[0]);
            });
            v1.start();
            v2.start();
            RewindHooks.threadJoin(v1, "VolBox.java", 49);
            RewindHooks.threadJoin(v2, "VolBox.java", 50);
        });

        assertEquals("pass", out.result.status);
        assertTrue(eventsWithOp(cfg.runDir, "diag.data_race").isEmpty());
    }

    @Test
    void fastTrackDetectsRacesAcrossTwoAndThreePlusThreadsAndReplaysDeterministically(@TempDir Path dir)
            throws Exception {
        SessionBody racyBody = sched -> {
            // 2-thread unsynchronized conflicting write & read (single-long epoch conflict)
            Object twoThreadTarget = new Object();
            RewindThread t1 = new RewindThread(() ->
                    RewindHooks.onFieldAccess(twoThreadTarget, "pkg/Race2", "val", true, false, "Race2.java", 10));
            RewindThread t2 = new RewindThread(() ->
                    RewindHooks.onFieldAccess(twoThreadTarget, "pkg/Race2", "val", false, false, "Race2.java", 15));
            t1.start();
            t2.start();
            RewindHooks.threadJoin(t1, "Race2.java", 20);
            RewindHooks.threadJoin(t2, "Race2.java", 21);

            // 4-thread access: distinct readers under distinct locks force FastTrack epoch -> long[] promotion,
            // followed by concurrent readers/writer under disjoint locks.
            Object fourThreadTarget = new Object();
            RewindReentrantLock lockA = new RewindReentrantLock();
            RewindReentrantLock lockB = new RewindReentrantLock();
            RewindReentrantLock lockC = new RewindReentrantLock();
            RewindReentrantLock lockD = new RewindReentrantLock();

            RewindThread r1 = new RewindThread(() -> {
                lockA.lock();
                try {
                    RewindHooks.onFieldAccess(fourThreadTarget, "pkg/Race4", "val", false, false, "Race4.java", 30);
                } finally {
                    lockA.unlock();
                }
            });
            RewindThread r2 = new RewindThread(() -> {
                lockB.lock();
                try {
                    RewindHooks.onFieldAccess(fourThreadTarget, "pkg/Race4", "val", false, false, "Race4.java", 31);
                } finally {
                    lockB.unlock();
                }
            });
            RewindThread r3 = new RewindThread(() -> {
                lockC.lock();
                try {
                    RewindHooks.onFieldAccess(fourThreadTarget, "pkg/Race4", "val", false, false, "Race4.java", 32);
                } finally {
                    lockC.unlock();
                }
            });
            RewindThread w4 = new RewindThread(() -> {
                lockD.lock();
                try {
                    RewindHooks.onFieldAccess(fourThreadTarget, "pkg/Race4", "val", true, false, "Race4.java", 33);
                } finally {
                    lockD.unlock();
                }
            });
            r1.start();
            r2.start();
            r3.start();
            w4.start();
            RewindHooks.threadJoin(r1, "Race4.java", 34);
            RewindHooks.threadJoin(r2, "Race4.java", 35);
            RewindHooks.threadJoin(r3, "Race4.java", 36);
            RewindHooks.threadJoin(w4, "Race4.java", 37);

            // 3-thread lockless write/read/write
            Object threeThreadTarget = new Object();
            RewindThread x1 = new RewindThread(() ->
                    RewindHooks.onFieldAccess(threeThreadTarget, "pkg/Race3", "val", true, false, "Race3.java", 40));
            RewindThread x2 = new RewindThread(() ->
                    RewindHooks.onFieldAccess(threeThreadTarget, "pkg/Race3", "val", false, false, "Race3.java", 41));
            RewindThread x3 = new RewindThread(() ->
                    RewindHooks.onFieldAccess(threeThreadTarget, "pkg/Race3", "val", true, false, "Race3.java", 42));
            x1.start();
            x2.start();
            x3.start();
            RewindHooks.threadJoin(x1, "Race3.java", 43);
            RewindHooks.threadJoin(x2, "Race3.java", 44);
            RewindHooks.threadJoin(x3, "Race3.java", 45);
        };

        RewindScheduler.SessionConfig cfg1 = newConfig(dir.resolve("race-run1"), 23L);
        cfg1.detectRaces = true;
        SessionOutcome out1 = runSession(cfg1, racyBody);
        assertEquals("pass", out1.result.status);

        List<EventLog.CanonicalEvent> races1 = eventsWithOp(cfg1.runDir, "diag.data_race");
        assertEquals(3, races1.size());
        assertEquals(1L, races1.stream().filter(e -> "pkg.Race2#val".equals(e.res)).count());
        assertEquals(1L, races1.stream().filter(e -> "pkg.Race4#val".equals(e.res)).count());
        assertEquals(1L, races1.stream().filter(e -> "pkg.Race3#val".equals(e.res)).count());

        // Same seed RUN reproduces exact same eventHash and race count
        RewindScheduler.SessionConfig cfg2 = newConfig(dir.resolve("race-run2"), 23L);
        cfg2.detectRaces = true;
        SessionOutcome out2 = runSession(cfg2, racyBody);
        assertEquals("pass", out2.result.status);
        assertEquals(out1.result.eventHash, out2.result.eventHash);
        assertEquals(3, eventsWithOp(cfg2.runDir, "diag.data_race").size());

        // REPLAY reproduces exact same eventHash and race count
        RewindScheduler.SessionConfig replayCfg = newConfig(dir.resolve("race-replay"), 23L);
        replayCfg.detectRaces = true;
        replayCfg.mode = RewindScheduler.Mode.REPLAY;
        replayCfg.parentSchedulePath = cfg1.runDir.resolve("schedule.bin");
        SessionOutcome replayOut = runSession(replayCfg, racyBody);
        assertEquals("pass", replayOut.result.status);
        assertEquals(out1.result.eventHash, replayOut.result.eventHash);
        assertEquals(3, eventsWithOp(replayCfg.runDir, "diag.data_race").size());
    }

    // ---- 4. Single-Threaded Fast-Path & [firstConcurrentStep, lastConcurrentStep] Calibration ----

    @Test
    void singleThreadedFastPathAndConcurrentWindowCalibration(@TempDir Path dir) throws Exception {
        SessionBody singleThreadBody = sched -> {
            assertEquals(1, sched.liveThreadCount);
            for (int i = 0; i < 10_000; i++) {
                RewindHooks.onStep("Single", "Single.java", 10, "line");
                RewindHooks.onFieldAccess("Single", "x", true, "Single.java", 11);
            }
            Object mon = new Object();
            RewindHooks.monitorEnter(mon, "Single.java", 12);
            RewindHooks.monitorExit(mon, "Single.java", 13);
        };

        RewindScheduler.SessionConfig st1 = newConfig(dir.resolve("st-1"), 11L);
        RewindScheduler.SessionConfig st2 = newConfig(dir.resolve("st-2"), 11L);
        SessionOutcome stOut1 = runSession(st1, singleThreadBody);
        SessionOutcome stOut2 = runSession(st2, singleThreadBody);
        assertEquals("pass", stOut1.result.status);
        assertNull(stOut1.result.firstConcurrentStep);
        assertNull(stOut1.result.lastConcurrentStep);
        assertEquals(stOut1.result.eventHash, stOut2.result.eventHash);
        String stJson = RewindScheduler.formatWorkerResultJson(stOut1.result);
        assertFalse(stJson.contains("firstConcurrentStep"));
        assertFalse(stJson.contains("lastConcurrentStep"));

        // Multi-threaded workload preceded by single-threaded monitor preamble
        SessionBody multiBody = sched -> {
            Object preambleMon = new Object();
            for (int i = 0; i < 80; i++) {
                RewindHooks.monitorEnter(preambleMon, "Calib.java", 10);
                RewindHooks.monitorExit(preambleMon, "Calib.java", 11);
            }
            RewindReentrantLock lock = new RewindReentrantLock();
            int[] shared = {0};
            RewindThread t1 = new RewindThread(() -> {
                for (int i = 0; i < 6; i++) {
                    lock.lock();
                    try {
                        RewindHooks.onStep("Calib", "Calib.java", 20, "line");
                        shared[0]++;
                    } finally {
                        lock.unlock();
                    }
                }
            });
            RewindThread t2 = new RewindThread(() -> {
                for (int i = 0; i < 6; i++) {
                    lock.lock();
                    try {
                        RewindHooks.onStep("Calib", "Calib.java", 30, "line");
                        shared[0]++;
                    } finally {
                        lock.unlock();
                    }
                }
            });
            t1.start();
            t2.start();
            RewindHooks.threadJoin(t1, "Calib.java", 40);
            RewindHooks.threadJoin(t2, "Calib.java", 41);
            assertEquals(12, shared[0]);
        };

        RewindScheduler.SessionConfig mtCfg = newConfig(dir.resolve("mt-calib-base"), 11L);
        SessionOutcome mtOut = runSession(mtCfg, multiBody);
        assertEquals("pass", mtOut.result.status);
        assertNotNull(mtOut.result.firstConcurrentStep);
        assertNotNull(mtOut.result.lastConcurrentStep);
        assertTrue(mtOut.result.firstConcurrentStep >= 160L);
        assertTrue(mtOut.result.firstConcurrentStep <= mtOut.result.lastConcurrentStep);

        String mtJson = RewindScheduler.formatWorkerResultJson(mtOut.result);
        assertTrue(mtJson.contains("\"firstConcurrentStep\":" + mtOut.result.firstConcurrentStep));
        assertTrue(mtJson.contains("\"lastConcurrentStep\":" + mtOut.result.lastConcurrentStep));

        // Calibrated PCT with [firstConcurrentStep, lastConcurrentStep] keeps (seed, config) -> eventHash 100% deterministic
        RewindScheduler.SessionConfig calCfg1 = newConfig(dir.resolve("mt-cal-1"), 11L);
        calCfg1.firstConcurrentStep = mtOut.result.firstConcurrentStep;
        calCfg1.lastConcurrentStep = mtOut.result.lastConcurrentStep;
        RewindScheduler.SessionConfig calCfg2 = newConfig(dir.resolve("mt-cal-2"), 11L);
        calCfg2.firstConcurrentStep = mtOut.result.firstConcurrentStep;
        calCfg2.lastConcurrentStep = mtOut.result.lastConcurrentStep;

        SessionOutcome calOut1 = runSession(calCfg1, multiBody);
        SessionOutcome calOut2 = runSession(calCfg2, multiBody);
        assertEquals("pass", calOut1.result.status);
        assertEquals(calOut1.result.eventHash, calOut2.result.eventHash);
        assertEquals(calOut1.result.firstConcurrentStep, calOut2.result.firstConcurrentStep);
        assertEquals(calOut1.result.lastConcurrentStep, calOut2.result.lastConcurrentStep);

        // Verify hadExternalIo & hadUnmanaged in both SessionResult and formatWorkerResultJson
        RewindScheduler.SessionConfig extCfg = newConfig(dir.resolve("ext-io-flag"), 11L);
        extCfg.detectExternalIo = true;
        SessionOutcome extOut = runSession(extCfg, sched ->
                sched.onNetworkIo("socket.connect", "Calib.java:50", "example.com:443"));
        assertEquals("pass", extOut.result.status);
        assertTrue(extOut.result.hadExternalIo);
        assertTrue(RewindScheduler.formatWorkerResultJson(extOut.result).contains("\"hadExternalIo\":true"));

        RewindScheduler.SessionResult syntheticFlags = new RewindScheduler.SessionResult();
        syntheticFlags.firstConcurrentStep = 10L;
        syntheticFlags.lastConcurrentStep = 25L;
        syntheticFlags.hadUnmanaged = true;
        syntheticFlags.hadExternalIo = true;
        String flagsJson = RewindScheduler.formatWorkerResultJson(syntheticFlags);
        assertTrue(flagsJson.contains("\"firstConcurrentStep\":10"));
        assertTrue(flagsJson.contains("\"lastConcurrentStep\":25"));
        assertTrue(flagsJson.contains("\"hadUnmanaged\":true"));
        assertTrue(flagsJson.contains("\"hadExternalIo\":true"));
    }

    // ---- 5. RewindCleaner: no GC-timing-driven work inside a session (A2:MR-01, A2:MR-02, A1:MR-03) ----

    private static void registerUnreachable(Cleaner cleaner, Runnable action) {
        Object ephemeral = new Object();
        RewindCleaner.register(cleaner, ephemeral, action);
        Reference.reachabilityFence(ephemeral);
    }

    /** Real collector activity invisible to every rewind hook: garbage plus a reflective System.gc(). */
    private static void forceRealGc() throws Exception {
        java.lang.reflect.Method gc = System.class.getMethod("gc");
        for (int i = 0; i < 3; i++) {
            byte[][] garbage = new byte[64][];
            for (int j = 0; j < garbage.length; j++) {
                garbage[j] = new byte[16 * 1024];
            }
            assertEquals(64, garbage.length);
            gc.invoke(null);
        }
    }

    private static List<String> eventSignature(Path runDir) throws IOException {
        List<String> out = new ArrayList<>();
        for (EventLog.CanonicalEvent ev : EventLog.readAll(runDir.resolve("events.jsonl"))) {
            out.add(ev.step + "|" + ev.t + "|" + ev.tid + "|" + ev.kind + "|" + ev.op + "|" + ev.loc
                    + "|" + ev.res + "|" + ev.detail);
        }
        return out;
    }

    private static long countDetail(Path runDir, String detail) throws IOException {
        return EventLog.readAll(runDir.resolve("events.jsonl")).stream()
                .filter(ev -> detail.equals(ev.detail))
                .count();
    }

    private static RewindScheduler.SessionConfig cleanerConfig(Path runDir, long seed) {
        RewindScheduler.SessionConfig cfg = newConfig(runDir, seed);
        cfg.unmanagedBlockMs = 0L;
        cfg.stepCostNs = 1_000L; // disables the single-thread fast path so every hook emits an event
        return cfg;
    }

    private static void awaitLateCleanerIdle() throws Exception {
        for (int i = 0; i < 200 && !RewindCleaner.lateActionsIdle(); i++) {
            Thread.onSpinWait();
            Thread.yield();
        }
    }

    /** (a) Real GC activity mid-session changes neither the events nor eventHash; no action runs in-session. */
    @Test
    void rewindCleanerRealGcActivityDoesNotChangeSessionExecution(@TempDir Path dir) throws Exception {
        String[] hashes = new String[2];
        List<List<String>> sigs = new ArrayList<>();
        for (int variant = 0; variant < 2; variant++) {
            boolean gcActivity = variant == 1;
            AtomicInteger ran = new AtomicInteger();
            AtomicInteger ranInSession = new AtomicInteger(-1);
            Path runDir = dir.resolve(gcActivity ? "with-gc" : "no-gc");
            SessionOutcome out = runSession(cleanerConfig(runDir, 91L), sched -> {
                Cleaner cleaner = RewindCleaner.create();
                for (int k = 0; k < 4; k++) {
                    registerUnreachable(cleaner, () -> {
                        ran.incrementAndGet();
                        RewindHooks.onObservationPoint("cleanup.gc", "CleanerBody.java", 1);
                    });
                }
                for (int i = 0; i < 120; i++) {
                    sched.checkStep("CleanerBody.java:" + (10 + (i % 5)), "line");
                    if (gcActivity && i % 20 == 0) {
                        forceRealGc();
                    }
                }
                ranInSession.set(ran.get());
            });
            assertNull(out.error, String.valueOf(out.error));
            assertEquals("pass", out.result.status);
            assertEquals(0, ranInSession.get(), "no cleanup action may run in-session without an explicit request");
            assertEquals(0L, countDetail(runDir, "cleanup.gc"));
            hashes[variant] = out.result.eventHash;
            sigs.add(eventSignature(runDir));
        }
        assertEquals(sigs.get(0), sigs.get(1));
        assertEquals(hashes[0], hashes[1]);
        awaitLateCleanerIdle();
    }

    /** (b) Explicit clean() runs exactly once, in-session on the calling thread; the real cleaner never reruns it. */
    @Test
    void rewindCleanerExplicitCleanRunsOnceInSessionAndNeverAgain(@TempDir Path dir) throws Exception {
        AtomicInteger runs = new AtomicInteger();
        String[] hashes = new String[2];
        for (int rep = 0; rep < 2; rep++) {
            Path runDir = dir.resolve("explicit-" + rep);
            Thread sessionThread = Thread.currentThread();
            AtomicReference<Thread> ranOn = new AtomicReference<>();
            AtomicInteger runsInBody = new AtomicInteger(-1);
            AtomicInteger polledAfterGc = new AtomicInteger(-1);
            SessionOutcome out = runSession(cleanerConfig(runDir, 92L), sched -> {
                Cleaner cleaner = RewindCleaner.create();
                Object kept = new Object();
                Cleaner.Cleanable cleanable = RewindCleaner.register(cleaner, kept, () -> {
                    runs.incrementAndGet();
                    ranOn.set(Thread.currentThread());
                    RewindHooks.onObservationPoint("cleanup.explicit", "CleanerBody.java", 3);
                });
                sched.checkStep("CleanerBody.java:30", "line");
                int before = runs.get();
                cleanable.clean();
                cleanable.clean();
                runsInBody.set(runs.get() - before);
                Reference.reachabilityFence(kept);
                forceRealGc();
                polledAfterGc.set(RewindCleaner.pollAfterCollection());
                sched.checkStep("CleanerBody.java:31", "line");
            });
            assertNull(out.error, String.valueOf(out.error));
            assertEquals("pass", out.result.status);
            assertEquals(1, runsInBody.get());
            assertEquals(0, polledAfterGc.get());
            assertSame(sessionThread, ranOn.get());
            assertEquals(1L, countDetail(runDir, "cleanup.explicit"));
            hashes[rep] = out.result.eventHash;
        }
        assertEquals(hashes[0], hashes[1]);
        forceRealGc();
        awaitLateCleanerIdle();
        assertEquals(2, runs.get(), "the real cleaner must never run an explicitly cleaned action again");
    }

    /** (c) A cleanable left pending at session end runs later on a bypassed thread and is invisible to the next session. */
    @Test
    void rewindCleanerLateActionNeverEntersLaterSession(@TempDir Path dir) throws Exception {
        CountDownLatch session2Started = new CountDownLatch(1);
        CountDownLatch lateRan = new CountDownLatch(1);
        AtomicReference<String> lateThread = new AtomicReference<>();
        AtomicInteger lateRuns = new AtomicInteger();
        SessionOutcome s1 = runSession(cleanerConfig(dir.resolve("s1"), 93L), sched -> {
            Cleaner cleaner = RewindCleaner.create();
            registerUnreachable(cleaner, () -> {
                try {
                    session2Started.await(10, TimeUnit.SECONDS);
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                }
                lateRuns.incrementAndGet();
                lateThread.set(Thread.currentThread().getName());
                RewindHooks.onObservationPoint("cleanup.late", "LateBody.java", 1);
                RewindHooks.onStep("LateBody", "LateBody.java", 2, "line");
                lateRan.countDown();
            });
            sched.checkStep("CleanerBody.java:40", "line");
        });
        assertNull(s1.error, String.valueOf(s1.error));
        assertEquals("pass", s1.result.status);
        assertEquals(0, lateRuns.get(), "the pending action must not run inside its own session");

        boolean[] waitForLate = {true, false};
        String[] hashes = new String[2];
        for (int variant = 0; variant < 2; variant++) {
            boolean withLate = waitForLate[variant];
            Path runDir = dir.resolve(withLate ? "s2" : "s2-control");
            SessionOutcome s2 = runSession(cleanerConfig(runDir, 94L), sched -> {
                sched.checkStep("Session2.java:1", "line");
                if (withLate) {
                    session2Started.countDown();
                    // The referent's collection is real GC work; bounded wait for the cleaner to hand it over.
                    for (int attempt = 0; attempt < 100 && !lateRan.await(50, TimeUnit.MILLISECONDS); attempt++) {
                        forceRealGc();
                    }
                    assertEquals(0L, lateRan.getCount(), "late cleaner action never ran");
                }
                for (int i = 0; i < 20; i++) {
                    sched.checkStep("Session2.java:" + (2 + (i % 4)), "line");
                }
            });
            assertNull(s2.error, String.valueOf(s2.error));
            assertEquals("pass", s2.result.status);
            assertEquals(0, s2.result.unmanagedThreadsObserved);
            assertEquals(0L, countDetail(runDir, "cleanup.late"));
            hashes[variant] = s2.result.eventHash;
        }
        assertEquals(1, lateRuns.get());
        assertEquals("rewind-cleaner-late", lateThread.get());
        assertEquals(hashes[1], hashes[0], "a previous session's cleaner must not change the next session's log");
        awaitLateCleanerIdle();
    }

    private static SessionBody gcChaosCleanerBody(boolean extraGc, List<String> order, AtomicReference<Thread> ranOn) {
        return sched -> {
            Cleaner cleaner = RewindCleaner.create();
            int[] iter = new int[1];
            for (int k = 0; k < 3; k++) {
                String label = "c" + k;
                registerUnreachable(cleaner, () -> {
                    order.add(label + "@" + iter[0]);
                    ranOn.set(Thread.currentThread());
                    RewindHooks.onObservationPoint("cleanup." + label, "CleanerBody.java", 2);
                });
            }
            for (iter[0] = 0; iter[0] < 400; iter[0]++) {
                sched.checkStep("CleanerBody.java:" + (20 + (iter[0] % 3)), "line");
                if (extraGc && iter[0] % 10 == 0) {
                    forceRealGc();
                }
            }
        };
    }

    /**
     * (d) The only in-session polling point is right after the scheduler's seeded gc-chaos System.gc():
     * cleared referents run there, in registration order, on the managed thread, at the same step for
     * the same seed regardless of other real GC activity (the old step-boundary poll ran them whenever
     * the Reference Handler happened to have enqueued them).
     */
    @Test
    void rewindCleanerRunsAtGcChaosCollectionPointDeterministically(@TempDir Path dir) throws Exception {
        boolean[] extraGcVariants = {false, false, true};
        String[] hashes = new String[3];
        List<List<String>> orders = new ArrayList<>();
        List<List<String>> sigs = new ArrayList<>();
        for (int v = 0; v < 3; v++) {
            Path runDir = dir.resolve("chaos-" + v);
            RewindScheduler.SessionConfig cfg = cleanerConfig(runDir, 95L);
            cfg.gcChaos = true;
            List<String> order = Collections.synchronizedList(new ArrayList<>());
            AtomicReference<Thread> ranOn = new AtomicReference<>();
            SessionOutcome out = runSession(cfg, gcChaosCleanerBody(extraGcVariants[v], order, ranOn));
            assertNull(out.error, String.valueOf(out.error));
            assertEquals("pass", out.result.status);
            assertFalse(eventsWithOp(runDir, "gc.collect").isEmpty(), "seed must trigger a gc-chaos collection");
            assertEquals(3, order.size(), "cleared referents run at the gc-chaos point: " + order);
            String at = order.get(0).substring(order.get(0).indexOf('@'));
            assertEquals(List.of("c0" + at, "c1" + at, "c2" + at), order, "registration order, one point");
            assertSame(Thread.currentThread(), ranOn.get());
            assertEquals(1L, countDetail(runDir, "cleanup.c0"));
            hashes[v] = out.result.eventHash;
            orders.add(new ArrayList<>(order));
            sigs.add(eventSignature(runDir));
        }
        assertEquals(orders.get(0), orders.get(1));
        assertEquals(orders.get(0), orders.get(2));
        assertEquals(sigs.get(0), sigs.get(1));
        assertEquals(sigs.get(0), sigs.get(2));
        assertEquals(hashes[0], hashes[1]);
        assertEquals(hashes[0], hashes[2]);
        awaitLateCleanerIdle();
    }

    // ---- 6. RewindCompletableFuture Sibling Ordering & anyOf/allOf ----

    @Test
    void completableFutureSiblingOrderingExploresMultipleAndReplaysIdentically(@TempDir Path dir) throws Exception {
        Set<List<String>> observedOrders = new HashSet<>();
        List<String> seed7Order = null;
        String seed7Hash = null;
        Path seed7Dir = dir.resolve("cf-seed-7");

        java.util.function.Function<List<String>, SessionBody> makeBody = order -> sched -> {
            RewindCompletableFuture<String> root = new RewindCompletableFuture<>();
            var s1 = root.thenRun(() -> order.add("run1"));
            var s2 = root.thenApply(v -> {
                order.add("apply2");
                return v + "!";
            });
            var s3 = root.whenComplete((v, ex) -> order.add("when3"));
            var s4 = root.thenRun(() -> order.add("run4"));

            assertTrue(root.complete("ok"));
            RewindCompletableFuture.allOfDeterministic(s1, s2, s3, s4).get();
            assertEquals("ok!", s2.get());
        };

        for (long seed = 1L; seed <= 20L; seed++) {
            Path runDir = dir.resolve("cf-seed-" + seed);
            RewindScheduler.SessionConfig cfg = newConfig(runDir, seed);
            List<String> order = new ArrayList<>();
            SessionOutcome out = runSession(cfg, makeBody.apply(order));
            assertEquals("pass", out.result.status);
            assertEquals(4, order.size());
            assertTrue(order.contains("run1"));
            assertTrue(order.contains("apply2"));
            assertTrue(order.contains("when3"));
            assertTrue(order.contains("run4"));
            observedOrders.add(new ArrayList<>(order));
            if (seed == 7L) {
                seed7Order = new ArrayList<>(order);
                seed7Hash = out.result.eventHash;
            }
        }

        assertTrue(observedOrders.size() > 1, "Expected multiple sibling orders across 20 seeds");
        assertNotNull(seed7Order);

        // Fixed seed RUN + REPLAY must reproduce identical sibling order and eventHash
        List<String> replayOrder = new ArrayList<>();
        RewindScheduler.SessionConfig replayCfg = newConfig(dir.resolve("cf-replay-7"), 7L);
        replayCfg.mode = RewindScheduler.Mode.REPLAY;
        replayCfg.parentSchedulePath = seed7Dir.resolve("schedule.bin");
        SessionOutcome replayOut = runSession(replayCfg, makeBody.apply(replayOrder));
        assertEquals("pass", replayOut.result.status);
        assertEquals(seed7Order, replayOrder);
        assertEquals(seed7Hash, replayOut.result.eventHash);
    }

    @Test
    void completableFutureAnyOfAndAllOfDeterministicSelection(@TempDir Path dir) throws Exception {
        Set<Object> winners = new HashSet<>();
        Object seed5Winner = null;
        String seed5Hash = null;

        java.util.function.Function<AtomicReference<Object>, SessionBody> makeAnyOfBody = picked -> sched -> {
            RewindCompletableFuture<String> fA = new RewindCompletableFuture<>();
            RewindCompletableFuture<String> fB = new RewindCompletableFuture<>();
            RewindCompletableFuture<String> fC = new RewindCompletableFuture<>();
            fA.complete("A");
            fB.complete("B");
            fC.complete("C");
            Object win = RewindCompletableFuture.anyOfDeterministic(fA, fB, fC).get();
            picked.set(win);
        };

        for (long seed = 1L; seed <= 20L; seed++) {
            RewindScheduler.SessionConfig cfg = newConfig(dir.resolve("anyof-" + seed), seed);
            AtomicReference<Object> picked = new AtomicReference<>();
            SessionOutcome out = runSession(cfg, makeAnyOfBody.apply(picked));
            assertEquals("pass", out.result.status);
            winners.add(picked.get());
            if (seed == 5L) {
                seed5Winner = picked.get();
                seed5Hash = out.result.eventHash;
            }
        }
        assertTrue(winners.size() > 1, "anyOfDeterministic must explore >1 completed future across seeds");

        // Fixed seed 5 repeats identically
        RewindScheduler.SessionConfig repeatCfg = newConfig(dir.resolve("anyof-repeat-5"), 5L);
        AtomicReference<Object> repeatPicked = new AtomicReference<>();
        SessionOutcome repeatOut = runSession(repeatCfg, makeAnyOfBody.apply(repeatPicked));
        assertEquals("pass", repeatOut.result.status);
        assertEquals(seed5Winner, repeatPicked.get());
        assertEquals(seed5Hash, repeatOut.result.eventHash);

        // Concurrent incomplete anyOfDeterministic + allOfDeterministic across RewindThreads
        RewindScheduler.SessionConfig asyncCfg = newConfig(dir.resolve("anyof-allof-async"), 12L);
        SessionOutcome asyncOut = runSession(asyncCfg, sched -> {
            RewindCompletableFuture<String> first = new RewindCompletableFuture<>();
            RewindCompletableFuture<String> second = new RewindCompletableFuture<>();
            var any = RewindCompletableFuture.anyOfDeterministic(first, second);
            var all = RewindCompletableFuture.allOfDeterministic(first, second);

            RewindThread t1 = new RewindThread(() -> first.complete("one"));
            RewindThread t2 = new RewindThread(() -> second.complete("two"));
            t1.start();
            t2.start();

            Object anyVal = any.get();
            assertTrue("one".equals(anyVal) || "two".equals(anyVal));
            all.get();
            assertEquals("one", first.get());
            assertEquals("two", second.get());
            RewindHooks.threadJoin(t1, "AnyAll.java", 10);
            RewindHooks.threadJoin(t2, "AnyAll.java", 11);
        });
        assertEquals("pass", asyncOut.result.status);
    }

    // ---- 7. RewindManifestRecorder & TempPathTracker ----

    @Test
    void manifestWrittenAfterEventLogClosePreservesEventHash(@TempDir Path dir) throws Exception {
        Path extraFile = dir.resolve("sample-input.txt");
        Files.writeString(extraFile, "manifest-parity", StandardCharsets.UTF_8);

        SessionBody body = sched -> {
            RewindHooks.nanoTime();
            RewindHooks.getenv("PATH");
            RewindHooks.getProperty("java.version");
            RewindHooks.nextUserSeed();
            sched.recordFileReadForManifest(extraFile, "Parity.java:10");
        };

        Path withManifestDir = dir.resolve("with-manifest");
        RewindScheduler.SessionConfig withCfg = newConfig(withManifestDir, 77L);
        withCfg.recordManifest = true;
        SessionOutcome withOut = runSession(withCfg, body);
        assertEquals("pass", withOut.result.status);
        assertTrue(Files.isRegularFile(withManifestDir.resolve("manifest.json")));

        Path withoutManifestDir = dir.resolve("without-manifest");
        RewindScheduler.SessionConfig withoutCfg = newConfig(withoutManifestDir, 77L);
        withoutCfg.recordManifest = false;
        SessionOutcome withoutOut = runSession(withoutCfg, body);
        assertEquals("pass", withoutOut.result.status);
        assertFalse(Files.exists(withoutManifestDir.resolve("manifest.json")));

        assertEquals(withoutOut.result.eventHash, withOut.result.eventHash);
    }

    @Test
    void manifestCapturesAllRequiredFieldsAndUndeclaredInputs(@TempDir Path dir) throws Exception {
        String prevDeclared = System.getProperty("rewind.declaredTestInputs");
        Path buildRoot = (Files.isDirectory(Path.of("build"))
                ? Path.of("build")
                : Files.isWritable(Path.of(".").toAbsolutePath().normalize()) ? Path.of(".") : dir)
                .toAbsolutePath().normalize();
        Path nonTempRoot = Files.createTempDirectory(buildRoot, "rewind-manifest-inputs-");
        try {
            Path declaredFile = nonTempRoot.resolve("declared.txt");
            Path undeclaredFile = nonTempRoot.resolve("undeclared.txt");
            Path writtenArtifact = nonTempRoot.resolve("artifact.out");
            byte[] declaredBytes = "declared-content".getBytes(StandardCharsets.UTF_8);
            byte[] undeclaredBytes = "undeclared-secret-input".getBytes(StandardCharsets.UTF_8);
            Files.write(declaredFile, declaredBytes);
            Files.write(undeclaredFile, undeclaredBytes);

            Path declaredInputsSpec = dir.resolve("declared-inputs.txt");
            Files.writeString(declaredInputsSpec, declaredFile.toString() + "\n", StandardCharsets.UTF_8);
            System.setProperty("rewind.declaredTestInputs", declaredInputsSpec.toString());
            RewindStaticMutationTracker.registerUserClass("java/lang/String", null, false);

            Path runDir = dir.resolve("manifest-full");
            RewindScheduler.SessionConfig cfg = newConfig(runDir, 88L);
            cfg.runId = "manifest-v1-run";
            cfg.projectRoot = nonTempRoot;
            cfg.recordManifest = true;
            cfg.seedEntropy = true;

            SessionOutcome out = runSession(cfg, sched -> {
                sched.recordFileReadForManifest(declaredFile, "ManifestTest.java:10");
                sched.recordFileReadForManifest(undeclaredFile, "ManifestTest.java:11");
                RewindHooks.getenv("PATH");
                RewindHooks.getProperty("java.version");
                RewindHooks.nanoTime();
                RewindHooks.currentTimeMillis();
                RewindHooks.instantNow();
                RewindHooks.secureRandomNextInt(new SecureRandom());

                try (ServerSocket ss = new ServerSocket()) {
                    RewindHooks.serverSocketBind(
                            ss,
                            new InetSocketAddress(InetAddress.getLoopbackAddress(), 0),
                            "ManifestTest.java",
                            20);
                }
                sched.onSocketConnectAudit(
                        InetSocketAddress.createUnresolved("example.com", 443),
                        "ManifestTest.java:21");

                Process proc = RewindHooks.processBuilderStart(
                        new ProcessBuilder("/bin/echo", "manifest-proc"), "ManifestTest.java", 30);
                assertTrue(proc.waitFor(5, TimeUnit.SECONDS));

                Files.writeString(writtenArtifact, "artifact-data", StandardCharsets.UTF_8);
                sched.recordFileWriteForManifest(writtenArtifact, "fs.write", "ManifestTest.java:40");
            });

            assertEquals("pass", out.result.status);
            Path manifestPath = runDir.resolve("manifest.json");
            assertTrue(Files.isRegularFile(manifestPath));
            String json = Files.readString(manifestPath, StandardCharsets.UTF_8);

            assertTrue(json.contains("\"schemaVersion\": \"rewind-manifest/v1\""));
            assertTrue(json.contains("\"runId\": \"manifest-v1-run\""));
            assertTrue(json.contains("\"path\": \"declared.txt\", \"sha256\": \""
                    + sha256Hex(declaredBytes) + "\", \"size\": " + declaredBytes.length));
            assertTrue(json.contains("\"path\": \"undeclared.txt\", \"sha256\": \""
                    + sha256Hex(undeclaredBytes) + "\", \"size\": " + undeclaredBytes.length));
            assertTrue(json.contains("\"envRead\": {"));
            assertTrue(json.contains("\"PATH\": "));
            assertTrue(json.contains("\"sysPropsRead\": {"));
            assertTrue(json.contains("\"java.version\": "));
            assertTrue(json.contains("\"System.nanoTime\""));
            assertTrue(json.contains("\"System.currentTimeMillis\""));
            assertTrue(json.contains("\"Instant.now\""));
            assertTrue(json.contains("\"count\": 3"));
            assertTrue(json.contains("\"entropyReads\": 1"));
            assertTrue(json.contains("\"loopbackOwnedByTree\": true"));
            assertTrue(json.contains("\"loopbackOwnedByTree\": false"));
            assertTrue(json.contains("\"/bin/echo\""));
            assertTrue(json.contains("\"exitCode\": 0"));
            assertTrue(json.contains("\"java.lang.String\""));
            assertTrue(json.contains("\"artifactWriters\": ["));
            assertTrue(json.contains("\"path\": \"artifact.out\""));
            assertFalse(json.contains("\"stack\": []"), "artifactWriters stack attribution must be non-empty");
            assertTrue(json.contains("\"undeclaredInputs\": [\"undeclared.txt\"]"),
                    "Missing expected undeclaredInputs in manifest:\n" + json);

            List<EventLog.CanonicalEvent> undeclaredEvents = eventsWithOp(runDir, "diag.undeclared_test_input");
            assertEquals(1, undeclaredEvents.size());
            assertTrue(undeclaredEvents.get(0).detail.contains("undeclared.txt"));
        } finally {
            RewindStaticMutationTracker.clearRegistry();
            restoreProperty("rewind.declaredTestInputs", prevDeclared);
            deleteRecursively(nonTempRoot);
        }
    }

    @Test
    void tempPathTrackerDetectsCollisionAcrossConsecutiveSessionsAndScopes(@TempDir Path dir) throws Exception {
        RewindManifestRecorder.PROCESS_TEMP_TRACKER.clear();
        Path fixedTemp = Files.createTempFile("rewind-fixed-collision-", ".tmp");
        try {
            // Run 1 writes to fixedTemp -> no collision
            Path r1Dir = dir.resolve("temp-run-1");
            RewindScheduler.SessionConfig cfg1 = newConfig(r1Dir, 1L);
            cfg1.runId = "temp-run-1";
            cfg1.recordManifest = true;
            SessionOutcome out1 = runSession(cfg1, sched -> {
                Files.writeString(fixedTemp, "run1", StandardCharsets.UTF_8);
                RewindHooks.auditFsWritePath(fixedTemp.toString());
            });
            assertEquals("pass", out1.result.status);
            String m1 = Files.readString(r1Dir.resolve("manifest.json"), StandardCharsets.UTF_8);
            assertFalse(m1.contains("\"tempCollisions\""));

            // Run 2 writes to the same fixedTemp -> PROCESS_TEMP_TRACKER detects collision in manifest.json
            Path r2Dir = dir.resolve("temp-run-2");
            RewindScheduler.SessionConfig cfg2 = newConfig(r2Dir, 2L);
            cfg2.runId = "temp-run-2";
            cfg2.recordManifest = true;
            SessionOutcome out2 = runSession(cfg2, sched -> {
                Files.writeString(fixedTemp, "run2", StandardCharsets.UTF_8);
                RewindHooks.auditFsWritePath(fixedTemp.toString());
            });
            assertEquals("pass", out2.result.status);
            String m2 = Files.readString(r2Dir.resolve("manifest.json"), StandardCharsets.UTF_8);
            assertTrue(m2.contains("\"tempCollisions\":"));
            assertTrue(m2.contains("Temp path collision on "));

            // Run 3: two distinct scopes in the same session emit diag.temp_collision in events.jsonl + manifest.json
            Path r3Dir = dir.resolve("temp-run-3");
            RewindScheduler.SessionConfig cfg3 = newConfig(r3Dir, 3L);
            cfg3.runId = "temp-run-3";
            cfg3.recordManifest = true;
            SessionOutcome out3 = runSession(cfg3, sched -> {
                sched.setCurrentTestId("scopeA");
                RewindHooks.auditFsWritePath(fixedTemp.toString());
                sched.setCurrentTestId("scopeB");
                RewindHooks.auditFsWritePath(fixedTemp.toString());
            });
            assertEquals("pass", out3.result.status);
            List<EventLog.CanonicalEvent> collisions = eventsWithOp(r3Dir, "diag.temp_collision");
            assertEquals(1, collisions.size());
            assertTrue(collisions.get(0).detail.contains("Temp path collision on "));
            String m3 = Files.readString(r3Dir.resolve("manifest.json"), StandardCharsets.UTF_8);
            assertTrue(m3.contains("\"tempCollisions\":"));
        } finally {
            RewindManifestRecorder.PROCESS_TEMP_TRACKER.clear();
            Files.deleteIfExists(fixedTemp);
        }
    }

    // ---- 8. Lock-Free Fast-Path Guards & sharedFieldsOnly Filtering ----

    private static void assertSingleThreadFastPathTimerAndIoGuards(RewindScheduler sched) {
        assertTrue(sched.canFastSkipSingleThreadStep());
        assertTrue(sched.canFastSkipSingleThreadFieldAccess());

        sched.adjustPendingVirtualTimers(1);
        assertFalse(sched.canFastSkipSingleThreadStep());
        assertFalse(sched.canFastSkipSingleThreadFieldAccess());
        sched.adjustPendingVirtualTimers(-1);
        assertTrue(sched.canFastSkipSingleThreadStep());
        assertTrue(sched.canFastSkipSingleThreadFieldAccess());

        sched.onHttpExchangeStarted();
        assertFalse(sched.canFastSkipSingleThreadStep());
        assertFalse(sched.canFastSkipSingleThreadFieldAccess());
        sched.onHttpExchangeFinished();
        assertTrue(sched.canFastSkipSingleThreadStep());
        assertTrue(sched.canFastSkipSingleThreadFieldAccess());

        sched.onAsyncHttpIoStarted();
        assertFalse(sched.canFastSkipSingleThreadStep());
        assertFalse(sched.canFastSkipSingleThreadFieldAccess());
        sched.onAsyncHttpIoFinished();
        assertTrue(sched.canFastSkipSingleThreadStep());
        assertTrue(sched.canFastSkipSingleThreadFieldAccess());
    }

    @Test
    void lockFreeFastPathGuardsTransitionsTimersExternalIoAndModes(@TempDir Path dir) throws Exception {
        final Object fieldBox = new Object();
        SessionBody modeWorkload = sched -> {
            assertEquals(1, sched.liveThreadCount);
            assertSingleThreadFastPathTimerAndIoGuards(sched);

            for (int i = 0; i < 20_000; i++) {
                sched.checkStep("FastPath.java:10", "line");
                sched.onFieldAccess(fieldBox, "pkg/FastPath", "local", true, false, "FastPath.java:11");
            }
            assertEquals(0L, sched.getStep());

            AtomicInteger done = new AtomicInteger(0);
            RewindThread t1 = new RewindThread(done::incrementAndGet);
            t1.start();
            RewindHooks.threadJoin(t1, "FastPath.java", 20);
            assertEquals(1, done.get());
        };

        // 1. Mode.RUN (debug=false)
        Path runDir = dir.resolve("fp-run");
        RewindScheduler.SessionConfig runCfg = newConfig(runDir, 42L);
        runCfg.maxSteps = 500L;
        runCfg.debug = false;
        SessionOutcome runOut = runSession(runCfg, modeWorkload);
        assertEquals("pass", runOut.result.status);
        assertTrue(runOut.result.steps > 0L && runOut.result.steps < 500L);

        // 2. Mode.RUN (debug=true)
        Path debugDir = dir.resolve("fp-debug");
        RewindScheduler.SessionConfig debugCfg = newConfig(debugDir, 42L);
        debugCfg.maxSteps = 500L;
        debugCfg.debug = true;
        SessionOutcome debugOut = runSession(debugCfg, modeWorkload);
        assertEquals("pass", debugOut.result.status);
        assertEquals(runOut.result.eventHash, debugOut.result.eventHash);
        assertEquals(runOut.result.steps, debugOut.result.steps);

        // 3. Mode.REPLAY
        Path replayDir = dir.resolve("fp-replay");
        RewindScheduler.SessionConfig replayCfg = newConfig(replayDir, 42L);
        replayCfg.maxSteps = 500L;
        replayCfg.mode = RewindScheduler.Mode.REPLAY;
        replayCfg.parentSchedulePath = runDir.resolve("schedule.bin");
        SessionOutcome replayOut = runSession(replayCfg, modeWorkload);
        assertEquals("pass", replayOut.result.status);
        assertEquals(runOut.result.eventHash, replayOut.result.eventHash);
        assertEquals(runOut.result.steps, replayOut.result.steps);

        // 4. Mode.FORK (forkFromStep=1, same seed)
        Path forkDir = dir.resolve("fp-fork");
        RewindScheduler.SessionConfig forkCfg = newConfig(forkDir, 42L);
        forkCfg.maxSteps = 500L;
        forkCfg.mode = RewindScheduler.Mode.FORK;
        forkCfg.forkFromStep = 1L;
        forkCfg.parentSchedulePath = runDir.resolve("schedule.bin");
        SessionOutcome forkOut = runSession(forkCfg, modeWorkload);
        assertEquals("pass", forkOut.result.status);
        assertEquals(runOut.result.eventHash, forkOut.result.eventHash);
        assertEquals(runOut.result.steps, forkOut.result.steps);

        // 5. detectRaces=true: field-access fast-skip stays true before 2nd thread spawns,
        //    then stays false even after 2nd thread exits & joins (nextThreadId > 1, liveThreadCount == 1).
        RewindScheduler.SessionConfig raceCfg = newConfig(dir.resolve("fp-race-transition"), 7L);
        raceCfg.detectRaces = true;
        SessionOutcome raceOut = runSession(raceCfg, sched -> {
            assertEquals(1, sched.liveThreadCount);
            assertFalse(sched.hasSpawnedMultipleThreads());
            assertTrue(sched.canFastSkipSingleThreadStep());
            assertTrue(sched.canFastSkipSingleThreadFieldAccess());
            assertSingleThreadFastPathTimerAndIoGuards(sched);

            RewindThread worker = new RewindThread(() ->
                    RewindHooks.onStep("FastPath", "FastPath.java", 30, "line"));
            worker.start();
            RewindHooks.threadJoin(worker, "FastPath.java", 31);

            assertEquals(1, sched.liveThreadCount);
            assertTrue(sched.hasSpawnedMultipleThreads());
            assertTrue(sched.canFastSkipSingleThreadStep());
            assertFalse(sched.canFastSkipSingleThreadFieldAccess());
        });
        assertEquals("pass", raceOut.result.status);
    }

    @Test
    void sharedFieldsOnlyReducesThreadLocalWarmupStepsWhileCatchingSharedDataRace(@TempDir Path dir) throws Exception {
        final Object localWarmA = new Object();
        final Object localWarmB = new Object();
        final Object sharedRaceObj = new Object();
        final int[] sharedCounter = {0};

        SessionBody warmupAndRaceBody = sched -> {
            RewindThread t1 = new RewindThread(() -> {
                for (int i = 0; i < 5_000; i++) {
                    RewindHooks.onFieldAccess(localWarmB, "LocalWarmB", "y", true, false, "LocalWarmB.java", 10);
                }
                RewindHooks.onFieldAccess(sharedRaceObj, "SharedRace", "counter", true, false, "SharedRace.java", 20);
                sharedCounter[0] = 1;
                RewindHooks.onFieldAccess(sharedRaceObj, "SharedRace", "counter", false, false, "SharedRace.java", 21);
                int tmp = sharedCounter[0];
                RewindHooks.onFieldAccess(sharedRaceObj, "SharedRace", "counter", true, false, "SharedRace.java", 22);
                sharedCounter[0] = tmp + 1;
            });
            t1.start();
            for (int i = 0; i < 5_000; i++) {
                RewindHooks.onFieldAccess(localWarmA, "LocalWarmA", "x", true, false, "LocalWarmA.java", 30);
            }
            RewindHooks.onFieldAccess(sharedRaceObj, "SharedRace", "counter", true, false, "SharedRace.java", 40);
            sharedCounter[0] = 10;
            RewindHooks.onFieldAccess(sharedRaceObj, "SharedRace", "counter", false, false, "SharedRace.java", 41);
            int mainTmp = sharedCounter[0];
            RewindHooks.onFieldAccess(sharedRaceObj, "SharedRace", "counter", true, false, "SharedRace.java", 42);
            sharedCounter[0] = mainTmp + 1;
            RewindHooks.threadJoin(t1, "SharedRace.java", 45);
        };

        // 1. Baseline with sharedFieldsOnly=false
        Path baselineDir = dir.resolve("sfo-baseline");
        RewindScheduler.SessionConfig baselineCfg = newConfig(baselineDir, 19L);
        baselineCfg.maxSteps = 100_000L;
        baselineCfg.sharedFieldsOnly = false;
        baselineCfg.detectRaces = true;
        SessionOutcome baselineOut = runSession(baselineCfg, warmupAndRaceBody);
        assertEquals("pass", baselineOut.result.status);
        long baselineSteps = baselineOut.result.steps;
        // Under F-SYNC-57, PCT does not force-demote progressing threads every 64 steps, so one
        // thread may finish its 5,000 writes and exit while the other still has writes remaining;
        // at least 5,000+ writes execute while both threads are live, and the >90% reduction check below still holds.
        assertTrue(baselineSteps >= 5_000L, "Expected >= 5_000 baseline steps, got " + baselineSteps);

        // 2. Filtered with sharedFieldsOnly=true & detectRaces=true
        Path filteredDir = dir.resolve("sfo-filtered");
        RewindScheduler.SessionConfig filteredCfg = newConfig(filteredDir, 19L);
        filteredCfg.maxSteps = 100_000L;
        filteredCfg.sharedFieldsOnly = true;
        filteredCfg.detectRaces = true;
        SessionOutcome filteredOut = runSession(filteredCfg, warmupAndRaceBody);
        assertEquals("pass", filteredOut.result.status);
        assertTrue(filteredOut.result.steps < baselineSteps / 10L,
                "Expected >90% step reduction: filtered=" + filteredOut.result.steps + ", baseline=" + baselineSteps);

        List<EventLog.CanonicalEvent> raceEvents = eventsWithOp(filteredDir, "diag.data_race");
        assertTrue(raceEvents.stream().anyMatch(ev -> ev.res != null && ev.res.contains("SharedRace#counter")),
                "Expected diag.data_race for SharedRace#counter, found: " + raceEvents);

        // 3. Torn-read assertion race with sharedFieldsOnly=true across seeds [0..31] + Mode.REPLAY
        SessionBody tornReadBody = sched -> {
            final int[] val = {0};
            final Object target = new Object();
            RewindThread t1 = new RewindThread(() -> {
                RewindHooks.onFieldAccess(target, "SharedRace", "counter", true, false, "TornShared.java", 10);
                val[0] = 1;
                RewindHooks.onStep("TornShared", "TornShared.java", 11, "line");
                RewindHooks.onFieldAccess(target, "SharedRace", "counter", true, false, "TornShared.java", 12);
                val[0] = 2;
            });
            t1.start();
            RewindHooks.onFieldAccess(target, "SharedRace", "counter", false, false, "TornShared.java", 20);
            int observed = val[0];
            if (observed == 1) {
                throw new AssertionError("Observed torn SharedRace#counter=1");
            }
            RewindHooks.threadJoin(t1, "TornShared.java", 25);
        };

        long failingSeed = -1L;
        Path failingDir = null;
        SessionOutcome failingOut = null;
        for (long seed = 0L; seed < 32L; seed++) {
            Path probeDir = dir.resolve("sfo-torn-" + seed);
            RewindScheduler.SessionConfig probeCfg = newConfig(probeDir, seed);
            probeCfg.strategy = RewindScheduler.Strategy.RANDOM;
            probeCfg.sharedFieldsOnly = true;
            probeCfg.detectRaces = true;
            SessionOutcome out = runSession(probeCfg, tornReadBody);
            if ("fail".equals(out.result.status)) {
                failingSeed = seed;
                failingDir = probeDir;
                failingOut = out;
                break;
            }
        }
        assertTrue(failingSeed >= 0L, "Expected torn-read race to fail within seeds [0..31] under sharedFieldsOnly=true");
        assertNotNull(failingOut);

        Path replayDir = dir.resolve("sfo-torn-replay");
        RewindScheduler.SessionConfig replayCfg = newConfig(replayDir, failingSeed);
        replayCfg.strategy = RewindScheduler.Strategy.RANDOM;
        replayCfg.sharedFieldsOnly = true;
        replayCfg.detectRaces = true;
        replayCfg.mode = RewindScheduler.Mode.REPLAY;
        replayCfg.parentSchedulePath = failingDir.resolve("schedule.bin");
        SessionOutcome replayOut = runSession(replayCfg, tornReadBody);
        assertEquals("fail", replayOut.result.status);
        assertEquals(failingOut.result.eventHash, replayOut.result.eventHash);
    }
}
