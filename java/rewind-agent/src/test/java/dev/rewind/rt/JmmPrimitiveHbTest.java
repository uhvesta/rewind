package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.BrokenBarrierException;
import java.util.concurrent.Delayed;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.function.Supplier;

import static org.junit.jupiter.api.Assertions.*;

/**
 * A2:JMM-11. The runtime's java.util.concurrent replacements guard their own state with an internal
 * RewindReentrantLock. That lock must not create happens-before edges: only the edges the JDK promises
 * ("Memory Consistency Properties") may hide a race. Every primitive gets a must-report case (an operation
 * the JDK gives no edge for, such as getCount(), size(), a poll() that returns null or a timed-out await)
 * and a must-not-report case (the real synchronization).
 */
class JmmPrimitiveHbTest {
    @TempDir Path dir;

    private interface Action {
        void run() throws Exception;
    }

    private interface Body {
        void run(Object target) throws Exception;
    }

    private final List<String> wrong = new ArrayList<>();

    static void write(Object target, int line) {
        RewindHooks.onFieldAccess(target, "pkg/Jmm", "value", true, false, "Jmm.java", line);
    }

    static void read(Object target, int line) {
        RewindHooks.onFieldAccess(target, "pkg/Jmm", "value", false, false, "Jmm.java", line);
    }

    static void sleep(long ms) throws InterruptedException {
        RewindHooks.threadSleep(ms, "Jmm.java", 99);
    }

    static RewindThread spawn(Action a) {
        RewindThread t = new RewindThread(() -> {
            try {
                a.run();
            } catch (RuntimeException | Error e) {
                throw e;
            } catch (Exception e) {
                throw new RuntimeException(e);
            }
        });
        t.start();
        return t;
    }

    static void join(Thread t) throws InterruptedException {
        RewindHooks.threadJoin(t, "Jmm.java", 98);
    }

    private RewindScheduler.SessionConfig config(String name) {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve(name);
        cfg.detectRaces = true;
        cfg.seed = 13L;
        return cfg;
    }

    private RewindScheduler.SessionResult run(RewindScheduler.SessionConfig cfg, Body body) throws Exception {
        RewindScheduler scheduler = RewindScheduler.startSession(cfg);
        RewindScheduler.SessionResult result;
        try {
            body.run(new Object());
        } finally {
            result = scheduler.endSession(null);
        }
        assertEquals("pass", result.status, cfg.runDir.getFileName().toString());
        return result;
    }

    private boolean raced(String name) throws Exception {
        return EventLog.readAll(dir.resolve(name).resolve("events.jsonl")).stream()
                .anyMatch(e -> "diag.data_race".equals(e.op) && "pkg.Jmm#value".equals(e.res));
    }

    /** Runs body in a race-detecting session and records a mismatch instead of failing at once. */
    private void check(String name, boolean race, Body body) throws Exception {
        run(config(name), body);
        boolean actual = raced(name);
        if (actual != race) {
            wrong.add(name + (race ? ": race NOT reported (invented happens-before)" : ": race reported (missing happens-before)"));
        }
    }

    /** Writer thread writes, then publishes; main sleeps (virtual), observes, then reads. */
    private void checkRace(String name, Action publish, Action observe, boolean race) throws Exception {
        check(name, race, target -> {
            RewindThread writer = spawn(() -> {
                write(target, 1);
                publish.run();
            });
            sleep(50L);
            observe.run();
            read(target, 2);
            join(writer);
        });
    }

    private void assertNoMismatch() {
        assertTrue(wrong.isEmpty(), String.join("\n", wrong));
    }

    // ---------------------------------------------------------------- latch / barrier / phaser / exchanger

    @Test void countDownLatch() throws Exception {
        RewindCountDownLatch l1 = new RewindCountDownLatch(2);
        checkRace("latchGetCount", l1::countDown, () -> assertEquals(1L, l1.getCount()), true);
        RewindCountDownLatch l2 = new RewindCountDownLatch(2);
        checkRace("latchTimedOut", l2::countDown,
                () -> assertFalse(l2.await(10L, TimeUnit.MILLISECONDS)), true);
        RewindCountDownLatch l3 = new RewindCountDownLatch(1);
        checkRace("latchAwait", l3::countDown, l3::await, false);
        RewindCountDownLatch l4 = new RewindCountDownLatch(1);
        checkRace("latchTimedAwait", l4::countDown,
                () -> assertTrue(l4.await(10L, TimeUnit.MILLISECONDS)), false);
        // Two counters: both countDowns release into the latch (accumulated, not last-writer-wins).
        RewindCountDownLatch l5 = new RewindCountDownLatch(2);
        check("latchTwoCounters", false, target -> {
            RewindThread a = spawn(() -> {
                write(target, 1);
                l5.countDown();
            });
            RewindThread b = spawn(l5::countDown);
            l5.await();
            read(target, 2);
            join(a);
            join(b);
        });
        assertNoMismatch();
    }

    @Test void cyclicBarrier() throws Exception {
        RewindCyclicBarrier b1 = new RewindCyclicBarrier(2);
        check("barrierNumberWaiting", true, target -> {
            RewindThread w = spawn(() -> {
                write(target, 1);
                b1.await();
            });
            sleep(50L);
            assertEquals(1, b1.getNumberWaiting());
            read(target, 2);
            b1.await();
            join(w);
        });
        RewindCyclicBarrier b2 = new RewindCyclicBarrier(2);
        check("barrierTimedOut", true, target -> {
            RewindThread w = spawn(() -> {
                write(target, 1);
                try {
                    b2.await(10L, TimeUnit.MILLISECONDS);
                    fail("barrier should time out");
                } catch (TimeoutException expected) {
                }
            });
            sleep(50L);
            assertThrows(BrokenBarrierException.class, b2::await);
            read(target, 2);
            join(w);
        });
        RewindCyclicBarrier b3 = new RewindCyclicBarrier(2);
        checkRace("barrierTrip", b3::await, b3::await, false);
        // The barrier action runs on the tripping thread (main, last to arrive); its effects
        // happen-before the other party's return.
        Object actionTarget = new Object();
        RewindCyclicBarrier b4 = new RewindCyclicBarrier(2, () -> write(actionTarget, 3));
        check("barrierAction", false, target -> {
            RewindThread w = spawn(() -> {
                b4.await();
                read(actionTarget, 4);
            });
            sleep(50L);
            b4.await();
            join(w);
        });
        assertNoMismatch();
    }

    @Test void phaser() throws Exception {
        RewindPhaser p1 = new RewindPhaser(2);
        checkRace("phaserArrivedParties", p1::arrive, () -> assertEquals(1, p1.getArrivedParties()), true);
        RewindPhaser p2 = new RewindPhaser(2);
        checkRace("phaserArriveAndAwait", p2::arrive, () -> assertEquals(1, p2.arriveAndAwaitAdvance()), false);
        RewindPhaser p3 = new RewindPhaser(2);
        checkRace("phaserAwaitAdvance", p3::arriveAndAwaitAdvance,
                () -> assertEquals(1, p3.awaitAdvance(p3.arrive())), false);
        RewindPhaser p4 = new RewindPhaser(2);
        checkRace("phaserTimedOut", p4::arrive, () -> assertThrows(TimeoutException.class,
                () -> p4.awaitAdvanceInterruptibly(0, 10L, TimeUnit.MILLISECONDS)), true);
        assertNoMismatch();
    }

    @Test void exchanger() throws Exception {
        RewindExchanger<String> e1 = new RewindExchanger<>();
        checkRace("exchangeWaiterPublishes", () -> e1.exchange("a"), () -> assertEquals("a", e1.exchange("b")), false);
        RewindExchanger<String> e2 = new RewindExchanger<>();
        check("exchangeArriverPublishes", false, target -> {
            RewindThread w = spawn(() -> {
                assertEquals("b", e2.exchange("a"));
                read(target, 2);
            });
            sleep(50L);
            write(target, 1);
            e2.exchange("b");
            join(w);
        });
        RewindExchanger<String> e3 = new RewindExchanger<>();
        checkRace("exchangeTimedOut", () -> {
            try {
                e3.exchange("a", 10L, TimeUnit.MILLISECONDS);
                fail("exchange should time out");
            } catch (TimeoutException expected) {
            }
        }, () -> assertThrows(TimeoutException.class, () -> e3.exchange("b", 0L, TimeUnit.MILLISECONDS)), true);
        assertNoMismatch();
    }

    // ---------------------------------------------------------------- queues

    static final class Item implements Delayed {
        final String name;

        Item(String name) {
            this.name = name;
        }

        @Override public long getDelay(TimeUnit unit) {
            return 0L;
        }

        @Override public int compareTo(Delayed o) {
            return name.compareTo(((Item) o).name);
        }

        @Override public String toString() {
            return name;
        }
    }

    private void queueCases(String kind, Supplier<BlockingQueue<Item>> factory) throws Exception {
        BlockingQueue<Item> q1 = factory.get();
        Item x1 = new Item("x");
        checkRace(kind + "Take", () -> q1.put(x1), () -> assertSame(x1, q1.take()), false);
        BlockingQueue<Item> q2 = factory.get();
        Item x2 = new Item("x");
        checkRace(kind + "Poll", () -> q2.put(x2), () -> assertSame(x2, q2.poll()), false);
        BlockingQueue<Item> q3 = factory.get();
        Item x3 = new Item("x");
        checkRace(kind + "Peek", () -> q3.put(x3), () -> assertSame(x3, q3.peek()), false);
        BlockingQueue<Item> q4 = factory.get();
        checkRace(kind + "Size", () -> q4.put(new Item("x")), () -> assertEquals(1, q4.size()), true);
        BlockingQueue<Item> q5 = factory.get();
        checkRace(kind + "PollNull", () -> {
            Item x = new Item("x");
            q5.put(x);
            assertSame(x, q5.poll());
        }, () -> assertNull(q5.poll()), true);
        BlockingQueue<Item> q6 = factory.get();
        checkRace(kind + "TimedPollNull", () -> {
            Item x = new Item("x");
            q6.put(x);
            assertSame(x, q6.poll());
        }, () -> assertNull(q6.poll(10L, TimeUnit.MILLISECONDS)), true);
        // Per-element publication: taking main's own element must not import the writer's history.
        BlockingQueue<Item> q7 = factory.get();
        Item mine = new Item("a");
        q7.put(mine);
        checkRace(kind + "OtherElement", () -> q7.put(new Item("b")), () -> assertSame(mine, q7.take()), true);
        BlockingQueue<Item> q8 = factory.get();
        Item x8 = new Item("x");
        checkRace(kind + "DrainTo", () -> q8.put(x8), () -> {
            List<Item> out = new ArrayList<>();
            assertEquals(1, q8.drainTo(out));
            assertSame(x8, out.get(0));
        }, false);
        BlockingQueue<Item> q9 = factory.get();
        Item x9 = new Item("x");
        checkRace(kind + "Contains", () -> q9.put(x9), () -> assertTrue(q9.contains(x9)), true);
    }

    @Test void linkedBlockingQueue() throws Exception {
        queueCases("lbq", RewindLinkedBlockingQueue::new);
        assertNoMismatch();
    }

    @Test void arrayBlockingQueue() throws Exception {
        queueCases("abq", () -> new RewindArrayBlockingQueue<>(4));
        RewindArrayBlockingQueue<Item> full = new RewindArrayBlockingQueue<>(1);
        full.add(new Item("a"));
        checkRace("abqOfferFull", () -> assertFalse(full.offer(new Item("b"))), () -> assertEquals(0, full.remainingCapacity()), true);
        assertNoMismatch();
    }

    @Test void linkedBlockingDeque() throws Exception {
        queueCases("lbd", RewindLinkedBlockingDeque::new);
        RewindLinkedBlockingDeque<Item> d = new RewindLinkedBlockingDeque<>();
        Item x = new Item("x");
        checkRace("lbdTakeLast", () -> d.putFirst(x), () -> assertSame(x, d.takeLast()), false);
        RewindLinkedBlockingDeque<Item> d2 = new RewindLinkedBlockingDeque<>();
        Item y = new Item("y");
        checkRace("lbdPeekLast", () -> d2.putFirst(y), () -> assertSame(y, d2.peekLast()), false);
        assertNoMismatch();
    }

    @Test void priorityBlockingQueue() throws Exception {
        queueCases("pbq", RewindPriorityBlockingQueue::new);
        assertNoMismatch();
    }

    @Test void delayQueue() throws Exception {
        queueCases("dq", RewindDelayQueue::new);
        assertNoMismatch();
    }

    @Test void synchronousQueue() throws Exception {
        RewindSynchronousQueue<String> s1 = new RewindSynchronousQueue<>();
        checkRace("sqTake", () -> s1.put("x"), () -> assertEquals("x", s1.take()), false);
        RewindSynchronousQueue<String> s2 = new RewindSynchronousQueue<>();
        checkRace("sqPoll", () -> s2.put("x"), () -> assertEquals("x", s2.poll()), false);
        RewindSynchronousQueue<String> s3 = new RewindSynchronousQueue<>();
        checkRace("sqFailedOffer", () -> assertFalse(s3.offer("x")), () -> assertNull(s3.poll()), true);
        RewindSynchronousQueue<String> s4 = new RewindSynchronousQueue<>();
        checkRace("sqTimedOfferExpired", () -> assertFalse(s4.offer("x", 10L, TimeUnit.MILLISECONDS)),
                () -> assertNull(s4.poll(0L, TimeUnit.MILLISECONDS)), true);
        assertNoMismatch();
    }

    // ---------------------------------------------------------------- executors, timer, pipes

    private static RewindThreadPoolExecutor tpe() {
        return new RewindThreadPoolExecutor(1, 1, 0L, TimeUnit.MILLISECONDS, new RewindLinkedBlockingQueue<>());
    }

    @Test void threadPoolExecutor() throws Exception {
        check("tpeSubmitRuns", false, target -> {
            RewindThreadPoolExecutor exec = tpe();
            exec.execute(() -> { });
            sleep(50L);
            write(target, 1);
            Future<?> f = exec.submit(() -> read(target, 2));
            RewindHooks.futureGet(f);
            exec.shutdown();
        });
        check("tpeGet", false, target -> {
            RewindThreadPoolExecutor exec = tpe();
            Future<?> f = exec.submit(() -> write(target, 1));
            RewindHooks.futureGet(f);
            read(target, 2);
            exec.shutdown();
        });
        check("tpeActiveCount", true, target -> {
            RewindThreadPoolExecutor exec = tpe();
            exec.execute(() -> write(target, 1));
            sleep(50L);
            assertEquals(1L, exec.getCompletedTaskCount());
            read(target, 2);
            exec.shutdown();
        });
        check("tpeAwaitTerminationTrue", false, target -> {
            RewindThreadPoolExecutor exec = tpe();
            exec.execute(() -> write(target, 1));
            exec.shutdown();
            assertTrue(exec.awaitTermination(1L, TimeUnit.SECONDS));
            read(target, 2);
        });
        assertNoMismatch();
    }

    @Test void pipes() throws Exception {
        RewindPipedInputStream in1 = new RewindPipedInputStream(16);
        RewindPipedOutputStream out1 = new RewindPipedOutputStream(in1);
        checkRace("pipeRead", () -> out1.write(7), () -> assertEquals(7, in1.read()), false);
        RewindPipedInputStream in2 = new RewindPipedInputStream(16);
        RewindPipedOutputStream out2 = new RewindPipedOutputStream(in2);
        checkRace("pipeReadArray", () -> out2.write(new byte[]{1, 2}), () -> assertEquals(2, in2.read(new byte[4], 0, 4)), false);
        RewindPipedInputStream in3 = new RewindPipedInputStream(16);
        RewindPipedOutputStream out3 = new RewindPipedOutputStream(in3);
        checkRace("pipeEof", out3::close, () -> assertEquals(-1, in3.read()), false);
        RewindPipedInputStream in4 = new RewindPipedInputStream(16);
        RewindPipedOutputStream out4 = new RewindPipedOutputStream(in4);
        checkRace("pipeAvailable", () -> out4.write(7), () -> assertEquals(1, in4.available()), true);
        assertNoMismatch();
    }

    // ---------------------------------------------------------------- replay

    @Test void reportedRaceReplaysToSameEventHash() throws Exception {
        RewindCountDownLatch latch = new RewindCountDownLatch(2);
        RewindScheduler.SessionConfig cfg = config("replay-rec");
        RewindScheduler.SessionResult rec = run(cfg, target -> {
            RewindThread writer = spawn(() -> {
                write(target, 1);
                latch.countDown();
            });
            sleep(50L);
            assertEquals(1L, latch.getCount());
            read(target, 2);
            join(writer);
        });
        assertTrue(raced("replay-rec"));
        RewindScheduler.SessionConfig replay = config("replay-play");
        replay.mode = RewindScheduler.Mode.REPLAY;
        replay.parentSchedulePath = cfg.runDir.resolve("schedule.bin");
        replay.parentEventsPath = cfg.runDir.resolve("events.jsonl");
        RewindCountDownLatch latch2 = new RewindCountDownLatch(2);
        RewindScheduler.SessionResult rep = run(replay, target -> {
            RewindThread writer = spawn(() -> {
                write(target, 1);
                latch2.countDown();
            });
            sleep(50L);
            assertEquals(1L, latch2.getCount());
            read(target, 2);
            join(writer);
        });
        assertTrue(raced("replay-play"));
        assertEquals(rec.eventHash, rep.eventHash);
    }
}
