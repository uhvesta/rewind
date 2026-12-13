package dev.rewind.rt;

import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import dev.rewind.rt.RewindScheduler.Strategy;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.io.InputStream;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.function.BooleanSupplier;

import static org.junit.jupiter.api.Assertions.*;

/**
 * Happens-before bookkeeping for plain/volatile field accesses, array accesses, atomics and VarHandle
 * fences under {@code detectRaces} / {@code staleReads} (A2:JMM-01, JMM-02, JMM-03, JMM-05, JMM-06, JMM-08).
 * Every audit ID is checked in both directions: a real race MUST be reported and a correctly
 * synchronized program MUST NOT be.
 */
class JmmMemoryAccessHbTest {
    @TempDir Path dir;

    private interface Body {
        void run() throws Exception;
    }

    /** Real memory next to the hook calls, so a test can tell what a thread actually observed. */
    static final class Box {
        int data;
        volatile boolean ready;
    }

    private static SessionResult runSession(SessionConfig cfg, Body body) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run();
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private SessionConfig config(String name, long seed) {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = dir.resolve(name);
        cfg.seed = seed;
        cfg.detectRaces = true;
        return cfg;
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

    private static boolean raceOn(Path runDir, String res) throws Exception {
        return eventsWithOp(runDir, "diag.data_race").stream().anyMatch(e -> res.equals(e.res));
    }

    // ---- A2:JMM-01: volatile HB and race metadata must be committed after the last yield ----

    private static final class MpOutcome {
        boolean observedReady;
        boolean writerParkedInReadyHook;
        boolean readerInReadyHookWhenWritten;
    }

    private static Body volatileMessagePassing(MpOutcome out) {
        return () -> {
            Box box = new Box();
            AtomicBoolean t1InReadyHook = new AtomicBoolean();
            AtomicBoolean t2InReadyHook = new AtomicBoolean();
            RewindThread writer = new RewindThread(() -> {
                RewindHooks.onFieldAccess(box, "pkg/Box", "data", true, false, "Box.java", 1);
                box.data = 42;
                t1InReadyHook.set(true);
                RewindHooks.onFieldAccess(box, "pkg/Box", "ready", true, true, "Box.java", 2);
                t1InReadyHook.set(false);
                out.readerInReadyHookWhenWritten = t2InReadyHook.get();
                box.ready = true;
            });
            RewindThread reader = new RewindThread(() -> {
                t2InReadyHook.set(true);
                RewindHooks.onFieldAccess(box, "pkg/Box", "ready", false, true, "Box.java", 3);
                t2InReadyHook.set(false);
                boolean r = box.ready;
                out.observedReady = r;
                out.writerParkedInReadyHook = t1InReadyHook.get();
                RewindHooks.onFieldAccess(box, "pkg/Box", "data", false, false, "Box.java", 4);
                int d = box.data;
                if (r && d != 42) {
                    throw new AssertionError("published data not visible");
                }
            });
            writer.start();
            reader.start();
            RewindHooks.threadJoin(writer, "Box.java", 5);
            RewindHooks.threadJoin(reader, "Box.java", 6);
        };
    }

    @Test
    void volatileHbIsCommittedAtomicallyWithTheRealAccess() throws Exception {
        int readTrue = 0;
        int readFalse = 0;
        int falseWhileWriterParked = 0;
        int trueAfterReaderParked = 0;
        for (long seed = 1; seed <= 60; seed++) {
            for (Strategy strategy : new Strategy[]{Strategy.RANDOM, Strategy.PCT}) {
                String name = "mp-" + strategy + "-" + seed;
                SessionConfig cfg = config(name, seed);
                cfg.strategy = strategy;
                MpOutcome out = new MpOutcome();
                SessionResult res = runSession(cfg, volatileMessagePassing(out));
                assertEquals("pass", res.status, name);
                boolean race = raceOn(cfg.runDir, "pkg.Box#data");
                if (out.observedReady) {
                    readTrue++;
                    if (out.readerInReadyHookWhenWritten) trueAfterReaderParked++;
                    assertFalse(race, name + ": reader observed ready==true, so data is published (no race)");
                } else {
                    readFalse++;
                    if (out.writerParkedInReadyHook) falseWhileWriterParked++;
                    assertTrue(race, name + ": reader observed ready==false and read data unsynchronized (race)");
                }
            }
        }
        assertTrue(readTrue > 0 && readFalse > 0, "both outcomes must occur: true=" + readTrue + " false=" + readFalse);
        assertTrue(falseWhileWriterParked > 0,
                "the 'reader saw false while writer was parked inside its volatile-write hook' interleaving was never exercised");
        assertTrue(trueAfterReaderParked > 0,
                "the 'writer published while reader was parked inside its volatile-read hook' interleaving was never exercised");
    }

    @Test
    void volatileMessagePassingReplaysToTheSameEventHash() throws Exception {
        SessionConfig cfg = config("mp-replay-orig", 7L);
        cfg.strategy = Strategy.RANDOM;
        SessionResult res = runSession(cfg, volatileMessagePassing(new MpOutcome()));
        assertEquals("pass", res.status);
        SessionConfig replay = new SessionConfig();
        replay.runDir = dir.resolve("mp-replay");
        replay.mode = Mode.REPLAY;
        replay.seed = cfg.seed;
        replay.strategy = cfg.strategy;
        replay.detectRaces = true;
        replay.parentSchedulePath = cfg.runDir.resolve("schedule.bin");
        replay.parentEventsPath = cfg.runDir.resolve("events.jsonl");
        SessionResult replayRes = runSession(replay, volatileMessagePassing(new MpOutcome()));
        assertEquals("pass", replayRes.status);
        assertEquals(res.eventHash, replayRes.eventHash);
        assertEquals(eventsWithOp(cfg.runDir, "diag.data_race").size(),
                eventsWithOp(replay.runDir, "diag.data_race").size());
    }

    // ---- A2:JMM-02: an out-of-bounds array index is never an access ----

    private boolean arrayRace(String name, int index) throws Exception {
        int[] arr = new int[2];
        SessionConfig cfg = config(name, 3L);
        SessionResult res = runSession(cfg, () -> {
            RewindThread writer = new RewindThread(() -> {
                RewindHooks.beforeArrayWrite(arr, index, "Arr.java:1");
                try {
                    arr[index] = 1;
                } catch (ArrayIndexOutOfBoundsException expected) {
                    // The store never happened.
                }
            });
            writer.start();
            RewindHooks.threadSleep(50L, "Arr.java", 2);
            RewindHooks.beforeArrayRead(arr, index, "Arr.java:3");
            try {
                int ignored = arr[index];
            } catch (ArrayIndexOutOfBoundsException expected) {
                // The load never happened.
            }
            RewindHooks.threadJoin(writer, "Arr.java", 4);
        });
        assertEquals("pass", res.status, name);
        return !eventsWithOp(cfg.runDir, "diag.data_race").isEmpty();
    }

    @Test
    void outOfBoundsArrayIndexRecordsNoRaceButInBoundsDoes() throws Exception {
        assertTrue(arrayRace("arr-in-bounds", 1), "unsynchronized write/read of arr[1] is a race");
        assertFalse(arrayRace("arr-oob-high", 5), "arr[5] throws: no access, no race");
        assertFalse(arrayRace("arr-oob-negative", -1), "arr[-1] throws: no access, no race");
    }

    // ---- A2:JMM-03 / JMM-05 / JMM-06: atomics under detectRaces alone, with access-mode semantics ----

    private static final String ATOMIC_INT = "java/util/concurrent/atomic/AtomicInteger";

    /** An atomic call as the transformer emits it: pre-access yield, the real op, then the non-yielding commit. */
    private static boolean atomicOp(Object atomic, String method, BooleanSupplier realOp) {
        RewindHooks.onAtomicAccess(ATOMIC_INT, method, "Atomic.java", 1);
        boolean succeeded = realOp.getAsBoolean();
        RewindHooks.onAtomicAfter(atomic, method, succeeded);
        return succeeded;
    }

    /**
     * Writer writes plain data and then performs {@code publishOp}; it runs to completion while the main
     * thread sleeps (no join, so only the atomic can order it). Main then performs {@code observeOp} and
     * reads the data.
     */
    private void checkAtomic(String name, AtomicInteger atomic, String publishMethod, BooleanSupplier publishOp,
                             String observeMethod, BooleanSupplier observeOp, boolean expectRace) throws Exception {
        int initial = atomic.get();
        checkAtomic(name, false, atomic, publishMethod, publishOp, observeMethod, observeOp, expectRace);
        // The access-mode table must not depend on stale-read injection either (JMM-05/06 independent of JMM-03).
        atomic.set(initial);
        checkAtomic(name + "-sr", true, atomic, publishMethod, publishOp, observeMethod, observeOp, expectRace);
    }

    private void checkAtomic(String name, boolean staleReads, AtomicInteger atomic, String publishMethod,
                             BooleanSupplier publishOp, String observeMethod, BooleanSupplier observeOp,
                             boolean expectRace) throws Exception {
        Object target = new Object();
        AtomicBoolean writerDone = new AtomicBoolean();
        SessionConfig cfg = config(name, 11L);
        cfg.staleReads = staleReads;
        SessionResult res = runSession(cfg, () -> {
            RewindThread writer = new RewindThread(() -> {
                RewindHooks.onFieldAccess(target, "pkg/Atomic", "data", true, false, "Atomic.java", 2);
                if (publishMethod != null) {
                    atomicOp(atomic, publishMethod, publishOp);
                }
                writerDone.set(true);
            });
            writer.start();
            RewindHooks.threadSleep(50L, "Atomic.java", 3);
            assertTrue(writerDone.get(), name + ": writer must have finished before the observation");
            atomicOp(atomic, observeMethod, observeOp);
            RewindHooks.onFieldAccess(target, "pkg/Atomic", "data", false, false, "Atomic.java", 4);
            RewindHooks.threadJoin(writer, "Atomic.java", 5);
        });
        assertEquals("pass", res.status, name);
        assertEquals(expectRace, raceOn(cfg.runDir, "pkg.Atomic#data"), name);
    }

    @Test
    void atomicPublicationCreatesAnEdgeUnderDetectRacesAlone() throws Exception {
        // JMM-03: staleReads is off; a set()/get() publication is correctly synchronized.
        AtomicBoolean flag = new AtomicBoolean();
        Object target = new Object();
        SessionConfig cfg = config("atomic-bool-publish", 5L);
        assertFalse(cfg.staleReads);
        boolean[] observed = new boolean[1];
        SessionResult res = runSession(cfg, () -> {
            RewindThread writer = new RewindThread(() -> {
                RewindHooks.onFieldAccess(target, "pkg/Atomic", "data", true, false, "Atomic.java", 2);
                atomicOp(flag, "set", () -> {
                    flag.set(true);
                    return true;
                });
            });
            writer.start();
            RewindHooks.threadSleep(50L, "Atomic.java", 3);
            atomicOp(flag, "get", () -> {
                observed[0] = flag.get();
                return true;
            });
            RewindHooks.onFieldAccess(target, "pkg/Atomic", "data", false, false, "Atomic.java", 4);
            RewindHooks.threadJoin(writer, "Atomic.java", 5);
        });
        assertEquals("pass", res.status);
        assertTrue(observed[0]);
        assertFalse(raceOn(cfg.runDir, "pkg.Atomic#data"), "AtomicBoolean.set/get publication is not a race");

        // ... and without the publication the same read is a race.
        AtomicInteger a = new AtomicInteger();
        checkAtomic("atomic-no-publish", a, null, null, "get", () -> a.get() >= 0, true);
    }

    @Test
    void transformedAtomicBooleanPublicationIsNotARaceUnderDetectRacesAlone() throws Exception {
        // JMM-03 transformer side: onAtomicAfter must be emitted without -Drewind.staleReads.
        assertFalse(Boolean.getBoolean("rewind.staleReads"));
        Class<?> target = loadTransformed("dev.rewind.testtarget.JmmAtomicTarget");
        for (long seed = 1; seed <= 5; seed++) {
            SessionConfig cfg = config("asm-atomic-publish-" + seed, seed);
            Object[] observed = new Object[1];
            SessionResult res = runSession(cfg,
                    () -> observed[0] = target.getMethod("atomicBooleanPublication").invoke(null));
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
            assertEquals(Boolean.TRUE, observed[0]);
            assertTrue(eventsWithOp(cfg.runDir, "diag.data_race").isEmpty(),
                    "AtomicBoolean.set(true)/get() publication reported as a race (seed " + seed + ")");
        }
    }

    @Test
    void transformedCompareAndExchangeReleasesOnlyOnSuccess() throws Exception {
        // JMM-05 transformer side, without staleReads (COMPUTE_MAXS writer must fall back to COMPUTE_FRAMES).
        Class<?> target = loadTransformed("dev.rewind.testtarget.JmmAtomicTarget");
        for (int expected : new int[]{0, 99}) {
            SessionConfig cfg = config("asm-cae-" + expected, 3L);
            Object[] witness = new Object[1];
            SessionResult res = runSession(cfg,
                    () -> witness[0] = target.getMethod("exchangePublication", int.class).invoke(null, expected));
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
            assertEquals(0, witness[0]);
            boolean race = !eventsWithOp(cfg.runDir, "diag.data_race").isEmpty();
            assertEquals(expected != 0, race, "compareAndExchange(" + expected + ", 1) on 0: race iff it failed");
        }
    }

    @Test
    void failedCompareAndExchangeDoesNotRelease() throws Exception {
        // JMM-05: a failed compareAndExchange writes nothing and must not publish the caller's clock.
        AtomicInteger failed = new AtomicInteger();
        checkAtomic("cae-failed", failed,
                "compareAndExchange", () -> failed.compareAndExchange(99, 1) == 99,
                "get", () -> failed.get() >= 0, true);
        AtomicInteger succeeded = new AtomicInteger();
        checkAtomic("cae-succeeded", succeeded,
                "compareAndExchange", () -> succeeded.compareAndExchange(0, 1) == 0,
                "get", () -> succeeded.get() == 1, false);
        AtomicInteger casFailed = new AtomicInteger();
        checkAtomic("cas-failed", casFailed,
                "compareAndSet", () -> casFailed.compareAndSet(99, 1),
                "get", () -> casFailed.get() >= 0, true);
    }

    @SuppressWarnings("deprecation")
    @Test
    void plainAndOpaqueAtomicModesCreateNoEdge() throws Exception {
        // JMM-06: plain/opaque accesses and plain weak CAS do not synchronize.
        AtomicInteger plain = new AtomicInteger();
        checkAtomic("set-get-plain", plain,
                "setPlain", () -> { plain.setPlain(1); return true; },
                "getPlain", () -> plain.getPlain() == 1, true);
        AtomicInteger opaque = new AtomicInteger();
        checkAtomic("set-get-opaque", opaque,
                "setOpaque", () -> { opaque.setOpaque(1); return true; },
                "getOpaque", () -> opaque.getOpaque() == 1, true);
        AtomicInteger weakPlain = new AtomicInteger();
        checkAtomic("weak-cas-plain", weakPlain,
                "weakCompareAndSetPlain", () -> { while (!weakPlain.weakCompareAndSetPlain(0, 1)) { } return true; },
                "getAcquire", () -> weakPlain.getAcquire() == 1, true);
        AtomicInteger weakLegacy = new AtomicInteger();
        checkAtomic("weak-cas-legacy", weakLegacy,
                "weakCompareAndSet", () -> { while (!weakLegacy.weakCompareAndSet(0, 1)) { } return true; },
                "get", () -> weakLegacy.get() == 1, true);
    }

    @Test
    void releaseAcquireAndVolatileAtomicModesCreateAnEdge() throws Exception {
        // JMM-06 negative side: correctly synchronized publications are not races.
        AtomicInteger relAcq = new AtomicInteger();
        checkAtomic("set-release-get-acquire", relAcq,
                "setRelease", () -> { relAcq.setRelease(1); return true; },
                "getAcquire", () -> relAcq.getAcquire() == 1, false);
        AtomicInteger lazy = new AtomicInteger();
        checkAtomic("lazy-set-get", lazy,
                "lazySet", () -> { lazy.lazySet(1); return true; },
                "get", () -> lazy.get() == 1, false);
        AtomicInteger rmw = new AtomicInteger();
        checkAtomic("get-and-add-get", rmw,
                "getAndAdd", () -> rmw.getAndAdd(1) == 0,
                "get", () -> rmw.get() == 1, false);
        AtomicInteger cas = new AtomicInteger();
        checkAtomic("cas-then-increment", cas,
                "compareAndSet", () -> cas.compareAndSet(0, 1),
                "incrementAndGet", () -> cas.incrementAndGet() == 2, false);
        AtomicInteger weakVolatile = new AtomicInteger();
        checkAtomic("weak-cas-volatile-then-cas", weakVolatile,
                "weakCompareAndSetVolatile", () -> { while (!weakVolatile.weakCompareAndSetVolatile(0, 1)) { } return true; },
                "compareAndSet", () -> weakVolatile.compareAndSet(1, 2), false);
    }

    @Test
    void oneSidedAtomicModesOnlyTransferInTheirDirection() throws Exception {
        // JMM-06: a release-only op must not import another thread's history ...
        AtomicInteger releaseOnly = new AtomicInteger();
        checkAtomic("release-only-reader", releaseOnly,
                "set", () -> { releaseOnly.set(1); return true; },
                "compareAndExchangeRelease", () -> releaseOnly.compareAndExchangeRelease(1, 2) == 1, true);
        AtomicInteger weakRelease = new AtomicInteger();
        checkAtomic("weak-release-reader", weakRelease,
                "set", () -> { weakRelease.set(1); return true; },
                "weakCompareAndSetRelease", () -> { while (!weakRelease.weakCompareAndSetRelease(1, 2)) { } return true; },
                true);
        // ... and an acquire-only op must not publish the caller's history.
        AtomicInteger acquireOnly = new AtomicInteger();
        checkAtomic("acquire-only-writer", acquireOnly,
                "compareAndExchangeAcquire", () -> acquireOnly.compareAndExchangeAcquire(0, 1) == 0,
                "get", () -> acquireOnly.get() == 1, true);
        // The matching one-sided pairs do synchronize.
        AtomicInteger releaseThenAcquire = new AtomicInteger();
        checkAtomic("release-cae-then-acquire", releaseThenAcquire,
                "compareAndExchangeRelease", () -> releaseThenAcquire.compareAndExchangeRelease(0, 1) == 0,
                "compareAndExchangeAcquire", () -> releaseThenAcquire.compareAndExchangeAcquire(1, 2) == 1, false);
    }

    // ---- A2:JMM-08: fences order the calling thread's accesses; they do not synchronize threads ----

    private boolean fenceRace(String name, boolean volatileFlag) throws Exception {
        Object target = new Object();
        Object flag = new Object();
        SessionConfig cfg = config(name, 9L);
        SessionResult res = runSession(cfg, () -> {
            RewindThread writer = new RewindThread(() -> {
                RewindHooks.onFieldAccess(target, "pkg/Fence", "data", true, false, "Fence.java", 1);
                RewindHooks.varHandleFence("releaseFence", "Fence.java", 2);
                if (volatileFlag) {
                    RewindHooks.onFieldAccess(flag, "pkg/Fence", "flag", true, true, "Fence.java", 3);
                }
                // Stay alive across the reader's acquireFence so the fence is not skipped as single-threaded.
                try {
                    RewindHooks.threadSleep(100L, "Fence.java", 9);
                } catch (InterruptedException e) {
                    throw new AssertionError(e);
                }
            });
            writer.start();
            RewindHooks.threadSleep(50L, "Fence.java", 4);
            if (volatileFlag) {
                RewindHooks.onFieldAccess(flag, "pkg/Fence", "flag", false, true, "Fence.java", 5);
            }
            RewindHooks.varHandleFence("acquireFence", "Fence.java", 6);
            RewindHooks.onFieldAccess(target, "pkg/Fence", "data", false, false, "Fence.java", 7);
            RewindHooks.threadJoin(writer, "Fence.java", 8);
        });
        assertEquals("pass", res.status, name);
        return raceOn(cfg.runDir, "pkg.Fence#data");
    }

    @Test
    void fencesDoNotSynchronizeUnrelatedThreads() throws Exception {
        assertTrue(fenceRace("fence-only", false),
                "releaseFence in one thread and acquireFence in another create no happens-before edge");
        assertFalse(fenceRace("fence-plus-volatile", true),
                "a volatile write/read around the fences is a real publication");
    }

    @Test
    void acquireFenceKeepsStaleHistoryOfUnrelatedFields() throws Exception {
        int staleReads = 0;
        for (long seed = 1; seed <= 20; seed++) {
            Object holder = new Object();
            int[] x = new int[1];
            SessionConfig cfg = config("fence-stale-" + seed, seed);
            cfg.staleReads = true;
            SessionResult res = runSession(cfg, () -> {
                RewindThread writer = new RewindThread(() -> {
                    RewindHooks.recordNonVolatileWrite(holder, "pkg/Fence", "x", 0, 1, "Fence.java", 10);
                    x[0] = 1;
                    RewindHooks.varHandleFence("releaseFence", "Fence.java", 11);
                });
                writer.start();
                RewindHooks.threadSleep(50L, "Fence.java", 12);
                RewindHooks.varHandleFence("acquireFence", "Fence.java", 13);
                int v = RewindHooks.maybeStaleReadInt(holder, "pkg/Fence", "x", x[0], "Fence.java", 14);
                assertTrue(v == 0 || v == 1);
                RewindHooks.threadJoin(writer, "Fence.java", 15);
            });
            assertEquals("pass", res.status);
            staleReads += eventsWithOp(cfg.runDir, "chaos.stale_read").size();
        }
        assertTrue(staleReads > 0,
                "an unsynchronized read of x after an acquireFence may still observe the pre-write value");
    }

    // ---- helpers ----

    private static Class<?> loadTransformed(String className) throws Exception {
        RewindClassTransformer transformer = new RewindClassTransformer();
        ClassLoader parent = JmmMemoryAccessHbTest.class.getClassLoader();
        ClassLoader loader = new ClassLoader(parent) {
            @Override
            protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
                if (name.startsWith(className)) {
                    Class<?> existing = findLoadedClass(name);
                    if (existing != null) {
                        return existing;
                    }
                    String internalName = name.replace('.', '/');
                    try (InputStream in = parent.getResourceAsStream(internalName + ".class")) {
                        if (in == null) {
                            throw new ClassNotFoundException(name);
                        }
                        byte[] raw = in.readAllBytes();
                        byte[] transformed = transformer.transform(null, parent, internalName, null, null, raw);
                        byte[] toDefine = transformed != null ? transformed : raw;
                        Class<?> defined = defineClass(name, toDefine, 0, toDefine.length);
                        if (resolve) {
                            resolveClass(defined);
                        }
                        return defined;
                    } catch (ClassNotFoundException e) {
                        throw e;
                    } catch (Exception e) {
                        throw new ClassNotFoundException(name, e);
                    }
                }
                return super.loadClass(name, resolve);
            }
        };
        return Class.forName(className, true, loader);
    }
}
