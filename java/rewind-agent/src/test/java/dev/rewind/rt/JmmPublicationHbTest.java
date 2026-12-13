package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.util.Iterator;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ConcurrentLinkedQueue;
import java.util.concurrent.ConcurrentSkipListMap;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.Consumer;

import static org.junit.jupiter.api.Assertions.*;

/**
 * Publication edges promised by java.util.concurrent ("Memory Consistency Properties") for concurrent
 * collections and CompletableFuture. Every safe publication is paired with a must-report twin so the
 * edge can neither be missing (invented race) nor over-broad (hidden race).
 */
class JmmPublicationHbTest {
    @TempDir Path dir;

    private static final String F = "Jmm.java";

    private interface Action {
        void run() throws Exception;
    }

    private interface Observe {
        void run(Object target) throws Exception;
    }

    private static RewindScheduler.SessionConfig config(Path runDir, long seed) {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.detectRaces = true;
        cfg.seed = seed;
        return cfg;
    }

    private static RewindScheduler.SessionResult run(RewindScheduler.SessionConfig cfg, Action action) throws Exception {
        RewindScheduler scheduler = RewindScheduler.startSession(cfg);
        RewindScheduler.SessionResult result;
        try {
            action.run();
        } finally {
            result = scheduler.endSession(null);
        }
        assertEquals("pass", result.status, cfg.runDir.toString());
        return result;
    }

    private boolean raced(String name, String field, Action action) throws Exception {
        run(config(dir.resolve(name), 13L), action);
        return races(dir.resolve(name), field);
    }

    private static boolean races(Path runDir, String field) throws Exception {
        return EventLog.readAll(runDir.resolve("events.jsonl")).stream()
                .anyMatch(e -> "diag.data_race".equals(e.op) && ("pkg.Jmm#" + field).equals(e.res));
    }

    private static void write(Object target, String field) {
        RewindHooks.onFieldAccess(target, "pkg/Jmm", field, true, false, F, 1);
    }

    private static void read(Object target, String field) {
        RewindHooks.onFieldAccess(target, "pkg/Jmm", field, false, false, F, 2);
    }

    private static void sleep(long ms) {
        try {
            RewindHooks.threadSleep(ms, F, 3);
        } catch (InterruptedException e) {
            throw new AssertionError(e);
        }
    }

    /** Writer initializes target.value then publishes; main later observes and reads target.value. */
    private void checkRace(String name, Consumer<Object> publish, Observe observe, boolean race) throws Exception {
        assertEquals(race, raced(name, "value", () -> {
            Object target = new Object();
            RewindThread writer = new RewindThread(() -> {
                write(target, "value");
                publish.accept(target);
            });
            writer.start();
            RewindHooks.threadSleep(50L, F, 4);
            observe.run(target);
            read(target, "value");
            RewindHooks.threadJoin(writer, F, 5);
        }), name);
    }

    // ---- F-RTSOUND-12: concurrent collections (A2:JMM-13) ----

    @Test void chmPutThenGetPublishes() throws Exception {
        ConcurrentHashMap<String, Object> map = new ConcurrentHashMap<>();
        checkRace("chm-get", t -> RewindCollectionHooks.mapPut(map, "k", t, F, 6),
                t -> assertSame(t, RewindCollectionHooks.mapGet(map, "k", F, 7)), false);
    }

    @Test void chmObservationsOfOtherStateDoNotPublish() throws Exception {
        ConcurrentHashMap<String, Object> other = new ConcurrentHashMap<>();
        checkRace("chm-other-key", t -> RewindCollectionHooks.mapPut(other, "k", t, F, 6),
                t -> assertNull(RewindCollectionHooks.mapGet(other, "k2", F, 7)), true);

        ConcurrentHashMap<String, Object> prefilled = new ConcurrentHashMap<>();
        Object mine = new Object();
        prefilled.put("k2", mine);
        checkRace("chm-other-key-hit", t -> RewindCollectionHooks.mapPut(prefilled, "k", t, F, 6),
                t -> assertSame(mine, RewindCollectionHooks.mapGet(prefilled, "k2", F, 7)), true);

        ConcurrentHashMap<String, Object> removed = new ConcurrentHashMap<>();
        checkRace("chm-get-null", t -> {
            RewindCollectionHooks.mapPut(removed, "k", t, F, 6);
            RewindCollectionHooks.mapRemove(removed, "k", F, 6);
        }, t -> assertNull(RewindCollectionHooks.mapGet(removed, "k", F, 7)), true);

        ConcurrentHashMap<String, Object> sized = new ConcurrentHashMap<>();
        checkRace("chm-size-containsKey-false", t -> RewindCollectionHooks.mapPut(sized, "k", t, F, 6), t -> {
            assertEquals(1, RewindCollectionHooks.mapSize(sized, F, 7));
            assertFalse(RewindCollectionHooks.mapIsEmpty(sized, F, 7));
            assertFalse(RewindCollectionHooks.mapContainsKey(sized, "nope", F, 7));
        }, true);

        ConcurrentHashMap<String, Object> mapA = new ConcurrentHashMap<>();
        ConcurrentHashMap<String, Object> mapB = new ConcurrentHashMap<>();
        Object b = new Object();
        mapB.put("k", b);
        checkRace("chm-different-map", t -> RewindCollectionHooks.mapPut(mapA, "k", t, F, 6),
                t -> assertSame(b, RewindCollectionHooks.mapGet(mapB, "k", F, 7)), true);

        ConcurrentHashMap<String, Object> side = new ConcurrentHashMap<>();
        checkRace("chm-side-channel", t -> RewindCollectionHooks.mapPut(side, "k", t, F, 6), t -> { }, true);
    }

    @Test void chmOtherObservingOperationsPublish() throws Exception {
        ConcurrentHashMap<String, Object> m1 = new ConcurrentHashMap<>();
        checkRace("chm-putIfAbsent-existing", t -> RewindCollectionHooks.mapPut(m1, "k", t, F, 6),
                t -> assertSame(t, RewindCollectionHooks.mapPutIfAbsent(m1, "k", new Object(), F, 7)), false);

        ConcurrentHashMap<String, Object> m2 = new ConcurrentHashMap<>();
        checkRace("chm-computeIfAbsent-hit", t -> RewindCollectionHooks.mapPut(m2, "k", t, F, 6),
                t -> assertSame(t, RewindCollectionHooks.mapComputeIfAbsent(m2, "k", k -> new Object(), F, 7)), false);

        ConcurrentHashMap<String, Object> m3 = new ConcurrentHashMap<>();
        m3.put("k", new Object());
        checkRace("chm-replace", t -> assertNotNull(RewindCollectionHooks.mapReplace(m3, "k", t, F, 6)),
                t -> assertSame(t, RewindCollectionHooks.mapGet(m3, "k", F, 7)), false);

        ConcurrentHashMap<String, Object> m4 = new ConcurrentHashMap<>();
        checkRace("chm-remove-returning", t -> RewindCollectionHooks.mapPut(m4, "k", t, F, 6),
                t -> assertSame(t, RewindCollectionHooks.mapRemove(m4, "k", F, 7)), false);

        ConcurrentHashMap<String, Object> m5 = new ConcurrentHashMap<>();
        checkRace("chm-values-iteration", t -> RewindCollectionHooks.mapPut(m5, "k", t, F, 6), t -> {
            Iterator<Object> it = RewindCollectionHooks.iterableIterator(
                    RewindCollectionHooks.mapValues(m5, F, 7), F, 7);
            assertSame(t, it.next());
        }, false);

        ConcurrentHashMap<String, Object> m6 = new ConcurrentHashMap<>();
        checkRace("chm-forEach", t -> RewindCollectionHooks.mapPut(m6, "k", t, F, 6),
                t -> RewindCollectionHooks.mapForEach(m6, (k, v) -> assertSame(t, v), F, 7), false);

        ConcurrentHashMap<String, Object> m7 = new ConcurrentHashMap<>();
        checkRace("chm-merge-then-containsKey", t -> RewindCollectionHooks.mapMerge(m7, "k", t, (a, b) -> b, F, 6),
                t -> assertTrue(RewindCollectionHooks.mapContainsKey(m7, "k", F, 7)), false);

        ConcurrentHashMap<String, Object> m8 = new ConcurrentHashMap<>();
        checkRace("chm-compute-then-getOrDefault", t -> RewindCollectionHooks.mapCompute(m8, "k", (k, v) -> t, F, 6),
                t -> assertSame(t, RewindCollectionHooks.mapGetOrDefault(m8, "k", null, F, 7)), false);

        ConcurrentSkipListMap<String, Object> sl = new ConcurrentSkipListMap<>();
        checkRace("skiplist-get", t -> RewindCollectionHooks.mapPut(sl, "k", t, F, 6),
                t -> assertSame(t, RewindCollectionHooks.mapGet(sl, "k", F, 7)), false);
    }

    @Test void concurrentQueueAndCowListPublishElements() throws Exception {
        ConcurrentLinkedQueue<Object> q = new ConcurrentLinkedQueue<>();
        checkRace("clq-offer-poll", t -> RewindCollectionHooks.queueOffer(q, t, F, 6),
                t -> assertSame(t, RewindCollectionHooks.queuePoll(q, F, 7)), false);
        ConcurrentLinkedQueue<Object> empty = new ConcurrentLinkedQueue<>();
        checkRace("clq-poll-null", t -> {
            RewindCollectionHooks.queueOffer(empty, t, F, 6);
            RewindCollectionHooks.queuePoll(empty, F, 6);
        }, t -> assertNull(RewindCollectionHooks.queuePoll(empty, F, 7)), true);

        CopyOnWriteArrayList<Object> list = new CopyOnWriteArrayList<>();
        checkRace("cow-add-get", t -> RewindCollectionHooks.collectionAdd(list, t, F, 6),
                t -> assertSame(t, RewindCollectionHooks.listGet(list, 0, F, 7)), false);
        CopyOnWriteArrayList<Object> list2 = new CopyOnWriteArrayList<>();
        Object mine = new Object();
        list2.add(mine);
        checkRace("cow-get-other-element", t -> RewindCollectionHooks.collectionAdd(list2, t, F, 6),
                t -> assertSame(mine, RewindCollectionHooks.listGet(list2, 0, F, 7)), true);
    }

    // ---- F-RTSOUND-13: CompletableFuture (A2:JMM-16, A2:JMM-15, A2:JMM-11) ----

    /**
     * T1 writes a then completes A, T2 writes b then completes B (order chosen by virtual sleeps), an
     * optional T3 writes c and completes nothing. The thenCombine action reads {@code readField}.
     */
    private boolean combineRaces(String name, boolean aFirst, String readField, AtomicReference<String> ranOn)
            throws Exception {
        return raced(name, readField, () -> {
            Object data = new Object();
            RewindCompletableFuture<String> a = new RewindCompletableFuture<>();
            RewindCompletableFuture<String> b = new RewindCompletableFuture<>();
            CompletableFuture<String> both = a.thenCombine(b, (x, y) -> {
                read(data, readField);
                ranOn.set(Thread.currentThread().getName());
                return x + y;
            });
            RewindThread t1 = new RewindThread(() -> {
                sleep(aFirst ? 10L : 30L);
                write(data, "a");
                a.complete("A");
            }, "t1");
            RewindThread t2 = new RewindThread(() -> {
                sleep(aFirst ? 30L : 10L);
                write(data, "b");
                b.complete("B");
            }, "t2");
            RewindThread t3 = new RewindThread(() -> write(data, "c"), "t3");
            t3.start();
            t1.start();
            t2.start();
            assertEquals("AB", both.join());
            RewindHooks.threadJoin(t1, F, 8);
            RewindHooks.threadJoin(t2, F, 8);
            RewindHooks.threadJoin(t3, F, 8);
        });
    }

    @Test void thenCombineMergesBothPredecessorsInBothOrders() throws Exception {
        AtomicReference<String> ranOn = new AtomicReference<>();
        assertFalse(combineRaces("combine-ab-a", true, "a", ranOn));
        assertEquals("t2", ranOn.get());
        assertFalse(combineRaces("combine-ab-b", true, "b", ranOn));
        assertFalse(combineRaces("combine-ba-a", false, "a", ranOn));
        assertEquals("t1", ranOn.get());
        assertFalse(combineRaces("combine-ba-b", false, "b", ranOn));
        // Must-report twin: a third thread that completed nothing is not ordered before the combiner.
        assertTrue(combineRaces("combine-ab-c", true, "c", ranOn));
        assertTrue(combineRaces("combine-ba-c", false, "c", ranOn));
    }

    @Test void thenCombineReplaysWithSameEventHash() throws Exception {
        RewindScheduler.SessionConfig cfg = config(dir.resolve("combine-rec"), 29L);
        Action body = () -> {
            Object data = new Object();
            RewindCompletableFuture<String> a = new RewindCompletableFuture<>();
            RewindCompletableFuture<String> b = new RewindCompletableFuture<>();
            CompletableFuture<Void> both = a.thenAcceptBoth(b, (x, y) -> {
                read(data, "a");
                read(data, "b");
            });
            RewindThread t1 = new RewindThread(() -> {
                write(data, "a");
                a.complete("A");
            });
            RewindThread t2 = new RewindThread(() -> {
                write(data, "b");
                b.complete("B");
            });
            t1.start();
            t2.start();
            both.join();
            RewindHooks.threadJoin(t1, F, 8);
            RewindHooks.threadJoin(t2, F, 8);
        };
        RewindScheduler.SessionResult res = run(cfg, body);
        assertFalse(races(cfg.runDir, "a"));
        assertFalse(races(cfg.runDir, "b"));
        RewindScheduler.SessionConfig replay = config(dir.resolve("combine-replay"), 29L);
        replay.mode = RewindScheduler.Mode.REPLAY;
        replay.parentSchedulePath = cfg.runDir.resolve("schedule.bin");
        replay.parentEventsPath = cfg.runDir.resolve("events.jsonl");
        RewindScheduler.SessionResult replayRes = run(replay, body);
        assertEquals(res.eventHash, replayRes.eventHash);
    }

    @Test void allOfMergesEveryInput() throws Exception {
        for (String field : new String[]{"a", "b"}) {
            assertFalse(raced("allOf-" + field, field, () -> {
                Object data = new Object();
                RewindCompletableFuture<String> a = new RewindCompletableFuture<>();
                RewindCompletableFuture<String> b = new RewindCompletableFuture<>();
                CompletableFuture<Void> all = RewindHooks.cfAllOf(new CompletableFuture<?>[]{a, b});
                CompletableFuture<Void> after = all.thenRun(() -> read(data, field));
                RewindThread t1 = new RewindThread(() -> {
                    sleep(10L);
                    write(data, "a");
                    a.complete("A");
                });
                RewindThread t2 = new RewindThread(() -> {
                    sleep(30L);
                    write(data, "b");
                    b.complete("B");
                });
                t1.start();
                t2.start();
                after.join();
                RewindHooks.threadJoin(t1, F, 8);
                RewindHooks.threadJoin(t2, F, 8);
            }), field);
        }
    }

    /** Both inputs complete before main registers applyToEither; main observed neither completion. */
    private boolean eitherReadsWinner(String name, boolean readWinner) throws Exception {
        String[] field = new String[1];
        boolean raced = raced(name, "x", () -> {
            Object dataA = new Object();
            Object dataB = new Object();
            RewindCompletableFuture<String> a = new RewindCompletableFuture<>();
            RewindCompletableFuture<String> b = new RewindCompletableFuture<>();
            RewindThread t1 = new RewindThread(() -> {
                write(dataA, "x");
                a.complete("A");
            });
            RewindThread t2 = new RewindThread(() -> {
                write(dataB, "x");
                b.complete("B");
            });
            t1.start();
            t2.start();
            RewindHooks.threadSleep(50L, F, 4);
            assertTrue(a.isDone() && b.isDone());
            CompletableFuture<String> out = a.applyToEither(b, v -> {
                boolean aWon = "A".equals(v);
                read((aWon == readWinner) ? dataA : dataB, "x");
                return v;
            });
            assertTrue(out.isDone());
            RewindHooks.threadJoin(t1, F, 8);
            RewindHooks.threadJoin(t2, F, 8);
        });
        return raced;
    }

    @Test void applyToEitherOrdersOnlyTheWinner() throws Exception {
        assertFalse(eitherReadsWinner("either-winner", true));
        assertTrue(eitherReadsWinner("either-loser", false));
    }

    @Test void obtrudeValueRepublishesTheCompletionClock() throws Exception {
        assertFalse(raced("obtrude-after", "o", () -> {
            Object data = new Object();
            RewindCompletableFuture<String> cf = new RewindCompletableFuture<>();
            RewindThread t1 = new RewindThread(() -> cf.complete("v1"));
            RewindThread t2 = new RewindThread(() -> {
                sleep(20L);
                write(data, "o");
                cf.obtrudeValue("v2");
            });
            t1.start();
            t2.start();
            RewindHooks.threadSleep(50L, F, 4);
            assertEquals("v2", cf.getNow("absent"));
            read(data, "o");
            RewindHooks.threadJoin(t1, F, 8);
            RewindHooks.threadJoin(t2, F, 8);
        }));
        // Must-report twin: what the original completer wrote after completing is not ordered before readers.
        assertTrue(raced("obtrude-post-completion", "p", () -> {
            Object data = new Object();
            RewindCompletableFuture<String> cf = new RewindCompletableFuture<>();
            RewindThread t1 = new RewindThread(() -> {
                cf.complete("v1");
                write(data, "p");
            });
            RewindThread t2 = new RewindThread(() -> {
                sleep(20L);
                cf.obtrudeValue("v2");
            });
            t1.start();
            t2.start();
            RewindHooks.threadSleep(50L, F, 4);
            assertEquals("v2", cf.getNow("absent"));
            read(data, "p");
            RewindHooks.threadJoin(t1, F, 8);
            RewindHooks.threadJoin(t2, F, 8);
        }));
    }

    @Test void incompleteFutureQueriesCreateNoEdge() throws Exception {
        assertTrue(raced("incomplete-queries", "q", () -> {
            Object data = new Object();
            RewindCompletableFuture<String> cf = new RewindCompletableFuture<>();
            RewindThread t1 = new RewindThread(() -> {
                write(data, "q");
                cf.thenRun(() -> { });
            });
            t1.start();
            RewindHooks.threadSleep(50L, F, 4);
            assertFalse(cf.isDone());
            assertEquals("absent", cf.getNow("absent"));
            assertTrue(cf.getNumberOfDependents() >= 0);
            assertThrows(TimeoutException.class, () -> cf.get(0L, TimeUnit.NANOSECONDS));
            read(data, "q");
            RewindHooks.threadJoin(t1, F, 8);
        }));
    }

    @Test void registeringThreadIsOrderedBeforeTheDependentAction() throws Exception {
        assertFalse(raced("registration-edge", "r", () -> {
            Object data = new Object();
            RewindCompletableFuture<String> cf = new RewindCompletableFuture<>();
            AtomicReference<CompletableFuture<Void>> dep = new AtomicReference<>();
            RewindThread registrar = new RewindThread(() -> {
                write(data, "r");
                dep.set(cf.thenRun(() -> read(data, "r")));
            });
            RewindThread completer = new RewindThread(() -> {
                sleep(30L);
                cf.complete("v");
            });
            registrar.start();
            completer.start();
            RewindHooks.threadJoin(registrar, F, 8);
            RewindHooks.threadJoin(completer, F, 8);
        }));
    }
}
