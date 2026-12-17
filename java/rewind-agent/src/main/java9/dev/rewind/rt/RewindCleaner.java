package dev.rewind.rt;

import java.lang.ref.Cleaner;
import java.lang.ref.PhantomReference;
import java.lang.ref.Reference;
import java.lang.ref.ReferenceQueue;
import java.lang.ref.WeakReference;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.List;
import java.util.Objects;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.ThreadFactory;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.locks.LockSupport;

/**
 * Deterministic {@link Cleaner} helper.
 *
 * <p>A2:MR-01/MR-02: inside a {@link RewindScheduler} session, nothing driven by real GC timing runs
 * on a managed thread at a scheduler-chosen step ("the collector did not run" is a legal JVM
 * behaviour). A cleanable registered in a session runs its action only (a) on an explicit
 * {@link Cleaner.Cleanable#clean()}, on the calling thread, or (b) at an explicit collection point
 * ({@link #pollAfterCollection()}, called by the scheduler right after its seeded gc-chaos
 * {@code System.gc()}, never under {@code schedLock}), for referents already cleared, in registration
 * order. Cleanables still pending at session end run later on a bypassed internal thread
 * ({@code rewind-cleaner-late}) that no session observes.
 */
public final class RewindCleaner {

    private static final Set<TrackedCleanable> ACTIVE = ConcurrentHashMap.newKeySet();
    private static final ReferenceQueue<Object> PHANTOM_QUEUE = new ReferenceQueue<>();
    private static final LinkedBlockingQueue<Runnable> LATE_ACTIONS = new LinkedBlockingQueue<>();
    private static final AtomicInteger LATE_RUNNING = new AtomicInteger(0);
    private static volatile RewindThread lateWorker;
    private static final AtomicLong SEQ = new AtomicLong(0L);
    private static final AtomicLong THREAD_SEQ = new AtomicLong(0L);

    private RewindCleaner() {
    }

    /**
     * Creates a {@link Cleaner} backed by a daemon {@link RewindThread} marked with
     * {@code setInternalJvmBypass(true)}.
     */
    public static Cleaner create() {
        return Cleaner.create(r -> {
            RewindThread t = new RewindThread(r, "rewind-cleaner-" + THREAD_SEQ.getAndIncrement());
            t.setDaemon(true);
            t.setInternalJvmBypass(true);
            return t;
        });
    }

    /**
     * Wraps {@code tf} so any created {@link RewindThread} is marked with
     * {@code setInternalJvmBypass(true)} and returns {@link Cleaner#create(ThreadFactory)}.
     */
    public static Cleaner create(ThreadFactory tf) {
        Objects.requireNonNull(tf, "tf");
        ThreadFactory wrapped = r -> {
            Thread t = tf.newThread(r);
            if (t instanceof RewindThread) {
                ((RewindThread) t).setInternalJvmBypass(true);
            }
            return t;
        };
        return Cleaner.create(wrapped);
    }

    /**
     * Registers a cleaning {@code action} for {@code obj} on {@code cleaner}.
     *
     * <p>When {@link RewindScheduler#isActive()} is false, delegates directly to
     * {@link Cleaner#register(Object, Runnable)}. Otherwise tracks {@code obj} with a
     * {@link WeakReference} (never retaining {@code obj} strongly) so uncleaned actions
     * run once: on {@link Cleaner.Cleanable#clean()}, at {@link #pollAfterCollection()}, or after the
     * session on the late worker. The real cleaner never runs the action itself.
     */
    public static Cleaner.Cleanable register(Cleaner cleaner, Object obj, Runnable action) {
        Objects.requireNonNull(cleaner, "cleaner");
        Objects.requireNonNull(obj, "obj");
        Objects.requireNonNull(action, "action");
        if (!RewindScheduler.isActive()) {
            return cleaner.register(obj, action);
        }

        TrackedCleanable ref = new TrackedCleanable(obj, SEQ.getAndIncrement(), action);
        drainPhantomQueue();
        ACTIVE.add(ref);
        Runnable guardedAction = () -> {
            // Runs on the real cleaner thread at a GC-timing-dependent moment (or synchronously from
            // releaseUnderlying). While the registering session tracks the entry, only record that the
            // real cleaner is done with it; once that session has ended, hand the action to the late worker.
            ref.guardFired = true;
            if (ref.sessionCleared) {
                runLate(ref);
            }
        };
        ref.underlying = cleaner.register(obj, guardedAction);
        Reference.reachabilityFence(obj);
        return ref;
    }

    /**
     * Fast check indicating whether any cleanables are currently tracked in this session.
     */
    public static boolean hasRegisteredCleanables() {
        return !ACTIVE.isEmpty();
    }

    /**
     * A2:MR-01: the explicit in-session collection point. Called by the scheduler on the managed thread
     * right after its seeded {@code System.gc()} returns (never under {@code schedLock}): runs, in
     * registration order, the actions of tracked cleanables whose referents the collector has already
     * cleared. Reads the referent directly instead of a {@code ReferenceQueue}: HotSpot clears weak
     * references inside the collection pause, whereas enqueueing is done later by the Reference Handler
     * thread. Still best-effort: whether a referent was unreachable depends on JIT liveness, and
     * {@code -XX:+DisableExplicitGC} / {@code ExplicitGCInvokesConcurrent} weaken the request.
     *
     * @return the number of cleaning actions invoked
     */
    /**
     * @deprecated A2:MR-01: polling at scheduler step boundaries ran cleanup at GC-timing-dependent
     * steps under {@code schedLock}. Kept only so older scheduler builds link; always a no-op.
     */
    @Deprecated
    public static int pollAtStepBoundary(SplitMix64 rng) {
        return 0;
    }

    private static void drainPhantomQueue() {
        Reference<?> polled;
        while ((polled = PHANTOM_QUEUE.poll()) != null) {
            if (polled instanceof TrackedCleanable) {
                TrackedCleanable tc = (TrackedCleanable) polled;
                tc.phantomEnqueued = true;
                tc.weakProbe = null;
            }
        }
    }

    private static void awaitPhantomEnqueueSettled() {
        List<TrackedCleanable> waiting = new ArrayList<>();
        for (TrackedCleanable tc : ACTIVE) {
            if (!tc.sessionCleared && !tc.cleaned.get()
                    && !tc.phantomEnqueued && !tc.guardFired && !tc.weakClearedWaited) {
                WeakReference<Object> probe = tc.weakProbe;
                if (probe != null && probe.get() == null) {
                    waiting.add(tc);
                }
            }
        }
        if (waiting.isEmpty()) {
            return;
        }
        long deadlineNs = System.nanoTime() + 10_000_000L;
        while (System.nanoTime() < deadlineNs) {
            drainPhantomQueue();
            boolean allSettled = true;
            for (int i = 0; i < waiting.size(); i++) {
                TrackedCleanable tc = waiting.get(i);
                if (!tc.phantomEnqueued && !tc.guardFired && !tc.cleaned.get()) {
                    allSettled = false;
                    break;
                }
            }
            if (allSettled) {
                break;
            }
            Thread.yield();
            LockSupport.parkNanos(50_000L);
        }
        drainPhantomQueue();
        for (int i = 0; i < waiting.size(); i++) {
            TrackedCleanable tc = waiting.get(i);
            tc.weakClearedWaited = true;
            tc.weakProbe = null;
        }
    }

    public static int pollAfterCollection() {
        drainPhantomQueue();
        if (ACTIVE.isEmpty()) {
            return 0;
        }
        boolean anyPendingWeakClear = false;
        for (TrackedCleanable tc : ACTIVE) {
            if (!tc.sessionCleared && !tc.cleaned.get()
                    && !tc.phantomEnqueued && !tc.guardFired && !tc.weakClearedWaited) {
                WeakReference<Object> probe = tc.weakProbe;
                if (probe != null && probe.get() == null) {
                    anyPendingWeakClear = true;
                    break;
                }
            }
        }
        if (anyPendingWeakClear) {
            awaitPhantomEnqueueSettled();
        }
        List<TrackedCleanable> ready = new ArrayList<>();
        for (TrackedCleanable tc : ACTIVE) {
            if (!tc.sessionCleared && !tc.cleaned.get() && (tc.phantomEnqueued || tc.guardFired)) {
                ready.add(tc);
            }
        }
        if (ready.isEmpty()) {
            return 0;
        }
        ready.sort(Comparator.comparingLong(tc -> tc.seq));
        int invoked = 0;
        for (TrackedCleanable tc : ready) {
            if (!ACTIVE.remove(tc)) {
                continue;
            }
            tc.weakProbe = null;
            tc.clear();
            if (tc.cleaned.compareAndSet(false, true)) {
                invoked++;
                try {
                    tc.action.run();
                } catch (RewindAbortError e) {
                    throw e;
                } catch (Throwable ignored) {
                    // Like the JDK Cleaner: an exception from a cleaning action is ignored.
                } finally {
                    releaseUnderlying(tc);
                }
            } else {
                releaseUnderlying(tc);
            }
        }
        return invoked;
    }

    /**
     * Ends session tracking without running anything on the session's threads. Cleanables whose real
     * cleaner already fired (and deferred) are handed to the late worker now; the rest stay registered
     * with the real cleaner, whose guarded action hands them over when it fires (A1:MR-03).
     */
    public static void clearSession() {
        for (TrackedCleanable tc : ACTIVE) {
            tc.sessionCleared = true;
            tc.weakProbe = null;
            if (tc.guardFired) {
                runLate(tc);
            }
        }
        ACTIVE.clear();
        drainPhantomQueue();
    }

    /** Test hook: true once every action handed to the late worker so far has finished. */
    static boolean lateActionsIdle() {
        return LATE_ACTIONS.isEmpty() && LATE_RUNNING.get() == 0;
    }

    private static void runLate(TrackedCleanable tc) {
        if (!tc.cleaned.compareAndSet(false, true)) {
            return;
        }
        LATE_RUNNING.incrementAndGet();
        LATE_ACTIONS.add(tc.action);
        ensureLateWorker();
    }

    /**
     * A2:MR-02: actions of a finished session run on one internal, bypassed thread ({@code rewind-}
     * prefix plus {@code internalJvmBypass}), so a later session never adopts it as managed nor records
     * it as an unmanaged thread, and none of its hooks emit into that session's log.
     */
    private static void ensureLateWorker() {
        if (lateWorker != null) {
            return;
        }
        synchronized (LATE_ACTIONS) {
            if (lateWorker != null) {
                return;
            }
            RewindThread t = new RewindThread(() -> {
                while (true) {
                    Runnable r;
                    try {
                        r = LATE_ACTIONS.take();
                    } catch (InterruptedException e) {
                        continue;
                    }
                    RewindScheduler.enterForeignAsyncWork();
                    RewindScheduler.enterSchedulerInternal();
                    try {
                        r.run();
                    } catch (Throwable ignored) {
                        // Like the JDK Cleaner: an exception from a cleaning action is ignored.
                    } finally {
                        RewindScheduler.exitSchedulerInternal();
                        RewindScheduler.exitForeignAsyncWork();
                        LATE_RUNNING.decrementAndGet();
                    }
                }
            }, "rewind-cleaner-late");
            t.setDaemon(true);
            t.setInternalJvmBypass(true);
            t.start();
            lateWorker = t;
        }
    }

    private static void releaseUnderlying(TrackedCleanable tc) {
        Cleaner.Cleanable u = tc.underlying;
        if (u != null) {
            u.clean();
        }
    }

    private static final class TrackedCleanable extends PhantomReference<Object> implements Cleaner.Cleanable {
        final long seq;
        final AtomicBoolean cleaned = new AtomicBoolean(false);
        final Runnable action;
        volatile boolean sessionCleared = false;
        volatile boolean guardFired = false;
        volatile boolean phantomEnqueued = false;
        volatile boolean weakClearedWaited = false;
        volatile WeakReference<Object> weakProbe;
        volatile Cleaner.Cleanable underlying;

        TrackedCleanable(Object referent, long seq, Runnable action) {
            super(referent, PHANTOM_QUEUE);
            this.weakProbe = new WeakReference<>(referent);
            this.seq = seq;
            this.action = action;
        }

        @Override
        public void clean() {
            ACTIVE.remove(this);
            weakProbe = null;
            clear();
            try {
                if (cleaned.compareAndSet(false, true)) {
                    action.run();
                }
            } finally {
                releaseUnderlying(this);
            }
        }
    }
}
