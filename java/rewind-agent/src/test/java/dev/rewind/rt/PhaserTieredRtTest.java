package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.time.Duration;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.Phaser;

import static org.junit.jupiter.api.Assertions.*;

/** Tiered (parent/child) Phaser semantics against java.util.concurrent.Phaser ground truth (A2:CON-18). */
class PhaserTieredRtTest {

    private static RewindScheduler.SessionConfig cfg(Path dir, String name, long seed, RewindScheduler.Strategy s) {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve(name);
        cfg.seed = seed;
        cfg.strategy = s;
        return cfg;
    }

    private interface Body {
        void run() throws Throwable;
    }

    private static RewindScheduler.SessionResult runSession(RewindScheduler.SessionConfig cfg, Body body)
            throws java.io.IOException {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run();
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static String describe(RewindScheduler.SessionResult res) {
        return res.status + (res.failure != null ? (": " + res.failure.kind + " " + res.failure.message) : "");
    }

    // ---- A2:CON-18: hierarchical Phaser ----

    private interface PhaserFactory {
        Phaser create(Phaser parent, int parties);
    }

    private static int phaseOf(Phaser p) {
        return p instanceof RewindPhaser ? ((RewindPhaser) p).rewindGetPhase() : p.getPhase();
    }

    /** Single-threaded tiered-phaser script; returns the observations, compared against java.util.concurrent.Phaser. */
    private static List<String> tieredPhaserScript(PhaserFactory f) {
        List<String> obs = new ArrayList<>();
        Phaser root = f.create(null, 1);
        Phaser child = f.create(root, 1);
        obs.add("root.parties=" + root.getRegisteredParties());
        obs.add("child.arrive=" + child.arrive());
        obs.add("child.arrived=" + child.getArrivedParties() + " unarrived=" + child.getUnarrivedParties());
        obs.add("root.phase=" + phaseOf(root) + " arrived=" + root.getArrivedParties());
        try {
            obs.add("child.arrive2=" + child.arrive());
        } catch (IllegalStateException e) {
            obs.add("child.arrive2=IllegalStateException");
        }
        obs.add("root.phase=" + phaseOf(root) + " arrived=" + root.getArrivedParties());
        obs.add("root.arrive=" + root.arrive());
        obs.add("root.phase=" + phaseOf(root) + " child.phase=" + phaseOf(child)
                + " child.unarrived=" + child.getUnarrivedParties() + " child.arrived=" + child.getArrivedParties());
        obs.add("child.arrive3=" + child.arrive());
        obs.add("root.arriveAndDeregister=" + root.arriveAndDeregister());
        obs.add("phase=" + phaseOf(root) + " child.awaitAdvance=" + child.awaitAdvance(1));
        // child under a plain (non-Rewind) parent
        Phaser plain = new Phaser(1);
        Phaser mixed = f.create(plain, 1);
        obs.add("mixed.arrive=" + mixed.arrive() + " plain.arrived=" + plain.getArrivedParties());
        obs.add("plain.arrive=" + plain.arrive());
        obs.add("mixed.awaitAdvance=" + mixed.awaitAdvance(0) + " mixed.phase=" + phaseOf(mixed)
                + " mixed.unarrived=" + mixed.getUnarrivedParties());
        obs.add("mixed.arrive=" + mixed.arrive() + " plain.arrived=" + plain.getArrivedParties());
        plain.forceTermination();
        obs.add("mixed.terminated=" + mixed.isTerminated());
        return obs;
    }

    @Test
    void hierarchicalPhaserMatchesJdkTieredSemantics(@TempDir Path dir) {
        List<String> truth = tieredPhaserScript((parent, parties) -> parent == null ? new Phaser(parties) : new Phaser(parent, parties));
        final List<List<String>> got = new ArrayList<>();
        RewindScheduler.SessionResult res = assertTimeoutPreemptively(Duration.ofSeconds(60), () ->
                runSession(cfg(dir, "phaser-tier", 5L, RewindScheduler.Strategy.PCT), () ->
                        got.add(tieredPhaserScript((parent, parties) -> new RewindPhaser(parent, parties)))));
        assertEquals("pass", res.status, describe(res));
        assertEquals(truth, got.get(0));
    }

    @Test
    void hierarchicalPhaserChildCannotAdvanceParentTwiceAcrossThreads(@TempDir Path dir) {
        // Two child parties loop arriveAndAwaitAdvance with a root party: every root phase must see
        // exactly one child arrival (the child's), never two.
        for (long seed = 0; seed < 6; seed++) {
            final List<Integer> rootArrivedSeen = new ArrayList<>();
            final RewindScheduler.SessionConfig c = cfg(dir, "phaser-mt-" + seed, seed, RewindScheduler.Strategy.RANDOM);
            RewindScheduler.SessionResult res = assertTimeoutPreemptively(Duration.ofSeconds(60), () ->
                    runSession(c, () -> {
                        RewindPhaser root = new RewindPhaser(1);
                        RewindPhaser child = new RewindPhaser(root, 2);
                        Runnable party = () -> {
                            for (int i = 0; i < 3; i++) {
                                child.awaitAdvance(child.arrive());
                            }
                        };
                        RewindThread a = new RewindThread(party);
                        RewindThread b = new RewindThread(party);
                        a.start();
                        b.start();
                        for (int i = 0; i < 3; i++) {
                            rootArrivedSeen.add(root.getArrivedParties());
                            assertEquals(i + 1, root.arriveAndAwaitAdvance());
                        }
                        RewindHooks.threadJoin(a, "PrimitiveSemanticsRtTest.java", 40);
                        RewindHooks.threadJoin(b, "PrimitiveSemanticsRtTest.java", 41);
                    }));
            assertEquals("pass", res.status, describe(res));
            for (int v : rootArrivedSeen) {
                assertTrue(v <= 1, "root saw " + v + " arrivals before its own: " + rootArrivedSeen);
            }
        }
    }
}
