package dev.rewind;

import dev.rewind.rt.EventLog;
import dev.rewind.rt.RewindCapsuleV2Recorder;
import dev.rewind.rt.RewindCompletableFuture;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindThread;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.lang.ref.WeakReference;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayDeque;
import java.util.Deque;
import java.util.List;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.Executor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.atomic.AtomicReference;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(60)
public class WaveGJvmRuntimeTest {

    @FunctionalInterface
    private interface SessionBody {
        void run(RewindScheduler sched) throws Throwable;
    }

    private static RewindScheduler.SessionConfig baseConfig(Path runDir, long seed) {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.maxSteps = 100_000L;
        return cfg;
    }

    private static RewindScheduler.SessionResult runSessionReturningResult(
            RewindScheduler.SessionConfig cfg,
            SessionBody body
    ) throws Throwable {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run(sched);
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static void awaitGcCleared(WeakReference<?> ref) throws InterruptedException {
        for (int i = 0; i < 40 && ref.get() != null; i++) {
            System.gc();
            System.runFinalization();
            Thread.sleep(10L);
        }
    }

    // -------------------------------------------------------------------------
    // 1. JVM-01: Remove blanket "rewind-" prefix exemption for user threads
    // -------------------------------------------------------------------------

    @Test
    void rewindPrefixedUserThreadsAreScheduledAndDetectedWhenUnmanaged(@TempDir Path dir) throws Throwable {
        Method isRewindInternal =
                RewindScheduler.class.getDeclaredMethod("isRewindRuntimeInternalThread", String.class);
        isRewindInternal.setAccessible(true);
        Method isJvmInternal =
                RewindScheduler.class.getDeclaredMethod("isJvmInternalThread", String.class);
        isJvmInternal.setAccessible(true);
        Method isJvmInternalObj =
                RewindScheduler.class.getDeclaredMethod("isJvmInternalThreadObj", Thread.class);
        isJvmInternalObj.setAccessible(true);

        assertFalse((Boolean) isRewindInternal.invoke(null, "rewind-job"));
        assertFalse((Boolean) isRewindInternal.invoke(null, "rewind-worker-1"));
        assertFalse((Boolean) isJvmInternal.invoke(null, "rewind-job"));
        assertFalse((Boolean) isJvmInternalObj.invoke(null, new Thread(() -> {}, "rewind-job")));
        assertFalse((Boolean) isJvmInternalObj.invoke(null, new RewindThread(() -> {}, "rewind-job")));

        assertTrue((Boolean) isRewindInternal.invoke(null, "rewind-watchdog"));
        assertTrue((Boolean) isRewindInternal.invoke(null, "rewind-parent-guard"));
        assertTrue((Boolean) isRewindInternal.invoke(null, "rewind-stdin-sentinel"));
        assertFalse((Boolean) isJvmInternal.invoke(null, "rewind-watchdog"));
        assertFalse((Boolean) isJvmInternalObj.invoke(null, new Thread(() -> {}, "rewind-watchdog")));

        RewindThread bypassed = new RewindThread(() -> {}, "rewind-job");
        bypassed.setInternalJvmBypass(true);
        assertTrue((Boolean) isJvmInternalObj.invoke(null, bypassed));

        // Managed RewindThread named "rewind-job" must be scheduled normally
        Path managedRunDir = dir.resolve("managed-rewind-job");
        RewindScheduler.SessionConfig managedCfg = baseConfig(managedRunDir, 201L);
        AtomicBoolean jobRan = new AtomicBoolean(false);
        AtomicReference<Thread> observedActiveThread = new AtomicReference<>();
        RewindScheduler.SessionResult managedRes = runSessionReturningResult(managedCfg, sched -> {
            RewindThread job = new RewindThread(() -> {
                RewindHooks.onStep("WaveG", "WaveG.java", 10, "line");
                observedActiveThread.set(sched.getActiveJavaThread());
                jobRan.set(true);
            }, "rewind-job");
            job.start();
            RewindHooks.threadJoin(job, "WaveG.java", 12);
        });

        assertEquals("pass", managedRes.status);
        assertTrue(jobRan.get());
        assertNotNull(observedActiveThread.get());
        assertEquals("rewind-job", observedActiveThread.get().getName());
        assertEquals(0, managedRes.unmanagedThreadsObserved);
        List<EventLog.CanonicalEvent> events = EventLog.readAll(managedRunDir.resolve("events.jsonl"));
        assertTrue(events.stream().anyMatch(e -> e.kind == EventLog.EventKind.THREAD_START),
                "User RewindThread named rewind-job must emit THREAD_START and be scheduled");

        // Unmanaged raw Thread named "rewind-job" alive at session end must be flagged by session-end scan
        Path unmanagedRunDir = dir.resolve("unmanaged-rewind-job");
        RewindScheduler.SessionConfig unmanagedCfg = baseConfig(unmanagedRunDir, 202L);
        unmanagedCfg.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.ADOPT;
        CountDownLatch started = new CountDownLatch(1);
        CountDownLatch release = new CountDownLatch(1);
        Thread rawRewindJob = new Thread(() -> {
            started.countDown();
            try {
                release.await(10L, TimeUnit.SECONDS);
            } catch (InterruptedException ignored) {
            }
        }, "rewind-job");
        try {
            RewindScheduler.SessionResult unmanagedRes = runSessionReturningResult(unmanagedCfg, sched -> {
                rawRewindJob.start();
                assertTrue(started.await(5L, TimeUnit.SECONDS));
            });
            assertTrue(unmanagedRes.unmanagedThreadsObserved >= 1,
                    "Session-end scan must not exempt unmanaged thread named rewind-job");
            assertTrue(unmanagedRes.unmanagedThreadNames.contains("rewind-job"));
        } finally {
            release.countDown();
            rawRewindJob.join(5_000L);
        }
    }

    // -------------------------------------------------------------------------
    // 2. JVM-03: Cancelled cfRunAsync / cfSupplyAsync skip queued tasks
    // -------------------------------------------------------------------------

    @Test
    void cancelledRunAsyncAndSupplyAsyncDoNotExecuteQueuedTasks(@TempDir Path dir) throws Throwable {
        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("cf-async-cancel"), 203L);
        AtomicInteger runInvocations = new AtomicInteger(0);
        AtomicInteger supplyInvocations = new AtomicInteger(0);
        AtomicInteger completedInvocations = new AtomicInteger(0);
        AtomicInteger activeRunInvocations = new AtomicInteger(0);
        AtomicReference<String> supplyResult = new AtomicReference<>();

        RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
            Deque<Runnable> queue = new ArrayDeque<>();
            Executor manualExec = queue::addLast;

            CompletableFuture<Void> runFuture = RewindHooks.cfRunAsync(
                    runInvocations::incrementAndGet, manualExec, "WaveG.java", 100);
            CompletableFuture<String> supplyFuture = RewindHooks.cfSupplyAsync(() -> {
                supplyInvocations.incrementAndGet();
                return "should-not-run";
            }, manualExec, "WaveG.java", 101);

            CompletableFuture<String> preemptedSupply = RewindHooks.cfSupplyAsync(() -> {
                completedInvocations.incrementAndGet();
                return "late";
            }, manualExec, "WaveG.java", 102);

            assertTrue(runFuture.cancel(false));
            assertTrue(supplyFuture.cancel(false));
            assertTrue(preemptedSupply.complete("early"));

            CompletableFuture<Void> activeRun = RewindHooks.cfRunAsync(
                    activeRunInvocations::incrementAndGet, manualExec, "WaveG.java", 103);
            CompletableFuture<String> activeSupply = RewindHooks.cfSupplyAsync(
                    () -> "ok-value", manualExec, "WaveG.java", 104);

            while (!queue.isEmpty()) {
                queue.removeFirst().run();
            }

            assertTrue(runFuture.isCancelled());
            assertTrue(supplyFuture.isCancelled());
            assertEquals("early", preemptedSupply.get());
            activeRun.get();
            supplyResult.set(activeSupply.get());
        });

        assertEquals("pass", res.status,
                () -> res.failure != null ? res.failure.kind + ": " + res.failure.message : res.status);
        assertEquals(0, runInvocations.get(), "Cancelled runAsync must not invoke runnable");
        assertEquals(0, supplyInvocations.get(), "Cancelled supplyAsync must not invoke supplier");
        assertEquals(0, completedInvocations.get(), "Pre-completed supplyAsync must not invoke supplier");
        assertEquals(1, activeRunInvocations.get());
        assertEquals("ok-value", supplyResult.get());
    }

    // -------------------------------------------------------------------------
    // 3. JVM-04: anyOfDeterministic detaches losing inputs and releases aggregate/payload
    // -------------------------------------------------------------------------

    private static WeakReference<?>[] runAnyOfWinnerCase(
            boolean useRewindWinner,
            CompletableFuture<?> loser
    ) throws Exception {
        CompletableFuture<Object> winner = useRewindWinner
                ? new RewindCompletableFuture<>()
                : new CompletableFuture<>();
        byte[] payload = new byte[512 * 1024];
        payload[0] = 42;
        CompletableFuture<Object> agg = RewindHooks.cfAnyOf(new CompletableFuture<?>[]{winner, loser});
        WeakReference<CompletableFuture<Object>> aggRef = new WeakReference<>(agg);
        WeakReference<CompletableFuture<Object>> winnerRef = new WeakReference<>(winner);
        WeakReference<byte[]> payloadRef = new WeakReference<>(payload);
        assertTrue(winner.complete(payload));
        assertSame(payload, agg.get());
        return new WeakReference<?>[]{aggRef, payloadRef, winnerRef};
    }

    private static WeakReference<CompletableFuture<Object>> runAnyOfCancelCase(
            RewindCompletableFuture<String> loser1,
            RewindCompletableFuture<String> loser2
    ) {
        CompletableFuture<Object> agg = RewindCompletableFuture.anyOfDeterministic(loser1, loser2);
        WeakReference<CompletableFuture<Object>> aggRef = new WeakReference<>(agg);
        assertTrue(agg.cancel(false));
        return aggRef;
    }

    private static void attachDependentWithoutHoldingAggregate(
            RewindCompletableFuture<String> f1,
            RewindCompletableFuture<String> f2,
            AtomicBoolean ran
    ) {
        RewindCompletableFuture.anyOfDeterministic(f1, f2).thenRun(() -> ran.set(true));
    }

    @Test
    void anyOfDeterministicDetachesLosingFuturesAndDoesNotRetainAggregateOrPayload(@TempDir Path dir)
            throws Throwable {
        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("anyof-detach"), 204L);
        Field headField = RewindCompletableFuture.class.getDeclaredField("pendingCallbacksHead");
        headField.setAccessible(true);
        Field hasPendingField = RewindCompletableFuture.class.getDeclaredField("hasPendingCallbacks");
        hasPendingField.setAccessible(true);

        RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
            // 1) RewindCompletableFuture winner + incomplete RewindCompletableFuture loser
            RewindCompletableFuture<Object> rcfLoser = new RewindCompletableFuture<>();
            WeakReference<?>[] rcfRefs = runAnyOfWinnerCase(true, rcfLoser);
            assertNull(headField.get(rcfLoser), "Losing RewindCompletableFuture must have pendingCallbacksHead detached");
            assertFalse((Boolean) hasPendingField.get(rcfLoser));
            awaitGcCleared(rcfRefs[0]);
            awaitGcCleared(rcfRefs[1]);
            awaitGcCleared(rcfRefs[2]);
            assertNull(rcfRefs[0].get(), "Settled anyOf aggregate must not be retained by losing RewindCompletableFuture");
            assertNull(rcfRefs[1].get(), "Aggregate payload must not be retained by losing RewindCompletableFuture");
            assertNull(rcfRefs[2].get(), "Winning future must not be retained by losing RewindCompletableFuture");

            // 2) Cancellation of aggregate detaches both pending RewindCompletableFutures
            RewindCompletableFuture<String> cLoser1 = new RewindCompletableFuture<>();
            RewindCompletableFuture<String> cLoser2 = new RewindCompletableFuture<>();
            WeakReference<CompletableFuture<Object>> cancelRef = runAnyOfCancelCase(cLoser1, cLoser2);
            assertNull(headField.get(cLoser1), "Cancelled anyOf must detach input 1");
            assertNull(headField.get(cLoser2), "Cancelled anyOf must detach input 2");
            assertFalse((Boolean) hasPendingField.get(cLoser1));
            assertFalse((Boolean) hasPendingField.get(cLoser2));
            awaitGcCleared(cancelRef);
            assertNull(cancelRef.get(), "Cancelled anyOf aggregate must be collectable while inputs stay incomplete");

            // 3) Plain JDK CompletableFuture loser does not retain aggregate, winner, or payload either
            CompletableFuture<Object> plainLoser = new CompletableFuture<>();
            WeakReference<?>[] plainRefs = runAnyOfWinnerCase(true, plainLoser);
            awaitGcCleared(plainRefs[0]);
            awaitGcCleared(plainRefs[1]);
            awaitGcCleared(plainRefs[2]);
            assertNull(plainRefs[0].get(), "Settled anyOf aggregate must not be retained by plain CompletableFuture loser");
            assertNull(plainRefs[1].get(), "Aggregate payload must not be retained by plain CompletableFuture loser");
            assertNull(plainRefs[2].get(), "Winning future must not be retained by plain CompletableFuture loser");
            assertFalse(plainLoser.isDone());

            // 4) Plain JDK CompletableFuture winner + incomplete RewindCompletableFuture loser
            RewindCompletableFuture<Object> rcfLoserOfPlain = new RewindCompletableFuture<>();
            WeakReference<?>[] mixedPlainRefs = runAnyOfWinnerCase(false, rcfLoserOfPlain);
            assertNull(headField.get(rcfLoserOfPlain));
            assertFalse((Boolean) hasPendingField.get(rcfLoserOfPlain));
            awaitGcCleared(mixedPlainRefs[0]);
            awaitGcCleared(mixedPlainRefs[1]);
            awaitGcCleared(mixedPlainRefs[2]);
            assertNull(mixedPlainRefs[0].get());
            assertNull(mixedPlainRefs[1].get());
            assertNull(mixedPlainRefs[2].get());

            // 5) Unsettled aggregate with dependent stage survives GC until winner completes
            RewindCompletableFuture<String> pending1 = new RewindCompletableFuture<>();
            RewindCompletableFuture<String> pending2 = new RewindCompletableFuture<>();
            AtomicBoolean dependentRan = new AtomicBoolean(false);
            attachDependentWithoutHoldingAggregate(pending1, pending2, dependentRan);
            System.gc();
            System.runFinalization();
            assertTrue(pending1.complete("win"));
            assertTrue(dependentRan.get(), "Pending anyOf aggregate must stay alive until settled");
            assertNull(headField.get(pending2), "Settled anyOf must detach losing future even after chained stage");
        });

        assertEquals("pass", res.status,
                () -> res.failure != null ? res.failure.kind + ": " + res.failure.message : res.status);
    }

    // -------------------------------------------------------------------------
    // 4. JVM-10: Sync-ring mid-slot pause preserves committed prefix & records indicator
    // -------------------------------------------------------------------------

    @Test
    void capsuleV2SnapshotPreservesCommittedPrefixAndRecordsIncompleteIndicatorOnMidSlotPause(@TempDir Path dir)
            throws Exception {
        Path capsulePath = dir.resolve("partial-sync-capsule-v2.bin");
        RewindCapsuleV2Recorder.resetForTest();
        RewindCapsuleV2Recorder.configure(capsulePath);
        try {
            // Write 2,048 entries on a dedicated thread so the ring is full (slots 0..2047)
            final AtomicLong workerTid = new AtomicLong(-1L);
            Thread worker = new Thread(() -> {
                workerTid.set(Thread.currentThread().getId());
                for (int i = 0; i < 2048; i++) {
                    RewindCapsuleV2Recorder.SyncOpKind kind = (i & 1) == 0
                            ? RewindCapsuleV2Recorder.SyncOpKind.LOCK
                            : RewindCapsuleV2Recorder.SyncOpKind.UNLOCK;
                    long resourceId = 10_000L + i;
                    int siteId = 100 + i;
                    RewindCapsuleV2Recorder.recordSync(kind, resourceId, siteId);
                }
            }, "capsule-midslot-writer");
            worker.start();
            worker.join(5_000L);
            assertTrue(workerTid.get() > 0L);

            Field allRingsField = RewindCapsuleV2Recorder.class.getDeclaredField("ALL_RINGS");
            allRingsField.setAccessible(true);
            @SuppressWarnings("unchecked")
            Iterable<Object> rings = (Iterable<Object>) allRingsField.get(null);
            Object workerRing = null;
            for (Object r : rings) {
                Field tidField = r.getClass().getDeclaredField("threadId");
                tidField.setAccessible(true);
                if (tidField.getLong(r) == workerTid.get()) {
                    workerRing = r;
                    break;
                }
            }
            assertNotNull(workerRing);

            Field inFlightSeqField = workerRing.getClass().getDeclaredField("inFlightSeq");
            inFlightSeqField.setAccessible(true);
            Field inFlightSlotSeqField = workerRing.getClass().getDeclaredField("inFlightSlotSeq");
            inFlightSlotSeqField.setAccessible(true);
            Field lamportClocksField = workerRing.getClass().getDeclaredField("lamportClocks");
            lamportClocksField.setAccessible(true);

            AtomicLong inFlightSeq = (AtomicLong) inFlightSeqField.get(workerRing);
            long[] lamportClocks = (long[]) lamportClocksField.get(workerRing);
            long savedSlot0Clock = lamportClocks[0];

            // Simulate writer paused mid-slot on seq 2048 (idx 0): inFlightSlotSeq=2048, odd inFlightSeq, torn slot 0
            inFlightSlotSeqField.setLong(workerRing, 2048L);
            inFlightSeq.incrementAndGet();
            lamportClocks[0] = 999_999_999L;
            try {
                List<RewindCapsuleV2Recorder.SyncRingEntry> snap = RewindCapsuleV2Recorder.snapshotSyncEntries();
                assertEquals(2047, snap.size(),
                        "All 2,047 committed slots must be preserved when writer pauses mid-slot on slot 2048");
                for (RewindCapsuleV2Recorder.SyncRingEntry entry : snap) {
                    assertEquals(workerTid.get(), entry.threadId);
                    assertNotEquals(999_999_999L, entry.lamportClock,
                            "Torn in-flight slot 0 must be skipped");
                    assertTrue(entry.resourceId >= 10_001L && entry.resourceId <= 12_047L,
                            "Unexpected resourceId from committed prefix: " + entry.resourceId);
                }
                assertTrue(RewindCapsuleV2Recorder.isSyncCaptureIncomplete());
                assertEquals(1L, RewindCapsuleV2Recorder.getSyncIncompleteRings());
                assertEquals(1L, RewindCapsuleV2Recorder.getSyncEntriesDropped());
                assertEquals(0L, RewindCapsuleV2Recorder.getSyncRingsDropped());

                // freezeOnFailure writes a valid RWCAP002 binary containing the 2,047 preserved entries
                Path written = RewindCapsuleV2Recorder.freezeOnFailure(
                        "dev.rewind.WaveGJvmRuntimeTest#midSlot", new AssertionError("boom"), true);
                assertEquals(capsulePath, written);
                byte[] bytes = Files.readAllBytes(capsulePath);
                assertTrue(RewindCapsuleV2Recorder.verifyBinarySha256(bytes));
                ByteBuffer buf = ByteBuffer.wrap(bytes).order(ByteOrder.LITTLE_ENDIAN);
                buf.position(16); // after header
                int slab1Tag = buf.get() & 0xFF;
                int slab1Len = buf.getInt();
                assertEquals(1, slab1Tag);
                int encodedSyncCount = buf.getInt();
                assertEquals(2047, encodedSyncCount);
                assertEquals(4 + 2047 * 29, slab1Len);
            } finally {
                lamportClocks[0] = savedSlot0Clock;
                inFlightSeq.incrementAndGet();
                inFlightSlotSeqField.setLong(workerRing, -1L);
            }

            // Reset clears incomplete-capture indicators
            RewindCapsuleV2Recorder.resetOnPass();
            assertFalse(RewindCapsuleV2Recorder.isSyncCaptureIncomplete());
            assertEquals(0L, RewindCapsuleV2Recorder.getSyncIncompleteRings());
            assertEquals(0L, RewindCapsuleV2Recorder.getSyncEntriesDropped());
            assertEquals(0L, RewindCapsuleV2Recorder.getSyncRingsDropped());

            // Fallback when inFlightSeq is odd without inFlightSlotSeq: skips ring AND records dropped ring
            RewindCapsuleV2Recorder.recordSync(RewindCapsuleV2Recorder.SyncOpKind.LOCK, 42L, 7);
            RewindCapsuleV2Recorder.recordSync(RewindCapsuleV2Recorder.SyncOpKind.UNLOCK, 42L, 8);
            Object selfRing = null;
            long selfTid = Thread.currentThread().getId();
            for (Object r : rings) {
                Field tidField = r.getClass().getDeclaredField("threadId");
                tidField.setAccessible(true);
                if (tidField.getLong(r) == selfTid) {
                    selfRing = r;
                    break;
                }
            }
            assertNotNull(selfRing);
            AtomicLong selfInFlight = (AtomicLong) inFlightSeqField.get(selfRing);
            selfInFlight.incrementAndGet();
            try {
                List<RewindCapsuleV2Recorder.SyncRingEntry> snap = RewindCapsuleV2Recorder.snapshotSyncEntries();
                assertTrue(snap.isEmpty());
                assertTrue(RewindCapsuleV2Recorder.isSyncCaptureIncomplete());
                assertEquals(1L, RewindCapsuleV2Recorder.getSyncRingsDropped());
                assertEquals(1L, RewindCapsuleV2Recorder.getSyncIncompleteRings());
                assertEquals(2L, RewindCapsuleV2Recorder.getSyncEntriesDropped());
            } finally {
                selfInFlight.incrementAndGet();
            }
        } finally {
            RewindCapsuleV2Recorder.resetForTest();
        }
    }
}
