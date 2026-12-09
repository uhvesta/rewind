package dev.rewind.rt;

import dev.rewind.agent.RewindRunner;
import dev.rewind.junit.RewindExtension;
import dev.rewind.junit4.RewindJUnit4Rule;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.EventLog.EventKind;
import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import dev.rewind.rt.RewindScheduler.Strategy;
import dev.rewind.testng.RewindTestNGListener;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.extension.ExtensionContext;
import org.junit.jupiter.api.io.TempDir;
import org.testng.ITestNGMethod;
import org.testng.ITestResult;

import java.io.ByteArrayOutputStream;
import java.io.InputStream;
import java.lang.reflect.Method;
import java.lang.reflect.Proxy;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.FutureTask;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.locks.Condition;

import static org.junit.jupiter.api.Assertions.*;

class SchedulingChaosRtTest {

    /** Helper main class invoked in a child JVM to test buildEnvConfig() with real env vars. */
    public static final class EnvConfigProbe {
        public static void main(String[] args) throws Exception {
            Method buildEnv = RewindRunner.class.getDeclaredMethod("buildEnvConfig");
            buildEnv.setAccessible(true);
            SessionConfig cfg = (SessionConfig) buildEnv.invoke(null);
            System.out.println("strategy=" + cfg.strategy
                    + ";spurious=" + cfg.spuriousWakeups
                    + ";stale=" + cfg.staleReads
                    + ";timeout=" + cfg.timeoutChaos
                    + ";interrupt=" + cfg.interruptChaos);
        }
    }

    @FunctionalInterface
    private interface SessionBody {
        void run() throws Throwable;
    }

    private static SessionConfig newChaosConfig(Path runDir, long seed) {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        return cfg;
    }

    private static SessionConfig cloneForReplay(Path replayDir, SessionConfig orig, Path origDir) {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = replayDir;
        cfg.mode = Mode.REPLAY;
        cfg.strategy = orig.strategy;
        cfg.seed = orig.seed;
        cfg.depth = orig.depth;
        cfg.maxSteps = orig.maxSteps;
        cfg.spuriousWakeups = orig.spuriousWakeups;
        cfg.staleReads = orig.staleReads;
        cfg.timeoutChaos = orig.timeoutChaos;
        cfg.interruptChaos = orig.interruptChaos;
        cfg.parentSchedulePath = origDir.resolve("schedule.bin");
        cfg.parentEventsPath = origDir.resolve("events.jsonl");
        return cfg;
    }

    private static RewindThread spawnThread(SessionBody body) {
        RewindThread t = new RewindThread(() -> {
            try {
                body.run();
            } catch (RuntimeException | Error e) {
                throw e;
            } catch (Throwable t1) {
                throw new RuntimeException(t1);
            }
        });
        t.start();
        return t;
    }

    private static void sleepUnchecked(long ms, int line) {
        try {
            RewindHooks.threadSleep(ms, "SchedulingChaosRtTest.java", line);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }
    }

    private static SessionResult executeSession(SessionConfig cfg, SessionBody body) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run();
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static SessionResult assertRunAndReplayMatch(
            Path rootDir,
            String label,
            SessionConfig template,
            SessionBody body
    ) throws Exception {
        Path run1Dir = rootDir.resolve(label + "-run1");
        Path run2Dir = rootDir.resolve(label + "-run2");
        Path replayDir = rootDir.resolve(label + "-replay");

        template.runDir = run1Dir;
        SessionResult r1 = executeSession(template, body);

        template.runDir = run2Dir;
        SessionResult r2 = executeSession(template, body);

        SessionConfig replayCfg = cloneForReplay(replayDir, template, run1Dir);
        SessionResult rep = executeSession(replayCfg, body);

        assertEquals(r1.status, r2.status, label + " run1 vs run2 status");
        assertEquals(r1.eventHash, r2.eventHash, label + " run1 vs run2 eventHash");
        assertEquals(r1.status, rep.status, label + " run1 vs replay status");
        assertEquals(r1.eventHash, rep.eventHash, label + " run1 vs replay eventHash");
        return r1;
    }

    private static List<CanonicalEvent> stepEventsWithOp(Path runDir, String op) throws Exception {
        List<CanonicalEvent> out = new ArrayList<>();
        for (CanonicalEvent ev : EventLog.readAll(runDir.resolve("events.jsonl"))) {
            if (ev.kind == EventKind.STEP && op.equals(ev.op)) {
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

    // ---- 1. Config & Strategy ----

    @Test
    void configDefaultsStrategyParseAndBuilders() throws Exception {
        SessionConfig defaults = new SessionConfig();
        assertFalse(defaults.spuriousWakeups);
        assertFalse(defaults.staleReads);
        assertFalse(defaults.timeoutChaos);
        assertFalse(defaults.interruptChaos);
        assertEquals(Strategy.PCT, defaults.strategy);

        assertEquals(Strategy.STARVE, Strategy.parse("starve"));
        assertEquals(Strategy.STARVE, Strategy.parse("STARVE"));
        assertEquals(Strategy.STARVE, Strategy.parse(" starve "));
        assertEquals(Strategy.STARVE, RewindScheduler.parseStrategy("starve"));

        SessionConfig builtDefaults = RewindRunner.buildConfig(Map.of());
        assertFalse(builtDefaults.spuriousWakeups);
        assertFalse(builtDefaults.staleReads);
        assertFalse(builtDefaults.timeoutChaos);
        assertFalse(builtDefaults.interruptChaos);

        SessionConfig builtAll = RewindRunner.buildConfig(Map.of(
                "strategy", "starve",
                "spuriousWakeups", true,
                "staleReads", true,
                "timeoutChaos", true,
                "interruptChaos", true
        ));
        assertEquals(Strategy.STARVE, builtAll.strategy);
        assertTrue(builtAll.spuriousWakeups);
        assertTrue(builtAll.staleReads);
        assertTrue(builtAll.timeoutChaos);
        assertTrue(builtAll.interruptChaos);

        Method buildEnv = RewindRunner.class.getDeclaredMethod("buildEnvConfig");
        buildEnv.setAccessible(true);
        SessionConfig envDefaults = (SessionConfig) buildEnv.invoke(null);
        assertFalse(envDefaults.spuriousWakeups);
        assertFalse(envDefaults.staleReads);
        assertFalse(envDefaults.timeoutChaos);
        assertFalse(envDefaults.interruptChaos);

        // Verify buildEnvConfig parses all 4 booleans + strategy=starve in a subprocess with real env vars.
        String javaExe = Path.of(System.getProperty("java.home"), "bin", "java").toString();
        ProcessBuilder pb = new ProcessBuilder(
                javaExe, "-cp", System.getProperty("java.class.path"), EnvConfigProbe.class.getName());
        pb.redirectErrorStream(true);
        Map<String, String> env = pb.environment();
        env.put("REWIND_STRATEGY", "starve");
        env.put("REWIND_SPURIOUS_WAKEUPS", "true");
        env.put("REWIND_STALE_READS", "true");
        env.put("REWIND_TIMEOUT_CHAOS", "true");
        env.put("REWIND_INTERRUPT_CHAOS", "true");
        Process p = pb.start();
        String probeOut;
        try (InputStream is = p.getInputStream()) {
            probeOut = new String(is.readAllBytes(), StandardCharsets.UTF_8).trim();
        }
        assertEquals(0, p.waitFor(), "EnvConfigProbe failed: " + probeOut);
        assertTrue(probeOut.contains("strategy=STARVE;spurious=true;stale=true;timeout=true;interrupt=true"),
                "Unexpected probe output: " + probeOut);

        String[] keys = {
                "rewind.strategy", "rewind.spuriousWakeups", "rewind.staleReads",
                "rewind.timeoutChaos", "rewind.interruptChaos"
        };
        Map<String, String> prev = saveProps(keys);
        try {
            System.setProperty("rewind.strategy", "starve");
            System.setProperty("rewind.spuriousWakeups", "true");
            System.setProperty("rewind.staleReads", "true");
            System.setProperty("rewind.timeoutChaos", "true");
            System.setProperty("rewind.interruptChaos", "true");

            SessionConfig propCfg = new SessionConfig();
            RewindScheduler.applySystemProperties(propCfg);
            assertChaosAndStarveEnabled(propCfg);

            Method extBuild = RewindExtension.class.getDeclaredMethod(
                    "buildSessionConfig", ExtensionContext.class, long.class);
            extBuild.setAccessible(true);
            ExtensionContext dummyCtx = (ExtensionContext) Proxy.newProxyInstance(
                    SchedulingChaosRtTest.class.getClassLoader(),
                    new Class<?>[]{ExtensionContext.class},
                    (proxy, method, args) -> null);
            assertChaosAndStarveEnabled((SessionConfig) extBuild.invoke(null, dummyCtx, 11L));

            Method j4Build = RewindJUnit4Rule.class.getDeclaredMethod(
                    "buildSessionConfig", String.class, String.class, long.class);
            j4Build.setAccessible(true);
            assertChaosAndStarveEnabled((SessionConfig) j4Build.invoke(null, "DummyClass", "dummyMethod", 11L));

            Method ngBuild = RewindTestNGListener.class.getDeclaredMethod(
                    "buildSessionConfig", ITestNGMethod.class, ITestResult.class, long.class);
            ngBuild.setAccessible(true);
            ITestNGMethod dummyMethod = (ITestNGMethod) Proxy.newProxyInstance(
                    SchedulingChaosRtTest.class.getClassLoader(),
                    new Class<?>[]{ITestNGMethod.class},
                    (proxy, method, args) -> null);
            ITestResult dummyResult = (ITestResult) Proxy.newProxyInstance(
                    SchedulingChaosRtTest.class.getClassLoader(),
                    new Class<?>[]{ITestResult.class},
                    (proxy, method, args) -> null);
            assertChaosAndStarveEnabled((SessionConfig) ngBuild.invoke(null, dummyMethod, dummyResult, 11L));
        } finally {
            restoreProps(prev);
        }
    }

    private static void assertChaosAndStarveEnabled(SessionConfig cfg) {
        assertEquals(Strategy.STARVE, cfg.strategy);
        assertTrue(cfg.spuriousWakeups);
        assertTrue(cfg.staleReads);
        assertTrue(cfg.timeoutChaos);
        assertTrue(cfg.interruptChaos);
    }

    // ---- 2. spuriousWakeups ----

    @Test
    void spuriousWakeupsObjectWaitCatchesIfBugAndPassesWithWhileLoop(@TempDir Path dir) throws Exception {
        SessionBody buggyWait = () -> {
            Object mon = new Object();
            boolean[] ready = {false};
            RewindThread notifier = spawnThread(() -> {
                RewindHooks.threadSleep(5, "SchedulingChaosRtTest.java", 1);
                RewindHooks.monitorEnter(mon, "SchedulingChaosRtTest.java", 2);
                try {
                    ready[0] = true;
                    RewindHooks.objectNotifyAll(mon, "SchedulingChaosRtTest.java", 3);
                } finally {
                    RewindHooks.monitorExit(mon, "SchedulingChaosRtTest.java", 4);
                }
            });
            RewindHooks.monitorEnter(mon, "SchedulingChaosRtTest.java", 5);
            try {
                if (!ready[0]) {
                    RewindHooks.objectWait(mon, "SchedulingChaosRtTest.java", 6);
                }
                assertTrue(ready[0], "Spurious wakeup exposed missing while loop");
            } finally {
                RewindHooks.monitorExit(mon, "SchedulingChaosRtTest.java", 7);
            }
            RewindHooks.threadJoin(notifier, "SchedulingChaosRtTest.java", 8);
        };

        Long failingSeed = null;
        for (long seed = 0; seed < 16; seed++) {
            SessionConfig cfg = newChaosConfig(dir.resolve("buggy-wait-" + seed), seed);
            cfg.spuriousWakeups = true;
            SessionResult res = executeSession(cfg, buggyWait);
            if (!"pass".equals(res.status)) {
                List<CanonicalEvent> evs = stepEventsWithOp(cfg.runDir, "chaos.spurious_wakeup");
                assertFalse(evs.isEmpty(), "Expected chaos.spurious_wakeup event on failing seed " + seed);
                failingSeed = seed;
                break;
            }
        }
        assertNotNull(failingSeed, "Expected spuriousWakeups to catch if (!ready) wait() bug");

        SessionConfig replayTemplate = newChaosConfig(null, failingSeed);
        replayTemplate.spuriousWakeups = true;
        SessionResult matched = assertRunAndReplayMatch(dir, "objwait-buggy", replayTemplate, buggyWait);
        assertEquals("fail", matched.status);

        SessionBody fixedWait = () -> {
            Object mon = new Object();
            boolean[] ready = {false};
            RewindThread notifier = spawnThread(() -> {
                RewindHooks.threadSleep(5, "SchedulingChaosRtTest.java", 10);
                RewindHooks.monitorEnter(mon, "SchedulingChaosRtTest.java", 11);
                try {
                    ready[0] = true;
                    RewindHooks.objectNotifyAll(mon, "SchedulingChaosRtTest.java", 12);
                } finally {
                    RewindHooks.monitorExit(mon, "SchedulingChaosRtTest.java", 13);
                }
            });
            RewindHooks.monitorEnter(mon, "SchedulingChaosRtTest.java", 14);
            try {
                while (!ready[0]) {
                    RewindHooks.objectWait(mon, "SchedulingChaosRtTest.java", 15);
                }
                assertTrue(ready[0]);
            } finally {
                RewindHooks.monitorExit(mon, "SchedulingChaosRtTest.java", 16);
            }
            RewindHooks.threadJoin(notifier, "SchedulingChaosRtTest.java", 17);
        };
        for (long seed = 0; seed < 10; seed++) {
            SessionConfig cfg = newChaosConfig(dir.resolve("fixed-wait-" + seed), seed);
            cfg.spuriousWakeups = true;
            SessionResult res = executeSession(cfg, fixedWait);
            assertEquals("pass", res.status, "Fixed while-loop must pass on seed " + seed);
        }
    }

    @Test
    void spuriousWakeupsConditionAwaitAndPark(@TempDir Path dir) throws Exception {
        SessionBody buggyCond = () -> {
            RewindReentrantLock lock = new RewindReentrantLock();
            Condition cond = lock.newCondition();
            boolean[] ready = {false};
            RewindThread signaler = spawnThread(() -> {
                RewindHooks.threadSleep(5, "SchedulingChaosRtTest.java", 20);
                lock.lock();
                try {
                    ready[0] = true;
                    cond.signalAll();
                } finally {
                    lock.unlock();
                }
            });
            lock.lock();
            try {
                if (!ready[0]) {
                    cond.await();
                }
                assertTrue(ready[0], "Spurious wakeup exposed missing while loop on Condition.await");
            } finally {
                lock.unlock();
            }
            RewindHooks.threadJoin(signaler, "SchedulingChaosRtTest.java", 21);
        };

        Long failingCondSeed = null;
        for (long seed = 0; seed < 16; seed++) {
            SessionConfig cfg = newChaosConfig(dir.resolve("buggy-cond-" + seed), seed);
            cfg.spuriousWakeups = true;
            SessionResult res = executeSession(cfg, buggyCond);
            if (!"pass".equals(res.status)) {
                assertFalse(stepEventsWithOp(cfg.runDir, "chaos.spurious_wakeup").isEmpty());
                failingCondSeed = seed;
                break;
            }
        }
        assertNotNull(failingCondSeed, "Expected spuriousWakeups to catch if (!ready) cond.await()");

        SessionConfig condTemplate = newChaosConfig(null, failingCondSeed);
        condTemplate.spuriousWakeups = true;
        assertRunAndReplayMatch(dir, "cond-buggy", condTemplate, buggyCond);

        SessionBody fixedCond = () -> {
            RewindReentrantLock lock = new RewindReentrantLock();
            Condition cond = lock.newCondition();
            boolean[] ready = {false};
            RewindThread signaler = spawnThread(() -> {
                RewindHooks.threadSleep(5, "SchedulingChaosRtTest.java", 22);
                lock.lock();
                try {
                    ready[0] = true;
                    cond.signalAll();
                } finally {
                    lock.unlock();
                }
            });
            lock.lock();
            try {
                while (!ready[0]) {
                    cond.await();
                }
                assertTrue(ready[0]);
            } finally {
                lock.unlock();
            }
            RewindHooks.threadJoin(signaler, "SchedulingChaosRtTest.java", 23);
        };
        for (long seed = 0; seed < 10; seed++) {
            SessionConfig cfg = newChaosConfig(dir.resolve("fixed-cond-" + seed), seed);
            cfg.spuriousWakeups = true;
            assertEquals("pass", executeSession(cfg, fixedCond).status);
        }

        // park() wakes early without unpark() and emits chaos.spurious_wakeup
        boolean[] sawEarlyParkWake = {false};
        SessionBody parkBody = () -> {
            boolean[] ready = {false};
            Thread mainThread = Thread.currentThread();
            RewindThread unparker = spawnThread(() -> {
                RewindHooks.threadSleep(5, "SchedulingChaosRtTest.java", 24);
                ready[0] = true;
                RewindHooks.unpark(mainThread, "SchedulingChaosRtTest.java", 25);
            });
            while (!ready[0]) {
                RewindHooks.park("SchedulingChaosRtTest.java", 26);
                if (!ready[0]) {
                    sawEarlyParkWake[0] = true;
                }
            }
            RewindHooks.threadJoin(unparker, "SchedulingChaosRtTest.java", 27);
        };
        Long parkSeed = null;
        for (long seed = 0; seed < 16; seed++) {
            sawEarlyParkWake[0] = false;
            SessionConfig cfg = newChaosConfig(dir.resolve("park-" + seed), seed);
            cfg.spuriousWakeups = true;
            SessionResult res = executeSession(cfg, parkBody);
            assertEquals("pass", res.status);
            if (sawEarlyParkWake[0]) {
                assertFalse(stepEventsWithOp(cfg.runDir, "chaos.spurious_wakeup").isEmpty());
                parkSeed = seed;
                break;
            }
        }
        assertNotNull(parkSeed, "Expected park() to wake early without unpark() under spuriousWakeups");

        SessionConfig parkTemplate = newChaosConfig(null, parkSeed);
        parkTemplate.spuriousWakeups = true;
        assertRunAndReplayMatch(dir, "park-replay", parkTemplate, parkBody);
    }

    // ---- 3. timeoutChaos ----

    @Test
    void timeoutChaosCoversAllTimedPrimitivesAndReplays(@TempDir Path dir) throws Exception {
        SessionBody timeoutSuite = () -> {
            // Holder thread keeps locks/monitors busy during timed attempts
            RewindReentrantLock contendedLock = new RewindReentrantLock();
            RewindStampedLock contendedStamped = new RewindStampedLock();
            Object holdMon = new Object();
            boolean[] stopHolders = {false};
            boolean[] locksReady = {false};

            RewindThread holder = spawnThread(() -> {
                contendedLock.lock();
                long wStamp = contendedStamped.writeLock();
                RewindHooks.monitorEnter(holdMon, "SchedulingChaosRtTest.java", 30);
                try {
                    locksReady[0] = true;
                    while (!stopHolders[0]) {
                        sleepUnchecked(2, 31);
                    }
                } finally {
                    RewindHooks.monitorExit(holdMon, "SchedulingChaosRtTest.java", 32);
                    contendedStamped.unlockWrite(wStamp);
                    contendedLock.unlock();
                }
            });
            while (!locksReady[0]) {
                RewindHooks.threadSleep(1, "SchedulingChaosRtTest.java", 33);
            }

            try {
                // 1) tryLock(t, u)
                for (int i = 0; i < 16; i++) {
                    assertFalse(contendedLock.tryLock(2, TimeUnit.MILLISECONDS));
                }

                // 2) condition.await(t, u) & awaitNanos(t)
                RewindReentrantLock ownLock = new RewindReentrantLock();
                Condition cond = ownLock.newCondition();
                ownLock.lock();
                try {
                    for (int i = 0; i < 16; i++) {
                        assertFalse(cond.await(2, TimeUnit.MILLISECONDS));
                        assertTrue(cond.awaitNanos(2_000_000L) <= 0L);
                    }
                } finally {
                    ownLock.unlock();
                }

                // 3) objectWait(t)
                Object waitMon = new Object();
                RewindHooks.monitorEnter(waitMon, "SchedulingChaosRtTest.java", 34);
                try {
                    for (int i = 0; i < 16; i++) {
                        RewindHooks.objectWait(waitMon, 2L, "SchedulingChaosRtTest.java", 35);
                    }
                } finally {
                    RewindHooks.monitorExit(waitMon, "SchedulingChaosRtTest.java", 36);
                }

                // 4) RewindArrayBlockingQueue.poll(t, u) & RewindLinkedBlockingQueue.poll(t, u)
                RewindArrayBlockingQueue<String> abq = new RewindArrayBlockingQueue<>(4);
                RewindLinkedBlockingQueue<String> lbq = new RewindLinkedBlockingQueue<>(4);
                for (int i = 0; i < 16; i++) {
                    assertNull(abq.poll(2, TimeUnit.MILLISECONDS));
                    assertNull(lbq.poll(2, TimeUnit.MILLISECONDS));
                }

                // 5) RewindHooks.futureGet(f, t, u)
                FutureTask<String> incompleteFuture = new FutureTask<>(() -> "never");
                for (int i = 0; i < 16; i++) {
                    assertThrows(TimeoutException.class,
                            () -> RewindHooks.futureGet(incompleteFuture, 2, TimeUnit.MILLISECONDS,
                                    "SchedulingChaosRtTest.java", 37));
                }

                // 6) RewindHooks.cfGet(cf, t, u) & RewindCompletableFuture.get(t, u)
                CompletableFuture<String> jdkCf = new CompletableFuture<>();
                RewindCompletableFuture<String> coopCf = new RewindCompletableFuture<>();
                for (int i = 0; i < 16; i++) {
                    assertThrows(TimeoutException.class,
                            () -> RewindHooks.cfGet(jdkCf, 2, TimeUnit.MILLISECONDS,
                                    "SchedulingChaosRtTest.java", 38));
                    assertThrows(TimeoutException.class,
                            () -> coopCf.get(2, TimeUnit.MILLISECONDS));
                }

                // 7) RewindStampedLock.tryWriteLock(t, u)
                for (int i = 0; i < 16; i++) {
                    assertEquals(0L, contendedStamped.tryWriteLock(2, TimeUnit.MILLISECONDS));
                }

                // 8) RewindExchanger.exchange(v, t, u)
                RewindExchanger<String> exchanger = new RewindExchanger<>();
                for (int i = 0; i < 16; i++) {
                    assertThrows(TimeoutException.class,
                            () -> exchanger.exchange("v", 2, TimeUnit.MILLISECONDS));
                }
            } finally {
                stopHolders[0] = true;
                RewindHooks.threadJoin(holder, "SchedulingChaosRtTest.java", 39);
            }
        };

        SessionConfig cfg = newChaosConfig(null, 42L);
        cfg.timeoutChaos = true;
        SessionResult res = assertRunAndReplayMatch(dir, "timeout-chaos", cfg, timeoutSuite);
        assertEquals("pass", res.status);

        List<CanonicalEvent> timeoutEvents = stepEventsWithOp(dir.resolve("timeout-chaos-run1"), "chaos.timeout");
        assertFalse(timeoutEvents.isEmpty(), "Expected chaos.timeout STEP events");

        Set<String> observedResources = new HashSet<>();
        for (CanonicalEvent ev : timeoutEvents) {
            observedResources.add(ev.res);
        }
        assertTrue(observedResources.stream().anyMatch(r -> r.startsWith("lock:")), "Missing lock timeoutChaos: " + observedResources);
        assertTrue(observedResources.stream().anyMatch(r -> r.startsWith("cond:")), "Missing cond timeoutChaos: " + observedResources);
        assertTrue(observedResources.stream().anyMatch(r -> r.startsWith("mon:")), "Missing mon timeoutChaos: " + observedResources);
        assertTrue(observedResources.contains("queue.poll"), "Missing queue.poll timeoutChaos: " + observedResources);
        assertTrue(observedResources.contains("future"), "Missing future timeoutChaos: " + observedResources);
        assertTrue(observedResources.contains("cf"), "Missing cf timeoutChaos: " + observedResources);
        assertTrue(timeoutEvents.stream().anyMatch(e -> "cf".equals(e.res) && "cf.await".equals(e.detail)),
                "Missing RewindCompletableFuture.get timeoutChaos");
        assertTrue(observedResources.contains("stampedLock.tryWriteLock"), "Missing stampedLock timeoutChaos: " + observedResources);
        assertTrue(observedResources.contains("exchanger.exchange"), "Missing exchanger timeoutChaos: " + observedResources);
    }

    // ---- 4. interruptChaos ----

    @Test
    void interruptChaosCoversInterruptibleOpsRespectsUninterruptibleAndReplays(@TempDir Path dir) throws Exception {
        SessionBody interruptSuite = () -> {
            int sleepInterrupted = 0;
            for (int i = 0; i < 16; i++) {
                try {
                    RewindHooks.threadSleep(1, "SchedulingChaosRtTest.java", 50);
                } catch (InterruptedException ie) {
                    sleepInterrupted++;
                }
            }
            assertTrue(sleepInterrupted > 0, "Expected chaos.interrupt on sleep");

            Object mon = new Object();
            int waitInterrupted = 0;
            RewindHooks.monitorEnter(mon, "SchedulingChaosRtTest.java", 51);
            try {
                for (int i = 0; i < 16; i++) {
                    try {
                        RewindHooks.objectWait(mon, 1L, "SchedulingChaosRtTest.java", 52);
                    } catch (InterruptedException ie) {
                        waitInterrupted++;
                    }
                }
            } finally {
                RewindHooks.monitorExit(mon, "SchedulingChaosRtTest.java", 53);
            }
            assertTrue(waitInterrupted > 0, "Expected chaos.interrupt on objectWait");

            RewindReentrantLock lock = new RewindReentrantLock();
            Condition cond = lock.newCondition();
            int condInterrupted = 0;
            lock.lock();
            try {
                for (int i = 0; i < 16; i++) {
                    try {
                        cond.await(1, TimeUnit.MILLISECONDS);
                    } catch (InterruptedException ie) {
                        condInterrupted++;
                    }
                }
            } finally {
                lock.unlock();
            }
            assertTrue(condInterrupted > 0, "Expected chaos.interrupt on Condition.await");

            // awaitUninterruptibly() must NEVER throw InterruptedException even with interruptChaos=true
            RewindReentrantLock unintLock = new RewindReentrantLock();
            Condition unintCond = unintLock.newCondition();
            boolean[] unintSignaled = {false};
            RewindThread unintSignaler = spawnThread(() -> {
                RewindHooks.onStep("Interrupt", "SchedulingChaosRtTest.java", 54, "line");
                unintLock.lock();
                try {
                    unintSignaled[0] = true;
                    unintCond.signalAll();
                } finally {
                    unintLock.unlock();
                }
            });
            unintLock.lock();
            try {
                while (!unintSignaled[0]) {
                    unintCond.awaitUninterruptibly();
                }
            } finally {
                unintLock.unlock();
            }
            RewindHooks.threadJoin(unintSignaler, "SchedulingChaosRtTest.java", 55);
            assertFalse(Thread.interrupted());

            // park() must set Thread.currentThread().isInterrupted() == true on chaos.interrupt
            int parkInterrupted = 0;
            for (int i = 0; i < 16; i++) {
                RewindHooks.parkNanos(1_000_000L, "SchedulingChaosRtTest.java", 56);
                if (Thread.currentThread().isInterrupted()) {
                    parkInterrupted++;
                    assertTrue(Thread.interrupted());
                }
            }
            assertTrue(parkInterrupted > 0, "Expected chaos.interrupt to set interrupt flag on park");

            // lockInterruptibly() & tryLock(t, u)
            RewindReentrantLock targetLock = new RewindReentrantLock();
            int lockIntCount = 0;
            int tryLockIntCount = 0;
            for (int i = 0; i < 16; i++) {
                try {
                    targetLock.lockInterruptibly();
                    targetLock.unlock();
                } catch (InterruptedException ie) {
                    lockIntCount++;
                }
                try {
                    if (targetLock.tryLock(1, TimeUnit.MILLISECONDS)) {
                        targetLock.unlock();
                    }
                } catch (InterruptedException ie) {
                    tryLockIntCount++;
                }
            }
            assertTrue(lockIntCount > 0, "Expected chaos.interrupt on lockInterruptibly");
            assertTrue(tryLockIntCount > 0, "Expected chaos.interrupt on tryLock(t, u)");
        };

        SessionConfig cfg = newChaosConfig(null, 99L);
        cfg.interruptChaos = true;
        SessionResult res = assertRunAndReplayMatch(dir, "interrupt-chaos", cfg, interruptSuite);
        assertEquals("pass", res.status);

        List<CanonicalEvent> intEvents = stepEventsWithOp(dir.resolve("interrupt-chaos-run1"), "chaos.interrupt");
        assertFalse(intEvents.isEmpty(), "Expected chaos.interrupt STEP events");
        Set<String> resSet = new HashSet<>();
        for (CanonicalEvent ev : intEvents) {
            resSet.add(ev.res);
        }
        assertTrue(resSet.contains("sleep"), "Missing sleep interruptChaos: " + resSet);
        assertTrue(resSet.stream().anyMatch(r -> r.startsWith("mon:")), "Missing mon interruptChaos: " + resSet);
        assertTrue(resSet.stream().anyMatch(r -> r.startsWith("cond:")), "Missing cond interruptChaos: " + resSet);
        assertTrue(resSet.stream().anyMatch(r -> r.startsWith("park:")), "Missing park interruptChaos: " + resSet);
        assertTrue(resSet.stream().anyMatch(r -> r.startsWith("lock:")), "Missing lock interruptChaos: " + resSet);
    }

    // ---- 5. Strategy.STARVE ----

    @Test
    void starveStrategyStarvesVictimRotatesAcrossSeedsAndReplays(@TempDir Path dir) throws Exception {
        SessionBody boundedYieldBug = () -> {
            boolean[] ready = {false};
            RewindThread worker = new RewindThread(() -> {
                for (int i = 0; i < 14; i++) {
                    RewindHooks.onStep("Starve", "Starve.java", 10, "line");
                }
                ready[0] = true;
            });
            worker.start();

            // Buggy bounded spin assuming 10 yields is enough for worker to finish
            for (int i = 0; i < 10 && !ready[0]; i++) {
                RewindHooks.onStep("Starve", "Starve.java", 20, "line");
            }
            boolean observedReady = ready[0];
            RewindHooks.threadJoin(worker, "Starve.java", 30);
            assertTrue(observedReady, "Worker was starved for >= 10 steps so bounded yield missed ready=true");
        };

        Set<String> firstThreadsSeen = new HashSet<>();
        Long failingSeed = null;
        int maxStreakSeen = 0;

        for (long seed = 0; seed < 16; seed++) {
            SessionConfig cfg = newChaosConfig(dir.resolve("starve-" + seed), seed);
            cfg.strategy = Strategy.STARVE;
            SessionResult res = executeSession(cfg, boundedYieldBug);
            List<CanonicalEvent> events = EventLog.readAll(cfg.runDir.resolve("events.jsonl"));

            // Track longest consecutive run streak per thread
            String streakTid = null;
            int curStreak = 0;
            for (CanonicalEvent ev : events) {
                if (ev.kind == EventKind.STEP && "line".equals(ev.op)) {
                    if (ev.tid.equals(streakTid)) {
                        curStreak++;
                    } else {
                        streakTid = ev.tid;
                        curStreak = 1;
                    }
                    if (curStreak > maxStreakSeen) {
                        maxStreakSeen = curStreak;
                    }
                }
            }
            for (CanonicalEvent ev : events) {
                if (ev.kind == EventKind.STEP && "line".equals(ev.op)) {
                    firstThreadsSeen.add(ev.tid);
                    break;
                }
            }
            if (!"pass".equals(res.status) && failingSeed == null) {
                failingSeed = seed;
            }
        }

        assertNotNull(failingSeed, "Strategy.STARVE must catch bounded-yield bug across seeds 0..15");
        assertTrue(maxStreakSeen >= 10, "Expected STARVE streak >= 10, got " + maxStreakSeen);
        assertTrue(firstThreadsSeen.size() >= 2,
                "Expected victim selection to rotate across seeds 0..15, saw only " + firstThreadsSeen);

        SessionConfig replayTemplate = newChaosConfig(null, failingSeed);
        replayTemplate.strategy = Strategy.STARVE;
        SessionResult matched = assertRunAndReplayMatch(dir, "starve-replay", replayTemplate, boundedYieldBug);
        assertEquals("fail", matched.status);
    }

    // ---- 6. New Primitives eventHash Replay ----

    @Test
    void stampedLockExchangerAndPipedStreamsReplayDeterministically(@TempDir Path dir) throws Exception {
        // RewindStampedLock: writeLock, readLock, tryOptimisticRead/validate, tryConvertToWriteLock/ReadLock, toString
        SessionBody stampedBody = () -> {
            RewindStampedLock sl = new RewindStampedLock();
            int[] shared = {0};

            RewindThread writer = new RewindThread(() -> {
                long s = sl.writeLock();
                try {
                    assertTrue(sl.toString().contains("[Write-locked]"));
                    shared[0] += 10;
                    long rs = sl.tryConvertToReadLock(s);
                    assertNotEquals(0L, rs);
                    assertTrue(sl.isReadLocked());
                    s = rs;
                } finally {
                    sl.unlock(s);
                }
            });

            RewindThread reader = new RewindThread(() -> {
                long opt = sl.tryOptimisticRead();
                int v = shared[0];
                if (!sl.validate(opt)) {
                    long rs = sl.readLock();
                    try {
                        assertTrue(sl.toString().contains("[Read-locks:"));
                        v = shared[0];
                        long ws = sl.tryConvertToWriteLock(rs);
                        if (ws != 0L) {
                            shared[0] = v + 1;
                            sl.unlockWrite(ws);
                            return;
                        }
                    } finally {
                        if (sl.isReadLocked()) {
                            sl.tryUnlockRead();
                        }
                    }
                }
                assertTrue(v >= 0);
            });

            writer.start();
            reader.start();
            RewindHooks.threadJoin(writer, "SchedulingChaosRtTest.java", 70);
            RewindHooks.threadJoin(reader, "SchedulingChaosRtTest.java", 71);
            assertTrue(sl.toString().contains("[Unlocked]"));
        };
        assertEquals("pass", assertRunAndReplayMatch(
                dir, "stamped-lock", newChaosConfig(null, 13L), stampedBody).status);

        // RewindExchanger: 4 threads exchanging
        SessionBody exchangerBody = () -> {
            RewindExchanger<String> ex = new RewindExchanger<>();
            String[] got = new String[4];
            RewindThread[] threads = new RewindThread[4];
            for (int i = 0; i < 4; i++) {
                final int idx = i;
                threads[i] = new RewindThread(() -> {
                    try {
                        got[idx] = ex.exchange("T" + idx, 500, TimeUnit.MILLISECONDS);
                    } catch (Exception e) {
                        throw new RuntimeException(e);
                    }
                });
                threads[i].start();
            }
            for (RewindThread t : threads) {
                RewindHooks.threadJoin(t, "SchedulingChaosRtTest.java", 72);
            }
            for (int i = 0; i < 4; i++) {
                assertNotNull(got[i]);
                assertNotEquals("T" + i, got[i]);
            }
        };
        assertEquals("pass", assertRunAndReplayMatch(
                dir, "exchanger", newChaosConfig(null, 27L), exchangerBody).status);

        // RewindPipedInputStream / RewindPipedOutputStream over small 16-byte buffer
        SessionBody pipeBody = () -> {
            RewindPipedInputStream pin = new RewindPipedInputStream(16);
            RewindPipedOutputStream pout = new RewindPipedOutputStream(pin);
            byte[] payload = new byte[128];
            for (int i = 0; i < payload.length; i++) {
                payload[i] = (byte) (i * 7 + 3);
            }
            ByteArrayOutputStream received = new ByteArrayOutputStream();

            RewindThread producer = new RewindThread(() -> {
                try {
                    for (int off = 0; off < payload.length; off += 23) {
                        int len = Math.min(23, payload.length - off);
                        pout.write(payload, off, len);
                        pout.flush();
                    }
                    pout.close();
                } catch (Exception e) {
                    throw new RuntimeException(e);
                }
            });
            RewindThread consumer = new RewindThread(() -> {
                try {
                    byte[] buf = new byte[11];
                    int n;
                    while ((n = pin.read(buf)) != -1) {
                        received.write(buf, 0, n);
                    }
                    pin.close();
                } catch (Exception e) {
                    throw new RuntimeException(e);
                }
            });
            producer.start();
            consumer.start();
            RewindHooks.threadJoin(producer, "SchedulingChaosRtTest.java", 73);
            RewindHooks.threadJoin(consumer, "SchedulingChaosRtTest.java", 74);
            assertTrue(Arrays.equals(payload, received.toByteArray()));
        };
        assertEquals("pass", assertRunAndReplayMatch(
                dir, "piped-streams", newChaosConfig(null, 31L), pipeBody).status);
    }
}
