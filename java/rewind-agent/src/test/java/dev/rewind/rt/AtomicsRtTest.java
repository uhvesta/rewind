package dev.rewind.rt;

import dev.rewind.agent.RewindRunner;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.EventLog.EventKind;
import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import dev.rewind.rt.RewindScheduler.Strategy;
import dev.rewind.rt.ScheduleCodec.ScheduleData;
import dev.rewind.rt.ScheduleCodec.StepRecord;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.lang.reflect.Method;
import java.nio.file.Path;
import java.security.SecureRandom;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.UUID;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;

import static org.junit.jupiter.api.Assertions.*;

class AtomicsRtTest {

    @FunctionalInterface
    private interface SessionBody {
        void run(RewindScheduler sched) throws Exception;
    }

    private static SessionResult runSession(SessionConfig cfg, SessionBody body) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run(sched);
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static SessionConfig baseConfig(Path runDir, long seed) {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        return cfg;
    }

    private static SessionConfig replayConfig(Path runDir, SessionConfig origCfg, Path origRunDir) {
        SessionConfig replay = new SessionConfig();
        replay.runDir = runDir;
        replay.mode = Mode.REPLAY;
        replay.seed = origCfg.seed;
        replay.strategy = origCfg.strategy;
        replay.depth = origCfg.depth;
        replay.pctHorizon = origCfg.pctHorizon;
        replay.conflictSites = origCfg.conflictSites;
        replay.detectLockCycles = origCfg.detectLockCycles;
        replay.detectRaces = origCfg.detectRaces;
        replay.checkResourceLeaks = origCfg.checkResourceLeaks;
        replay.seedEntropy = origCfg.seedEntropy;
        replay.parentSchedulePath = origRunDir.resolve("schedule.bin");
        replay.parentEventsPath = origRunDir.resolve("events.jsonl");
        return replay;
    }

    private static List<CanonicalEvent> eventsWithOp(Path runDir, String op) throws Exception {
        List<CanonicalEvent> out = new ArrayList<>();
        for (CanonicalEvent ev : EventLog.readAll(runDir.resolve("events.jsonl"))) {
            if (op.equals(ev.op)) {
                out.add(ev);
            }
        }
        return out;
    }

    private static Map<String, String> saveProps(String... keys) {
        Map<String, String> prev = new HashMap<>();
        for (String k : keys) {
            prev.put(k, System.getProperty(k));
        }
        return prev;
    }

    private static void restoreProps(Map<String, String> prev) {
        for (Map.Entry<String, String> e : prev.entrySet()) {
            if (e.getValue() == null) {
                System.clearProperty(e.getKey());
            } else {
                System.setProperty(e.getKey(), e.getValue());
            }
        }
    }

    // ---- 1. Config parsing & defaults ----

    @Test
    void configDefaultsParsingAndSystemProperties() throws Exception {
        SessionConfig defaults = new SessionConfig();
        assertEquals(Strategy.PCT, defaults.strategy);
        assertFalse(defaults.detectLockCycles);
        assertFalse(defaults.detectRaces);
        assertFalse(defaults.checkResourceLeaks);
        assertFalse(defaults.seedEntropy);
        assertNull(defaults.pctHorizon);
        assertNull(defaults.conflictSites);

        assertEquals(Strategy.CONFLICT, Strategy.parse("conflict"));
        assertEquals(Strategy.CONFLICT, Strategy.parse("CONFLICT"));
        assertEquals(Strategy.CONFLICT, Strategy.parse("  ConFlIcT  "));
        assertEquals(Strategy.CONFLICT, RewindScheduler.parseStrategy("conflict"));
        assertEquals(Strategy.PCT, Strategy.parse("unknown"));
        assertEquals(Strategy.PCT, Strategy.parse(null));

        SessionConfig emptyBuild = RewindRunner.buildConfig(Map.of());
        assertEquals(Strategy.PCT, emptyBuild.strategy);
        assertFalse(emptyBuild.detectLockCycles);
        assertFalse(emptyBuild.detectRaces);
        assertFalse(emptyBuild.checkResourceLeaks);
        assertFalse(emptyBuild.seedEntropy);
        assertNull(emptyBuild.pctHorizon);
        assertNull(emptyBuild.conflictSites);

        String fullJson = "{"
                + "\"strategy\":\"CONFLICT\","
                + "\"detectLockCycles\":true,"
                + "\"detectRaces\":true,"
                + "\"checkResourceLeaks\":true,"
                + "\"seedEntropy\":true,"
                + "\"pctHorizon\":420,"
                + "\"conflictSites\":[\"Target.critical\",\"Other#field\"]"
                + "}";
        Map<String, Object> parsed = RewindRunner.parseFlatJsonObject(fullJson);
        SessionConfig jsonCfg = RewindRunner.buildConfig(parsed);
        assertEquals(Strategy.CONFLICT, jsonCfg.strategy);
        assertTrue(jsonCfg.detectLockCycles);
        assertTrue(jsonCfg.detectRaces);
        assertTrue(jsonCfg.checkResourceLeaks);
        assertTrue(jsonCfg.seedEntropy);
        assertEquals(420L, jsonCfg.pctHorizon);
        assertEquals(Set.of("Target.critical", "Other#field"), jsonCfg.conflictSites);

        Method buildEnv = RewindRunner.class.getDeclaredMethod("buildEnvConfig");
        buildEnv.setAccessible(true);
        SessionConfig envCfg = (SessionConfig) buildEnv.invoke(null);
        assertNotNull(envCfg);
        assertEquals(Strategy.PCT, envCfg.strategy);
        assertFalse(envCfg.detectLockCycles);
        assertFalse(envCfg.detectRaces);
        assertFalse(envCfg.checkResourceLeaks);
        assertFalse(envCfg.seedEntropy);
        assertNull(envCfg.pctHorizon);
        assertNull(envCfg.conflictSites);

        Map<String, String> prev = saveProps(
                "rewind.strategy", "rewind.detectLockCycles", "rewind.detectRaces",
                "rewind.checkResourceLeaks", "rewind.seedEntropy",
                "rewind.pctHorizon", "rewind.conflictSites");
        try {
            System.setProperty("rewind.strategy", "conflict");
            System.setProperty("rewind.detectLockCycles", "true");
            System.setProperty("rewind.detectRaces", "true");
            System.setProperty("rewind.checkResourceLeaks", "true");
            System.setProperty("rewind.seedEntropy", "true");
            System.setProperty("rewind.pctHorizon", "777");
            System.setProperty("rewind.conflictSites", "SiteA.a, SiteB.b");

            SessionConfig propCfg = new SessionConfig();
            RewindScheduler.applySystemProperties(propCfg);
            assertEquals(Strategy.CONFLICT, propCfg.strategy);
            assertTrue(propCfg.detectLockCycles);
            assertTrue(propCfg.detectRaces);
            assertTrue(propCfg.checkResourceLeaks);
            assertTrue(propCfg.seedEntropy);
            assertEquals(777L, propCfg.pctHorizon);
            assertEquals(Set.of("SiteA.a", "SiteB.b"), propCfg.conflictSites);
        } finally {
            restoreProps(prev);
        }
    }

    // ---- 3. Passive Lock-Order Cycle Detector ----

    @Test
    void detectLockCyclesMonitorAndReentrantLockDeduplicatedAndReplayed(@TempDir Path dir) throws Exception {
        // Monitor cycle in passing run (repeated 5x -> deduplicated to 1 event)
        SessionConfig monCfg = baseConfig(dir.resolve("mon-run"), 7L);
        monCfg.detectLockCycles = true;
        SessionBody monBody = sched -> {
            Object l1 = new Object();
            Object l2 = new Object();
            RewindThread t1 = new RewindThread(() -> {
                for (int i = 0; i < 5; i++) {
                    RewindHooks.monitorEnter(l1, "LockTest.java", 10);
                    RewindHooks.monitorEnter(l2, "LockTest.java", 11);
                    RewindHooks.monitorExit(l2, "LockTest.java", 12);
                    RewindHooks.monitorExit(l1, "LockTest.java", 13);
                }
            });
            t1.start();
            RewindHooks.threadJoin(t1, "LockTest.java", 15);

            RewindThread t2 = new RewindThread(() -> {
                for (int i = 0; i < 5; i++) {
                    RewindHooks.monitorEnter(l2, "LockTest.java", 20);
                    RewindHooks.monitorEnter(l1, "LockTest.java", 21);
                    RewindHooks.monitorExit(l1, "LockTest.java", 22);
                    RewindHooks.monitorExit(l2, "LockTest.java", 23);
                }
            });
            t2.start();
            RewindHooks.threadJoin(t2, "LockTest.java", 25);
        };
        SessionResult monRes = runSession(monCfg, monBody);
        assertEquals("pass", monRes.status);
        List<CanonicalEvent> monCycles = eventsWithOp(monCfg.runDir, "diag.lock_cycle");
        assertEquals(1, monCycles.size());
        assertEquals(EventKind.STEP, monCycles.get(0).kind);
        assertEquals("mon:1->mon:2->mon:1", monCycles.get(0).res);

        SessionConfig monReplayCfg = replayConfig(dir.resolve("mon-replay"), monCfg, monCfg.runDir);
        SessionResult monReplayRes = runSession(monReplayCfg, monBody);
        assertEquals("pass", monReplayRes.status);
        assertEquals(monRes.eventHash, monReplayRes.eventHash);
        assertEquals(1, eventsWithOp(monReplayCfg.runDir, "diag.lock_cycle").size());

        // RewindReentrantLock cycle in passing run (repeated 5x -> deduplicated to 1 event)
        SessionConfig lockCfg = baseConfig(dir.resolve("lock-run"), 11L);
        lockCfg.detectLockCycles = true;
        SessionBody lockBody = sched -> {
            RewindReentrantLock l1 = new RewindReentrantLock();
            RewindReentrantLock l2 = new RewindReentrantLock();
            RewindThread t1 = new RewindThread(() -> {
                for (int i = 0; i < 5; i++) {
                    l1.lock();
                    l2.lock();
                    l2.unlock();
                    l1.unlock();
                }
            });
            t1.start();
            RewindHooks.threadJoin(t1, "LockTest.java", 35);

            RewindThread t2 = new RewindThread(() -> {
                for (int i = 0; i < 5; i++) {
                    l2.lock();
                    l1.lock();
                    l1.unlock();
                    l2.unlock();
                }
            });
            t2.start();
            RewindHooks.threadJoin(t2, "LockTest.java", 45);
        };
        SessionResult lockRes = runSession(lockCfg, lockBody);
        assertEquals("pass", lockRes.status);
        List<CanonicalEvent> lockCycles = eventsWithOp(lockCfg.runDir, "diag.lock_cycle");
        assertEquals(1, lockCycles.size());
        assertEquals(EventKind.STEP, lockCycles.get(0).kind);
        assertEquals("lock:1->lock:2->lock:1", lockCycles.get(0).res);

        SessionConfig lockReplayCfg = replayConfig(dir.resolve("lock-replay"), lockCfg, lockCfg.runDir);
        SessionResult lockReplayRes = runSession(lockReplayCfg, lockBody);
        assertEquals("pass", lockReplayRes.status);
        assertEquals(lockRes.eventHash, lockReplayRes.eventHash);
    }

    @Test
    void detectLockCyclesNegativeCasesHaveZeroFalsePositives(@TempDir Path dir) throws Exception {
        // 1) Reentrant lock (L1 -> L1)
        SessionConfig reentrantCfg = baseConfig(dir.resolve("neg-reentrant"), 1L);
        reentrantCfg.detectLockCycles = true;
        SessionResult reentrantRes = runSession(reentrantCfg, sched -> {
            Object mon = new Object();
            RewindReentrantLock lock = new RewindReentrantLock();
            RewindThread t1 = new RewindThread(() -> {
                RewindHooks.monitorEnter(mon, "Neg.java", 1);
                RewindHooks.monitorEnter(mon, "Neg.java", 2);
                RewindHooks.monitorExit(mon, "Neg.java", 3);
                RewindHooks.monitorExit(mon, "Neg.java", 4);
                lock.lock();
                lock.lock();
                lock.unlock();
                lock.unlock();
            });
            t1.start();
            RewindHooks.threadJoin(t1, "Neg.java", 5);
        });
        assertEquals("pass", reentrantRes.status);
        assertTrue(eventsWithOp(reentrantCfg.runDir, "diag.lock_cycle").isEmpty());

        // 2) Single thread sequential (T0: L1->L2, release, L2->L1)
        SessionConfig singleCfg = baseConfig(dir.resolve("neg-single"), 2L);
        singleCfg.detectLockCycles = true;
        SessionResult singleRes = runSession(singleCfg, sched -> {
            RewindReentrantLock l1 = new RewindReentrantLock();
            RewindReentrantLock l2 = new RewindReentrantLock();
            l1.lock();
            l2.lock();
            l2.unlock();
            l1.unlock();
            l2.lock();
            l1.lock();
            l1.unlock();
            l2.unlock();
        });
        assertEquals("pass", singleRes.status);
        assertTrue(eventsWithOp(singleCfg.runDir, "diag.lock_cycle").isEmpty());

        // 3) Gate-lock protected (Gate -> L1 -> L2 vs Gate -> L2 -> L1)
        SessionConfig gateCfg = baseConfig(dir.resolve("neg-gate"), 3L);
        gateCfg.detectLockCycles = true;
        SessionResult gateRes = runSession(gateCfg, sched -> {
            RewindReentrantLock gate = new RewindReentrantLock();
            RewindReentrantLock l1 = new RewindReentrantLock();
            RewindReentrantLock l2 = new RewindReentrantLock();
            RewindThread t1 = new RewindThread(() -> {
                gate.lock();
                l1.lock();
                l2.lock();
                l2.unlock();
                l1.unlock();
                gate.unlock();
            });
            t1.start();
            RewindHooks.threadJoin(t1, "Neg.java", 10);

            RewindThread t2 = new RewindThread(() -> {
                gate.lock();
                l2.lock();
                l1.lock();
                l1.unlock();
                l2.unlock();
                gate.unlock();
            });
            t2.start();
            RewindHooks.threadJoin(t2, "Neg.java", 20);
        });
        assertEquals("pass", gateRes.status);
        assertTrue(eventsWithOp(gateCfg.runDir, "diag.lock_cycle").isEmpty());

        // 4) Non-blocking tryLock()
        SessionConfig tryCfg = baseConfig(dir.resolve("neg-trylock"), 4L);
        tryCfg.detectLockCycles = true;
        SessionResult tryRes = runSession(tryCfg, sched -> {
            RewindReentrantLock l1 = new RewindReentrantLock();
            RewindReentrantLock l2 = new RewindReentrantLock();
            RewindThread t1 = new RewindThread(() -> {
                l1.lock();
                try {
                    if (l2.tryLock()) {
                        l2.unlock();
                    }
                } finally {
                    l1.unlock();
                }
            });
            t1.start();
            RewindHooks.threadJoin(t1, "Neg.java", 30);

            RewindThread t2 = new RewindThread(() -> {
                l2.lock();
                try {
                    if (l1.tryLock()) {
                        l1.unlock();
                    }
                } finally {
                    l2.unlock();
                }
            });
            t2.start();
            RewindHooks.threadJoin(t2, "Neg.java", 40);
        });
        assertEquals("pass", tryRes.status);
        assertTrue(eventsWithOp(tryCfg.runDir, "diag.lock_cycle").isEmpty());

        // 5) detectLockCycles=false
        SessionConfig disabledCfg = baseConfig(dir.resolve("neg-disabled"), 5L);
        disabledCfg.detectLockCycles = false;
        SessionResult disabledRes = runSession(disabledCfg, sched -> {
            RewindReentrantLock l1 = new RewindReentrantLock();
            RewindReentrantLock l2 = new RewindReentrantLock();
            RewindThread t1 = new RewindThread(() -> {
                l1.lock();
                l2.lock();
                l2.unlock();
                l1.unlock();
            });
            t1.start();
            RewindHooks.threadJoin(t1, "Neg.java", 50);

            RewindThread t2 = new RewindThread(() -> {
                l2.lock();
                l1.lock();
                l1.unlock();
                l2.unlock();
            });
            t2.start();
            RewindHooks.threadJoin(t2, "Neg.java", 60);
        });
        assertEquals("pass", disabledRes.status);
        assertTrue(eventsWithOp(disabledCfg.runDir, "diag.lock_cycle").isEmpty());
    }

    // ---- 4. Passive Data-Race Detector ----

    @Test
    void detectRacesPositiveDeduplicatedUnjoinedAndReplay(@TempDir Path dir) throws Exception {
        SessionConfig cfg = baseConfig(dir.resolve("race-run"), 13L);
        cfg.detectRaces = true;
        SessionBody body = sched -> {
            Object sharedTarget = new Object();
            Object unjoinedTarget = new Object();

            // T1 and T2 concurrently read/write sharedTarget 5x with no common lock -> 1 deduplicated event
            RewindThread t1 = new RewindThread(() -> {
                for (int i = 0; i < 5; i++) {
                    RewindHooks.onFieldAccess(sharedTarget, "pkg/Sample", "count", true, false, "Sample.java", 10);
                }
            });
            RewindThread t2 = new RewindThread(() -> {
                for (int i = 0; i < 5; i++) {
                    RewindHooks.onFieldAccess(sharedTarget, "pkg/Sample", "count", false, false, "Sample.java", 20);
                }
            });
            t1.start();
            t2.start();
            RewindHooks.threadJoin(t1, "Sample.java", 30);
            RewindHooks.threadJoin(t2, "Sample.java", 31);

            // Un-joined child thread: T3 writes and exits BEFORE T0 reads without join()
            RewindThread t3 = new RewindThread(() ->
                    RewindHooks.onFieldAccess(unjoinedTarget, "pkg/Unjoined", "flag", true, false, "Unjoined.java", 5));
            t3.start();
            RewindHooks.threadSleep(50L, "Unjoined.java", 15);
            RewindHooks.onFieldAccess(unjoinedTarget, "pkg/Unjoined", "flag", false, false, "Unjoined.java", 16);
        };

        SessionResult res = runSession(cfg, body);
        assertEquals("pass", res.status);
        List<CanonicalEvent> raceEvents = eventsWithOp(cfg.runDir, "diag.data_race");
        assertEquals(2, raceEvents.size());
        assertEquals(1, raceEvents.stream().filter(e -> "pkg.Sample#count".equals(e.res)).count());
        assertEquals(1, raceEvents.stream().filter(e -> "pkg.Unjoined#flag".equals(e.res)).count());

        SessionConfig replayCfg = replayConfig(dir.resolve("race-replay"), cfg, cfg.runDir);
        SessionResult replayRes = runSession(replayCfg, body);
        assertEquals("pass", replayRes.status);
        assertEquals(res.eventHash, replayRes.eventHash);
        assertEquals(2, eventsWithOp(replayCfg.runDir, "diag.data_race").size());
    }

    @Test
    void detectRacesNegativeZeroFalsePositivesAndMapBounding(@TempDir Path dir) throws Exception {
        SessionConfig cfg = baseConfig(dir.resolve("race-neg"), 17L);
        cfg.detectRaces = true;
        SessionResult res = runSession(cfg, sched -> {
            // 1) Distinct target objects
            Object obj1 = new Object();
            Object obj2 = new Object();
            RewindThread d1 = new RewindThread(() ->
                    RewindHooks.onFieldAccess(obj1, "pkg/Box", "x", true, false, "Box.java", 10));
            RewindThread d2 = new RewindThread(() ->
                    RewindHooks.onFieldAccess(obj2, "pkg/Box", "x", true, false, "Box.java", 11));
            d1.start();
            d2.start();
            RewindHooks.threadJoin(d1, "Box.java", 12);
            RewindHooks.threadJoin(d2, "Box.java", 13);

            // 2) Shared RewindReentrantLock protecting accesses
            Object lockProtected = new Object();
            RewindReentrantLock rLock = new RewindReentrantLock();
            RewindThread l1 = new RewindThread(() -> {
                rLock.lock();
                try {
                    RewindHooks.onFieldAccess(lockProtected, "pkg/Locked", "v", true, false, "Locked.java", 20);
                } finally {
                    rLock.unlock();
                }
            });
            RewindThread l2 = new RewindThread(() -> {
                rLock.lock();
                try {
                    RewindHooks.onFieldAccess(lockProtected, "pkg/Locked", "v", false, false, "Locked.java", 21);
                } finally {
                    rLock.unlock();
                }
            });
            l1.start();
            l2.start();
            RewindHooks.threadJoin(l1, "Locked.java", 22);
            RewindHooks.threadJoin(l2, "Locked.java", 23);

            // 3) Shared VirtualMonitor protecting accesses
            Object monProtected = new Object();
            Object mon = new Object();
            RewindThread m1 = new RewindThread(() -> {
                RewindHooks.monitorEnter(mon, "Mon.java", 30);
                try {
                    RewindHooks.onFieldAccess(monProtected, "pkg/Monitored", "v", true, false, "Mon.java", 31);
                } finally {
                    RewindHooks.monitorExit(mon, "Mon.java", 32);
                }
            });
            RewindThread m2 = new RewindThread(() -> {
                RewindHooks.monitorEnter(mon, "Mon.java", 33);
                try {
                    RewindHooks.onFieldAccess(monProtected, "pkg/Monitored", "v", true, false, "Mon.java", 34);
                } finally {
                    RewindHooks.monitorExit(mon, "Mon.java", 35);
                }
            });
            m1.start();
            m2.start();
            RewindHooks.threadJoin(m1, "Mon.java", 36);
            RewindHooks.threadJoin(m2, "Mon.java", 37);

            // 4) isVolatile = true
            Object volTarget = new Object();
            RewindThread v1 = new RewindThread(() ->
                    RewindHooks.onFieldAccess(volTarget, "pkg/Vol", "v", true, true, "Vol.java", 40));
            RewindThread v2 = new RewindThread(() ->
                    RewindHooks.onFieldAccess(volTarget, "pkg/Vol", "v", false, true, "Vol.java", 41));
            v1.start();
            v2.start();
            RewindHooks.threadJoin(v1, "Vol.java", 42);
            RewindHooks.threadJoin(v2, "Vol.java", 43);

            // 5) THREAD_CREATE and THREAD_JOIN happens-before
            Object hbTarget = new Object();
            RewindHooks.onFieldAccess(hbTarget, "pkg/Hb", "createField", true, false, "Hb.java", 50);
            RewindThread hbThread = new RewindThread(() -> {
                RewindHooks.onFieldAccess(hbTarget, "pkg/Hb", "createField", false, false, "Hb.java", 51);
                RewindHooks.onFieldAccess(hbTarget, "pkg/Hb", "joinField", true, false, "Hb.java", 52);
            });
            hbThread.start();
            RewindHooks.threadJoin(hbThread, "Hb.java", 53);
            RewindHooks.onFieldAccess(hbTarget, "pkg/Hb", "joinField", false, false, "Hb.java", 54);
        });
        assertEquals("pass", res.status);
        assertTrue(eventsWithOp(cfg.runDir, "diag.data_race").isEmpty());

        // Map bounding: > 66,000 distinct target objects accessed without throwing/OOMing
        SessionConfig boundCfg = baseConfig(dir.resolve("race-bound"), 19L);
        boundCfg.detectRaces = true;
        boundCfg.maxSteps = 200_000L;
        SessionResult boundRes = runSession(boundCfg, sched -> {
            RewindThread dummy = new RewindThread(() -> {});
            dummy.start();
            RewindHooks.threadJoin(dummy, "Bound.java", 1);
            for (int i = 0; i < 66_500; i++) {
                RewindHooks.onFieldAccess(new Object(), "pkg/Bound", "f", true, false, "Bound.java", 2);
            }
        });
        assertEquals("pass", boundRes.status);
        assertTrue(eventsWithOp(boundCfg.runDir, "diag.data_race").isEmpty());
    }

    // ---- 6 & 7. pctHorizon & Strategy.CONFLICT ----

    @Test
    void pctHorizonTriggersEarlyPreemptionAndReplays(@TempDir Path dir) throws Exception {
        SessionConfig winningCfg = null;
        SessionResult winningRes = null;
        for (long seed = 1L; seed <= 8L; seed++) {
            SessionConfig cfg = baseConfig(dir.resolve("pct-horizon-" + seed), seed);
            cfg.strategy = Strategy.PCT;
            cfg.depth = 2;
            cfg.pctHorizon = 5L;

            SessionResult res = runSession(cfg, sched -> {
                RewindThread t1 = new RewindThread(() -> {
                    for (int i = 0; i < 10; i++) {
                        RewindHooks.onStep("Pct", "Pct.java", 10, "line");
                    }
                });
                t1.start();
                for (int i = 0; i < 10; i++) {
                    RewindHooks.onStep("Pct", "Pct.java", 20, "line");
                }
                RewindHooks.threadJoin(t1, "Pct.java", 25);
            });
            assertEquals("pass", res.status);

            ScheduleData schedData = ScheduleCodec.read(cfg.runDir.resolve("schedule.bin"));
            List<StepRecord> recs = schedData.records;
            boolean switchedEarly = false;
            int firstTid = recs.get(0).threadId;
            for (int i = 1; i < Math.min(recs.size(), 8); i++) {
                if (recs.get(i).threadId != firstTid) {
                    switchedEarly = true;
                    break;
                }
            }
            if (switchedEarly) {
                winningCfg = cfg;
                winningRes = res;
                break;
            }
        }
        assertNotNull(winningCfg, "pctHorizon=5 must trigger early preemption within [1, 5]");

        SessionConfig replayCfg = replayConfig(dir.resolve("pct-horizon-replay"), winningCfg, winningCfg.runDir);
        SessionResult replayRes = runSession(replayCfg, sched -> {
            RewindThread t1 = new RewindThread(() -> {
                for (int i = 0; i < 10; i++) {
                    RewindHooks.onStep("Pct", "Pct.java", 10, "line");
                }
            });
            t1.start();
            for (int i = 0; i < 10; i++) {
                RewindHooks.onStep("Pct", "Pct.java", 20, "line");
            }
            RewindHooks.threadJoin(t1, "Pct.java", 25);
        });
        assertEquals("pass", replayRes.status);
        assertEquals(winningRes.steps, replayRes.steps);
        assertEquals(winningRes.eventHash, replayRes.eventHash);
    }

    @Test
    void strategyConflictHitsExplicitSiteAfterNoiseAndDynamicConflictReplays(@TempDir Path dir) throws Exception {
        // Explicit conflictSites hidden after 200 noise onFieldAccess steps
        SessionConfig hitCfg = null;
        SessionResult hitRes = null;
        for (long seed = 0L; seed < 12L; seed++) {
            SessionConfig cfg = baseConfig(dir.resolve("conflict-explicit-" + seed), seed);
            cfg.strategy = Strategy.CONFLICT;
            cfg.depth = 2;
            cfg.conflictSites = Set.of("Target.critical");

            int[] val = {0};
            int[] observed = {-1};
            SessionResult res = runSession(cfg, sched -> {
                Object noise = new Object();
                Object target = new Object();
                for (int i = 0; i < 200; i++) {
                    RewindHooks.onFieldAccess(noise, "Noise", "n", true, false, "Noise.java", 10);
                }
                RewindHooks.threadSleep(1L, "Target.java", 38);
                RewindThread t1 = new RewindThread(() -> {
                    RewindHooks.onFieldAccess(target, "Target", "critical", false, false, "Target.java", 50);
                    observed[0] = val[0];
                });
                t1.start();
                val[0] = 1;
                RewindHooks.onFieldAccess(target, "Target", "critical", true, false, "Target.java", 40);
                RewindHooks.onStep("Target", "Target.java", 41, "line");
                val[0] = 2;
                RewindHooks.threadJoin(t1, "Target.java", 42);
            });
            assertEquals("pass", res.status);
            if (observed[0] == 1) {
                hitCfg = cfg;
                hitRes = res;
                break;
            }
        }
        assertNotNull(hitCfg, "Strategy.CONFLICT should preempt at Target.critical to hit narrow interleaving");

        int[] replayObserved = {-1};
        SessionConfig replayCfg = replayConfig(dir.resolve("conflict-explicit-replay"), hitCfg, hitCfg.runDir);
        SessionResult replayRes = runSession(replayCfg, sched -> {
            int[] val = {0};
            Object noise = new Object();
            Object target = new Object();
            for (int i = 0; i < 200; i++) {
                RewindHooks.onFieldAccess(noise, "Noise", "n", true, false, "Noise.java", 10);
            }
            RewindHooks.threadSleep(1L, "Target.java", 38);
            RewindThread t1 = new RewindThread(() -> {
                RewindHooks.onFieldAccess(target, "Target", "critical", false, false, "Target.java", 50);
                replayObserved[0] = val[0];
            });
            t1.start();
            val[0] = 1;
            RewindHooks.onFieldAccess(target, "Target", "critical", true, false, "Target.java", 40);
            RewindHooks.onStep("Target", "Target.java", 41, "line");
            val[0] = 2;
            RewindHooks.threadJoin(t1, "Target.java", 42);
        });
        assertEquals("pass", replayRes.status);
        assertEquals(1, replayObserved[0]);
        assertEquals(hitRes.steps, replayRes.steps);
        assertEquals(hitRes.eventHash, replayRes.eventHash);

        // Dynamic conflict detection (conflictSites = null)
        SessionConfig dynCfg = baseConfig(dir.resolve("conflict-dyn"), 3L);
        dynCfg.strategy = Strategy.CONFLICT;
        dynCfg.depth = 3;
        dynCfg.conflictSites = null;
        SessionBody dynBody = sched -> {
            Object shared = new Object();
            RewindThread t1 = new RewindThread(() -> {
                for (int i = 0; i < 15; i++) {
                    RewindHooks.onFieldAccess(shared, "Dyn", "shared", true, false, "Dyn.java", 10);
                }
            });
            t1.start();
            for (int i = 0; i < 15; i++) {
                RewindHooks.onFieldAccess(shared, "Dyn", "shared", false, false, "Dyn.java", 20);
            }
            RewindHooks.threadJoin(t1, "Dyn.java", 25);
        };
        SessionResult dynRes = runSession(dynCfg, dynBody);
        assertEquals("pass", dynRes.status);

        SessionConfig dynReplayCfg = replayConfig(dir.resolve("conflict-dyn-replay"), dynCfg, dynCfg.runDir);
        SessionResult dynReplayRes = runSession(dynReplayCfg, dynBody);
        assertEquals("pass", dynReplayRes.status);
        assertEquals(dynRes.steps, dynReplayRes.steps);
        assertEquals(dynRes.eventHash, dynReplayRes.eventHash);
    }

    // ---- 8. Virtual-Time Spin/Poll Coalescing ----

    @Test
    void virtualTimeSpinPollCoalescingCompletesUnder100StepsAndReplays(@TempDir Path dir) throws Exception {
        // Case A: parkNanos(10) loop while T1 sleeps 500ms
        verifySpinCoalesce(dir.resolve("spin-park"), () -> RewindHooks.parkNanos(10L, "Spin.java", 10));

        // Case B: Thread.sleep(0, 10) loop while T1 sleeps 500ms
        verifySpinCoalesce(dir.resolve("spin-sleep"), () -> {
            try {
                RewindHooks.threadSleep(0L, 10, "Spin.java", 20);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
        });

        // Case C: RewindLinkedBlockingQueue.poll(10, NANOSECONDS) while T1 sleeps 500ms before put
        SessionConfig qCfg = baseConfig(dir.resolve("spin-queue"), 5L);
        SessionBody qBody = sched -> {
            RewindLinkedBlockingQueue<String> queue = new RewindLinkedBlockingQueue<>();
            RewindThread producer = new RewindThread(() -> {
                try {
                    RewindHooks.threadSleep(500L, "QueueSpin.java", 10);
                    queue.put("item");
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                }
            });
            producer.start();
            String got = null;
            while (got == null) {
                got = queue.poll(10L, TimeUnit.NANOSECONDS);
            }
            assertEquals("item", got);
            RewindHooks.threadJoin(producer, "QueueSpin.java", 20);
        };
        SessionResult qRes = runSession(qCfg, qBody);
        assertEquals("pass", qRes.status);
        assertTrue(qRes.steps < 100L, "Expected < 100 steps, got " + qRes.steps);
        assertTrue(qRes.virtualTimeNs >= 500_000_000L, "Expected vtime >= 500ms, got " + qRes.virtualTimeNs);

        SessionConfig qReplayCfg = replayConfig(dir.resolve("spin-queue-replay"), qCfg, qCfg.runDir);
        SessionResult qReplayRes = runSession(qReplayCfg, qBody);
        assertEquals("pass", qReplayRes.status);
        assertEquals(qRes.steps, qReplayRes.steps);
        assertEquals(qRes.virtualTimeNs, qReplayRes.virtualTimeNs);
        assertEquals(qRes.eventHash, qReplayRes.eventHash);
    }

    private static void verifySpinCoalesce(Path dir, Runnable tinyWaitAction) throws Exception {
        SessionConfig cfg = baseConfig(dir, 5L);
        SessionBody body = sched -> {
            AtomicBoolean done = new AtomicBoolean(false);
            RewindThread t1 = new RewindThread(() -> {
                try {
                    RewindHooks.threadSleep(500L, "Spin.java", 1);
                    done.set(true);
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                }
            });
            t1.start();
            while (!done.get()) {
                tinyWaitAction.run();
            }
            RewindHooks.threadJoin(t1, "Spin.java", 2);
        };
        SessionResult res = runSession(cfg, body);
        assertEquals("pass", res.status);
        assertTrue(res.steps < 100L, "Expected < 100 steps for " + dir.getFileName() + ", got " + res.steps);
        assertTrue(res.virtualTimeNs >= 500_000_000L, "Expected vtime >= 500ms, got " + res.virtualTimeNs);

        SessionConfig replayCfg = replayConfig(dir.resolveSibling(dir.getFileName() + "-replay"), cfg, dir);
        SessionResult replayRes = runSession(replayCfg, body);
        assertEquals("pass", replayRes.status);
        assertEquals(res.steps, replayRes.steps);
        assertEquals(res.virtualTimeNs, replayRes.virtualTimeNs);
        assertEquals(res.eventHash, replayRes.eventHash);
    }

    // ---- 9. Deterministic IdentityHashCode / HashCode ----

    @Test
    void deterministicIdentityHashCodeAndSegmentRoutingAcrossSessionsAndReplay(@TempDir Path dir) throws Exception {
        List<Integer> run1Hashes = new ArrayList<>();
        List<Integer> run2Hashes = new ArrayList<>();
        List<Integer> replayHashes = new ArrayList<>();

        SessionBody hashBodyTemplate = null;
        SessionConfig cfg1 = baseConfig(dir.resolve("hash-1"), 21L);
        SessionResult res1 = runSession(cfg1, sched -> collectDeterministicHashes(run1Hashes));
        assertEquals("pass", res1.status);

        SessionConfig cfg2 = baseConfig(dir.resolve("hash-2"), 21L);
        SessionResult res2 = runSession(cfg2, sched -> collectDeterministicHashes(run2Hashes));
        assertEquals("pass", res2.status);
        assertEquals(run1Hashes, run2Hashes);
        assertEquals(res1.eventHash, res2.eventHash);

        SessionConfig replayCfg = replayConfig(dir.resolve("hash-replay"), cfg1, cfg1.runDir);
        SessionResult replayRes = runSession(replayCfg, sched -> collectDeterministicHashes(replayHashes));
        assertEquals("pass", replayRes.status);
        assertEquals(run1Hashes, replayHashes);
        assertEquals(res1.eventHash, replayRes.eventHash);
    }

    private static void collectDeterministicHashes(List<Integer> out) {
        Object o1 = new Object();
        Object o2 = new Object();
        Object o3 = new Object();
        int id1 = RewindHooks.identityHashCode(o1);
        int id2 = RewindHooks.identityHashCode(o2);
        int oh1 = RewindHooks.objectHashCode(o1);
        int oh3 = RewindHooks.objectHashCode(o3);
        int objHash = RewindHooks.objectsHash(o1, o2, o3);
        int arrHash = RewindHooks.arraysHashCode(new Object[]{o1, o2, o3});
        // Segment lock routing IDs (Spring ConcurrentReferenceHashMap style: spread + mask)
        int seg1 = spreadSegment(oh1, 16);
        int seg2 = spreadSegment(id2, 16);
        int seg3 = spreadSegment(oh3, 16);
        out.addAll(List.of(id1, id2, oh1, oh3, objHash, arrHash, seg1, seg2, seg3));
    }

    private static int spreadSegment(int hash, int numSegments) {
        int h = hash ^ (hash >>> 16);
        return h & (numSegments - 1);
    }

    // ---- 12. Resource Leak Checks ----

    @Test
    void checkResourceLeaksDetectsExecutorTpeServerSocketAndWorkerThreadLocal(@TempDir Path dir) throws Exception {
        // 1) Unclosed RewindExecutor
        SessionConfig execCfg = baseConfig(dir.resolve("leak-exec"), 1L);
        execCfg.checkResourceLeaks = true;
        SessionResult execRes = runSession(execCfg, sched -> {
            RewindExecutor exec = new RewindExecutor(1, RewindHooks.defaultThreadFactory());
            exec.submit(() -> 1).get();
        });
        assertEquals("fail", execRes.status);
        assertNotNull(execRes.failure);
        assertEquals("resource_leak", execRes.failure.kind);
        List<CanonicalEvent> execLeaks = eventsWithOp(execCfg.runDir, "diag.resource_leak");
        assertTrue(execLeaks.stream().anyMatch(e -> "executor".equals(e.res)));

        // 2) Unclosed RewindThreadPoolExecutor
        SessionConfig tpeCfg = baseConfig(dir.resolve("leak-tpe"), 2L);
        tpeCfg.checkResourceLeaks = true;
        SessionResult tpeRes = runSession(tpeCfg, sched -> {
            RewindThreadPoolExecutor tpe = new RewindThreadPoolExecutor(
                    1, 1, 0L, TimeUnit.MILLISECONDS, new RewindLinkedBlockingQueue<>());
            RewindHooks.futureGet(tpe.submit(() -> 1));
        });
        assertEquals("fail", tpeRes.status);
        assertNotNull(tpeRes.failure);
        assertEquals("resource_leak", tpeRes.failure.kind);
        List<CanonicalEvent> tpeLeaks = eventsWithOp(tpeCfg.runDir, "diag.resource_leak");
        assertTrue(tpeLeaks.stream().anyMatch(e -> "executor".equals(e.res)));

        // 3) Unclosed RewindServerSocket -> fails and is closed on session end
        SessionConfig ssCfg = baseConfig(dir.resolve("leak-ss"), 3L);
        ssCfg.checkResourceLeaks = true;
        RewindServerSocket[] ssHolder = new RewindServerSocket[1];
        SessionResult ssRes = runSession(ssCfg, sched -> {
            RewindServerSocket ss = new RewindServerSocket(0);
            ssHolder[0] = ss;
            assertFalse(ss.isClosed());
        });
        assertEquals("fail", ssRes.status);
        assertNotNull(ssRes.failure);
        assertEquals("resource_leak", ssRes.failure.kind);
        assertTrue(ssHolder[0].isClosed(), "Leaked ServerSocket must be closed on session end");
        List<CanonicalEvent> ssLeaks = eventsWithOp(ssCfg.runDir, "diag.resource_leak");
        assertTrue(ssLeaks.stream().anyMatch(e -> "server_socket".equals(e.res)));

        // 4) Clean shutdown/close -> passes with zero diag.resource_leak events
        SessionConfig cleanCfg = baseConfig(dir.resolve("leak-clean"), 4L);
        cleanCfg.checkResourceLeaks = true;
        SessionResult cleanRes = runSession(cleanCfg, sched -> {
            RewindExecutor exec = new RewindExecutor(1, RewindHooks.defaultThreadFactory());
            exec.submit(() -> 1).get();
            exec.shutdown();
            assertTrue(exec.awaitTermination(5, TimeUnit.SECONDS));

            RewindThreadPoolExecutor tpe = new RewindThreadPoolExecutor(
                    1, 1, 0L, TimeUnit.MILLISECONDS, new RewindLinkedBlockingQueue<>());
            RewindHooks.futureGet(tpe.submit(() -> 1));
            tpe.shutdown();
            assertTrue(tpe.awaitTermination(5, TimeUnit.SECONDS));

            try (RewindServerSocket ss = new RewindServerSocket(0)) {
                assertTrue(ss.getLocalPort() > 0);
            }
        });
        assertEquals("pass", cleanRes.status);
        assertTrue(eventsWithOp(cleanCfg.runDir, "diag.resource_leak").isEmpty());

        // 5) ThreadLocal set without remove inside RewindExecutor AND RewindThreadPoolExecutor
        ThreadLocal<String> tl = new ThreadLocal<>();
        SessionConfig tlExecCfg = baseConfig(dir.resolve("leak-tl-exec"), 5L);
        tlExecCfg.checkResourceLeaks = true;
        SessionResult tlExecRes = runSession(tlExecCfg, sched -> {
            RewindExecutor exec = new RewindExecutor(1, RewindHooks.defaultThreadFactory());
            exec.submit(() -> RewindHooks.threadLocalSet(tl, "leaked", "Tl.java", 10)).get();
            exec.shutdown();
            exec.awaitTermination(5, TimeUnit.SECONDS);
        });
        assertEquals("fail", tlExecRes.status);
        assertEquals("resource_leak", tlExecRes.failure.kind);
        assertTrue(eventsWithOp(tlExecCfg.runDir, "diag.resource_leak")
                .stream().anyMatch(e -> "thread_local".equals(e.res)));

        SessionConfig tlTpeCfg = baseConfig(dir.resolve("leak-tl-tpe"), 6L);
        tlTpeCfg.checkResourceLeaks = true;
        SessionResult tlTpeRes = runSession(tlTpeCfg, sched -> {
            RewindThreadPoolExecutor tpe = new RewindThreadPoolExecutor(
                    1, 1, 0L, TimeUnit.MILLISECONDS, new RewindLinkedBlockingQueue<>());
            RewindHooks.futureGet(tpe.submit(() -> RewindHooks.threadLocalSet(tl, "leaked", "Tl.java", 20)));
            tpe.shutdown();
            tpe.awaitTermination(5, TimeUnit.SECONDS);
        });
        assertEquals("fail", tlTpeRes.status);
        assertEquals("resource_leak", tlTpeRes.failure.kind);
        assertTrue(eventsWithOp(tlTpeCfg.runDir, "diag.resource_leak")
                .stream().anyMatch(e -> "thread_local".equals(e.res)));

        // 6) Proper try/finally remove() passes cleanly
        SessionConfig tlCleanCfg = baseConfig(dir.resolve("leak-tl-clean"), 7L);
        tlCleanCfg.checkResourceLeaks = true;
        SessionResult tlCleanRes = runSession(tlCleanCfg, sched -> {
            RewindExecutor exec = new RewindExecutor(1, RewindHooks.defaultThreadFactory());
            exec.submit(() -> {
                try {
                    RewindHooks.threadLocalSet(tl, "ok", "Tl.java", 30);
                } finally {
                    RewindHooks.threadLocalRemove(tl);
                }
            }).get();
            exec.shutdown();
            exec.awaitTermination(5, TimeUnit.SECONDS);

            RewindThreadPoolExecutor tpe = new RewindThreadPoolExecutor(
                    1, 1, 0L, TimeUnit.MILLISECONDS, new RewindLinkedBlockingQueue<>());
            RewindHooks.futureGet(tpe.submit(() -> {
                try {
                    RewindHooks.threadLocalSet(tl, "ok", "Tl.java", 40);
                } finally {
                    RewindHooks.threadLocalRemove(tl);
                }
            }));
            tpe.shutdown();
            tpe.awaitTermination(5, TimeUnit.SECONDS);
        });
        assertEquals("pass", tlCleanRes.status);
        assertTrue(eventsWithOp(tlCleanCfg.runDir, "diag.resource_leak").isEmpty());
    }

    // ---- 14. Seed Entropy ----

    @Test
    void seedEntropyDeterministicAcrossSameSeedDifferentAcrossSeedsAndReplayed(@TempDir Path dir) throws Exception {
        List<String> seqSeedA1 = new ArrayList<>();
        List<String> seqSeedA2 = new ArrayList<>();
        List<String> seqSeedB = new ArrayList<>();
        List<String> seqReplay = new ArrayList<>();

        SessionConfig cfgA1 = baseConfig(dir.resolve("ent-a1"), 123L);
        cfgA1.seedEntropy = true;
        SessionResult resA1 = runSession(cfgA1, sched -> collectEntropy(seqSeedA1));
        assertEquals("pass", resA1.status);

        SessionConfig cfgA2 = baseConfig(dir.resolve("ent-a2"), 123L);
        cfgA2.seedEntropy = true;
        SessionResult resA2 = runSession(cfgA2, sched -> collectEntropy(seqSeedA2));
        assertEquals("pass", resA2.status);
        assertEquals(seqSeedA1, seqSeedA2);
        assertEquals(resA1.eventHash, resA2.eventHash);

        SessionConfig cfgB = baseConfig(dir.resolve("ent-b"), 124L);
        cfgB.seedEntropy = true;
        SessionResult resB = runSession(cfgB, sched -> collectEntropy(seqSeedB));
        assertEquals("pass", resB.status);
        assertNotEquals(seqSeedA1, seqSeedB);

        SessionConfig replayCfg = replayConfig(dir.resolve("ent-replay"), cfgA1, cfgA1.runDir);
        SessionResult replayRes = runSession(replayCfg, sched -> collectEntropy(seqReplay));
        assertEquals("pass", replayRes.status);
        assertEquals(seqSeedA1, seqReplay);
        assertEquals(resA1.eventHash, replayRes.eventHash);

        // seedEntropy=false produces distinct UUIDs across sessions with same seed
        List<UUID> unseeded1 = new ArrayList<>();
        List<UUID> unseeded2 = new ArrayList<>();
        SessionConfig off1 = baseConfig(dir.resolve("ent-off1"), 123L);
        off1.seedEntropy = false;
        assertEquals("pass", runSession(off1, sched -> unseeded1.add(RewindHooks.uuidRandomUUID())).status);

        SessionConfig off2 = baseConfig(dir.resolve("ent-off2"), 123L);
        off2.seedEntropy = false;
        assertEquals("pass", runSession(off2, sched -> unseeded2.add(RewindHooks.uuidRandomUUID())).status);
        assertNotEquals(unseeded1, unseeded2);
    }

    private static void collectEntropy(List<String> out) {
        SecureRandom sr = new SecureRandom();
        UUID u1 = RewindHooks.uuidRandomUUID();
        UUID u2 = RewindHooks.uuidRandomUUID();
        assertEquals(4, u1.version());
        assertEquals(2, u1.variant());
        assertEquals(4, u2.version());
        assertEquals(2, u2.variant());
        byte[] buf = new byte[8];
        RewindHooks.secureRandomNextBytes(sr, buf);
        int i1 = RewindHooks.secureRandomNextInt(sr);
        int i2 = RewindHooks.secureRandomNextInt(sr, 1000);
        assertTrue(i2 >= 0 && i2 < 1000);
        long l1 = RewindHooks.secureRandomNextLong(sr);
        out.add(u1.toString());
        out.add(u2.toString());
        out.add(Arrays.toString(buf));
        out.add(Integer.toString(i1));
        out.add(Integer.toString(i2));
        out.add(Long.toString(l1));
    }
}
