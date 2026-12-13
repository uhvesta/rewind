package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.ConcurrentModificationException;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.OptionalInt;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;
import java.util.stream.Collectors;
import java.util.stream.IntStream;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

/**
 * F-SYNC-77: parallel streams execute pipeline and terminal operations across managed worker
 * threads, expose lost-update races and unsynchronized collection mutations, preserve exact
 * terminal results, and avoid false positives on thread-safe or properly synchronized controls.
 */
@Timeout(value = 60, unit = TimeUnit.SECONDS)
public class ParallelStreamRaceRtTest {

    private static final String FILE = "ParallelStreamRaceRtTest.java";

    @FunctionalInterface
    private interface SessionBody {
        void run() throws Throwable;
    }

    private static RewindScheduler.SessionResult runSession(
            Path runDir, long seed, RewindScheduler.Strategy strategy, SessionBody body) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.strategy = strategy;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run();
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    @Test
    void parallelStreamMapCounterSumExposesLostUpdateRace(@TempDir Path dir) throws Exception {
        boolean lostUpdate = false;
        int expectedSum = 63 * 64 / 2;

        for (long seed = 0L; seed < 30L; seed++) {
            int[] mapHits = new int[1];
            int[] sumOut = new int[1];
            RewindScheduler.SessionResult res = runSession(
                    dir.resolve("map-sum-" + seed),
                    seed,
                    RewindScheduler.Strategy.RANDOM,
                    () -> sumOut[0] = RewindHooks.intStreamParallel(IntStream.range(0, 64))
                            .map(i -> {
                                RewindHooks.onFieldAccess("StreamRace", "mapHits", false, FILE, 30);
                                int cur = mapHits[0];
                                RewindHooks.onFieldAccess("StreamRace", "mapHits", true, FILE, 31);
                                mapHits[0] = cur + 1;
                                return i;
                            })
                            .sum());

            assertEquals("pass", res.status, "seed=" + seed + " failure=" + res.failure);
            assertEquals(expectedSum, sumOut[0], "seed=" + seed + " sum");
            if (mapHits[0] < 64) {
                lostUpdate = true;
            }
        }

        assertTrue(lostUpdate, "expected at least one seed in 0..29 to observe mapHits[0] < 64");
    }

    @Test
    void parallelStreamFilterIntoArrayListAndForEachIntoHashMapExposeConcurrentMutation(@TempDir Path dir)
            throws Exception {
        // Test A: filter into unsynchronized ArrayList
        boolean sawFilterCme = false;
        for (long seed = 0L; seed < 8L && !sawFilterCme; seed++) {
            AtomicBoolean cme = new AtomicBoolean(false);
            RewindScheduler.SessionResult res = runSession(
                    dir.resolve("filter-cme-" + seed),
                    seed,
                    RewindScheduler.Strategy.RANDOM,
                    () -> {
                        List<Integer> seen = new ArrayList<>();
                        try {
                            RewindHooks.intStreamParallel(IntStream.range(0, 64))
                                    .filter(i -> {
                                        seen.add(i);
                                        return true;
                                    })
                                    .count();
                        } catch (ConcurrentModificationException e) {
                            cme.set(true);
                        }
                    });
            assertEquals("pass", res.status, "filter seed=" + seed + " failure=" + res.failure);
            if (cme.get()) {
                sawFilterCme = true;
            }
        }
        assertTrue(sawFilterCme, "Test A: parallel filter mutating ArrayList must throw ConcurrentModificationException");

        // Test B: forEach(out::add) into unsynchronized ArrayList
        boolean sawForEachListCme = false;
        for (long seed = 0L; seed < 8L && !sawForEachListCme; seed++) {
            AtomicBoolean cme = new AtomicBoolean(false);
            RewindScheduler.SessionResult res = runSession(
                    dir.resolve("foreach-list-cme-" + seed),
                    seed,
                    RewindScheduler.Strategy.RANDOM,
                    () -> {
                        List<Integer> out = new ArrayList<>();
                        try {
                            RewindHooks.intStreamParallel(IntStream.range(0, 64)).forEach(out::add);
                        } catch (ConcurrentModificationException e) {
                            cme.set(true);
                        }
                    });
            assertEquals("pass", res.status, "forEach list seed=" + seed + " failure=" + res.failure);
            if (cme.get()) {
                sawForEachListCme = true;
            }
        }
        assertTrue(sawForEachListCme, "Test B: parallel forEach(out::add) must throw ConcurrentModificationException");

        // Test C: forEach mutating unsynchronized HashMap via merge
        boolean sawForEachMapCme = false;
        for (long seed = 0L; seed < 8L && !sawForEachMapCme; seed++) {
            AtomicBoolean cme = new AtomicBoolean(false);
            RewindScheduler.SessionResult res = runSession(
                    dir.resolve("foreach-map-cme-" + seed),
                    seed,
                    RewindScheduler.Strategy.RANDOM,
                    () -> {
                        Map<Integer, Integer> m = new HashMap<>();
                        try {
                            RewindHooks.intStreamParallel(IntStream.range(0, 32))
                                    .forEach(i -> m.merge(i % 2, 1, Integer::sum));
                        } catch (ConcurrentModificationException e) {
                            cme.set(true);
                        }
                    });
            assertEquals("pass", res.status, "forEach map seed=" + seed + " failure=" + res.failure);
            if (cme.get()) {
                sawForEachMapCme = true;
            }
        }
        assertTrue(sawForEachMapCme, "Test C: parallel forEach mutating HashMap must throw ConcurrentModificationException");

        // Test D: Controls — must pass across all seeds with zero false positives
        for (long seed = 0L; seed < 8L; seed++) {
            RewindScheduler.SessionResult res = runSession(
                    dir.resolve("controls-" + seed),
                    seed,
                    RewindScheduler.Strategy.RANDOM,
                    () -> {
                        // Control 1: ConcurrentHashMap
                        ConcurrentHashMap<Integer, Integer> cm = new ConcurrentHashMap<>();
                        RewindHooks.intStreamParallel(IntStream.range(0, 64))
                                .forEach(i -> cm.merge(i % 4, 1, Integer::sum));
                        for (int b = 0; b < 4; b++) {
                            assertEquals(16, cm.get(b));
                        }

                        // Control 2: boxed().collect(Collectors.toList())
                        List<Integer> collected = RewindHooks.intStreamParallel(IntStream.range(0, 64))
                                .boxed()
                                .collect(Collectors.toList());
                        assertEquals(64, collected.size());
                        assertEquals(63, collected.get(63));

                        // Control 3: ArrayList guarded by monitorEnter/monitorExit
                        List<Integer> syncOut = new ArrayList<>();
                        RewindHooks.intStreamParallel(IntStream.range(0, 32))
                                .forEach(i -> {
                                    RewindHooks.monitorEnter(syncOut, FILE, 60);
                                    try {
                                        syncOut.add(i);
                                    } finally {
                                        RewindHooks.monitorExit(syncOut, FILE, 62);
                                    }
                                });
                        assertEquals(32, syncOut.size());

                        // Control 4: read-only Arrays.asList via readOnly::contains
                        List<Integer> readOnly = Arrays.asList(1, 3, 5, 7);
                        long matched = RewindHooks.intStreamParallel(IntStream.range(0, 16))
                                .filter(readOnly::contains)
                                .count();
                        assertEquals(4L, matched);
                    });
            assertEquals("pass", res.status, "controls seed=" + seed + " failure=" + res.failure);
        }
    }

    @Test
    void parallelStreamTerminalOperationsReturnExactResults(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionResult res = runSession(
                dir.resolve("terminals"),
                11L,
                RewindScheduler.Strategy.PCT,
                () -> {
                    // IntStream terminal operations
                    int intSum = RewindHooks.intStreamParallel(IntStream.range(0, 20)).reduce(0, Integer::sum);
                    assertEquals(190, intSum);
                    OptionalInt intOptSum = RewindHooks.intStreamParallel(IntStream.range(0, 20)).reduce(Integer::sum);
                    assertEquals(OptionalInt.of(190), intOptSum);

                    assertTrue(RewindHooks.intStreamParallel(IntStream.range(0, 20)).anyMatch(i -> i == 15));
                    assertFalse(RewindHooks.intStreamParallel(IntStream.range(0, 20)).anyMatch(i -> i == 99));

                    assertTrue(RewindHooks.intStreamParallel(IntStream.range(0, 20)).allMatch(i -> i < 20));
                    assertFalse(RewindHooks.intStreamParallel(IntStream.range(0, 20)).allMatch(i -> i < 19));

                    assertTrue(RewindHooks.intStreamParallel(IntStream.range(0, 20)).noneMatch(i -> i < 0));
                    assertFalse(RewindHooks.intStreamParallel(IntStream.range(0, 20)).noneMatch(i -> i == 0));

                    assertEquals(OptionalInt.of(5), RewindHooks.intStreamParallel(IntStream.range(5, 25)).findFirst());
                    OptionalInt intAny = RewindHooks.intStreamParallel(IntStream.range(5, 25)).findAny();
                    assertTrue(intAny.isPresent());
                    assertTrue(intAny.getAsInt() >= 5 && intAny.getAsInt() < 25);

                    int[] intArr = RewindHooks.intStreamParallel(IntStream.range(0, 10)).toArray();
                    assertArrayEquals(new int[] {0, 1, 2, 3, 4, 5, 6, 7, 8, 9}, intArr);

                    List<Integer> orderedInts = new ArrayList<>();
                    RewindHooks.intStreamParallel(IntStream.range(0, 16)).forEachOrdered(orderedInts::add);
                    assertEquals(IntStream.range(0, 16).boxed().collect(Collectors.toList()), orderedInts);

                    // Reference Stream terminal operations
                    int objSum = RewindHooks.streamParallel(IntStream.range(0, 20).boxed())
                            .reduce(0, Integer::sum);
                    assertEquals(190, objSum);
                    int objSum3 = RewindHooks.streamParallel(IntStream.range(0, 20).boxed())
                            .reduce(0, Integer::sum, Integer::sum);
                    assertEquals(190, objSum3);

                    assertTrue(RewindHooks.streamParallel(IntStream.range(0, 20).boxed()).anyMatch(i -> i == 15));
                    assertFalse(RewindHooks.streamParallel(IntStream.range(0, 20).boxed()).anyMatch(i -> i == 99));

                    assertTrue(RewindHooks.streamParallel(IntStream.range(0, 20).boxed()).allMatch(i -> i < 20));
                    assertFalse(RewindHooks.streamParallel(IntStream.range(0, 20).boxed()).allMatch(i -> i < 19));

                    assertTrue(RewindHooks.streamParallel(IntStream.range(0, 20).boxed()).noneMatch(i -> i < 0));
                    assertFalse(RewindHooks.streamParallel(IntStream.range(0, 20).boxed()).noneMatch(i -> i == 0));

                    assertEquals(
                            Optional.of(5),
                            RewindHooks.streamParallel(IntStream.range(5, 25).boxed()).findFirst());
                    Optional<Integer> objAny = RewindHooks.streamParallel(IntStream.range(5, 25).boxed()).findAny();
                    assertTrue(objAny.isPresent());
                    assertTrue(objAny.get() >= 5 && objAny.get() < 25);

                    Integer[] objArr = RewindHooks.streamParallel(IntStream.range(0, 10).boxed())
                            .toArray(Integer[]::new);
                    assertArrayEquals(new Integer[] {0, 1, 2, 3, 4, 5, 6, 7, 8, 9}, objArr);

                    List<Integer> orderedObjs = new ArrayList<>();
                    RewindHooks.streamParallel(IntStream.range(0, 16).boxed()).forEachOrdered(orderedObjs::add);
                    assertEquals(IntStream.range(0, 16).boxed().collect(Collectors.toList()), orderedObjs);
                });
        assertEquals("pass", res.status, "terminals failure=" + res.failure);
    }

    @Test
    void plainThreadUnsafeCollectionHooksExposeConcurrentMutation(@TempDir Path dir) throws Exception {
        // Case 1: unsafeCollectionAdd
        boolean sawListCme = false;
        for (long seed = 0L; seed < 16L && !sawListCme; seed++) {
            AtomicBoolean cme = new AtomicBoolean(false);
            AtomicReference<Throwable> unexpected = new AtomicReference<>();
            RewindScheduler.SessionResult res = runSession(
                    dir.resolve("plain-list-" + seed),
                    seed,
                    RewindScheduler.Strategy.RANDOM,
                    () -> {
                        List<Integer> list = new ArrayList<>();
                        Runnable task = () -> {
                            try {
                                for (int i = 0; i < 16; i++) {
                                    RewindHooks.unsafeCollectionAdd(list, i, FILE, 260);
                                }
                            } catch (ConcurrentModificationException e) {
                                cme.set(true);
                            } catch (Throwable t) {
                                unexpected.compareAndSet(null, t);
                            }
                        };
                        RewindThread t1 = new RewindThread(task, "list-w1");
                        RewindThread t2 = new RewindThread(task, "list-w2");
                        t1.start();
                        t2.start();
                        RewindHooks.threadJoin(t1, FILE, 271);
                        RewindHooks.threadJoin(t2, FILE, 272);
                    });
            assertEquals("pass", res.status, "plain-list seed=" + seed + " failure=" + res.failure);
            assertNull(unexpected.get(), "unexpected throwable: " + unexpected.get());
            if (cme.get()) {
                sawListCme = true;
            }
        }
        assertTrue(sawListCme, "unsafeCollectionAdd must expose ConcurrentModificationException across seeds 0..15");

        // Case 2: mapPut on HashMap
        boolean sawMapCme = false;
        for (long seed = 0L; seed < 16L && !sawMapCme; seed++) {
            AtomicBoolean cme = new AtomicBoolean(false);
            AtomicReference<Throwable> unexpected = new AtomicReference<>();
            RewindScheduler.SessionResult res = runSession(
                    dir.resolve("plain-map-" + seed),
                    seed,
                    RewindScheduler.Strategy.RANDOM,
                    () -> {
                        Map<Integer, Integer> hashMap = new HashMap<>();
                        RewindThread t1 = new RewindThread(() -> {
                            try {
                                for (int i = 0; i < 16; i++) {
                                    RewindHooks.mapPut(hashMap, i, i, FILE, 294);
                                }
                            } catch (ConcurrentModificationException e) {
                                cme.set(true);
                            } catch (Throwable t) {
                                unexpected.compareAndSet(null, t);
                            }
                        }, "map-w1");
                        RewindThread t2 = new RewindThread(() -> {
                            try {
                                for (int i = 0; i < 16; i++) {
                                    RewindHooks.mapPut(hashMap, 100 + i, i, FILE, 305);
                                }
                            } catch (ConcurrentModificationException e) {
                                cme.set(true);
                            } catch (Throwable t) {
                                unexpected.compareAndSet(null, t);
                            }
                        }, "map-w2");
                        t1.start();
                        t2.start();
                        RewindHooks.threadJoin(t1, FILE, 315);
                        RewindHooks.threadJoin(t2, FILE, 316);
                    });
            assertEquals("pass", res.status, "plain-map seed=" + seed + " failure=" + res.failure);
            assertNull(unexpected.get(), "unexpected throwable: " + unexpected.get());
            if (cme.get()) {
                sawMapCme = true;
            }
        }
        assertTrue(sawMapCme, "mapPut on HashMap must expose ConcurrentModificationException across seeds 0..15");

        // Case 3: unsafeStringBuilderAppend
        boolean sawSbCme = false;
        for (long seed = 0L; seed < 16L && !sawSbCme; seed++) {
            AtomicBoolean cme = new AtomicBoolean(false);
            AtomicReference<Throwable> unexpected = new AtomicReference<>();
            RewindScheduler.SessionResult res = runSession(
                    dir.resolve("plain-sb-" + seed),
                    seed,
                    RewindScheduler.Strategy.RANDOM,
                    () -> {
                        StringBuilder sb = new StringBuilder();
                        Runnable task = () -> {
                            try {
                                for (int i = 0; i < 16; i++) {
                                    RewindHooks.unsafeStringBuilderAppend(sb, 'x', FILE, 338);
                                }
                            } catch (ConcurrentModificationException e) {
                                cme.set(true);
                            } catch (Throwable t) {
                                unexpected.compareAndSet(null, t);
                            }
                        };
                        RewindThread t1 = new RewindThread(task, "sb-w1");
                        RewindThread t2 = new RewindThread(task, "sb-w2");
                        t1.start();
                        t2.start();
                        RewindHooks.threadJoin(t1, FILE, 349);
                        RewindHooks.threadJoin(t2, FILE, 350);
                    });
            assertEquals("pass", res.status, "plain-sb seed=" + seed + " failure=" + res.failure);
            assertNull(unexpected.get(), "unexpected throwable: " + unexpected.get());
            if (cme.get()) {
                sawSbCme = true;
            }
        }
        assertTrue(sawSbCme, "unsafeStringBuilderAppend must expose ConcurrentModificationException across seeds 0..15");
    }
}
