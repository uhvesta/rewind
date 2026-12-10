package dev.rewind.rt;

import java.lang.ref.Cleaner;
import java.lang.ref.Reference;
import java.lang.ref.ReferenceQueue;
import java.lang.ref.WeakReference;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.List;
import java.util.Objects;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ThreadFactory;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicLong;

/**
 * Deterministic {@link Cleaner} helper for step-boundary cleanable polling.
 *
 * <p>During an active {@link RewindScheduler} session, cleanable objects are tracked via
 * {@link WeakReference}s on a static {@link ReferenceQueue} and their actions are invoked
 * synchronously at step boundaries in deterministic order rather than asynchronously on the
 * JDK cleaner daemon thread.
 */
public final class RewindCleaner {

    private static final ReferenceQueue<Object> REF_QUEUE = new ReferenceQueue<>();
    private static final Set<TrackedCleanable> ACTIVE = ConcurrentHashMap.newKeySet();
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
     * run deterministically at step boundaries or once via {@link Cleaner.Cleanable#clean()}.
     */
    public static Cleaner.Cleanable register(Cleaner cleaner, Object obj, Runnable action) {
        Objects.requireNonNull(cleaner, "cleaner");
        Objects.requireNonNull(obj, "obj");
        Objects.requireNonNull(action, "action");
        if (!RewindScheduler.isActive()) {
            return cleaner.register(obj, action);
        }

        TrackedCleanable ref = new TrackedCleanable(obj, REF_QUEUE, SEQ.getAndIncrement(), action);
        ACTIVE.add(ref);
        Runnable guardedAction = () -> {
            // Defer to pollAtStepBoundary while the session still actively tracks this entry.
            if (RewindScheduler.isActive() && !ref.sessionCleared && ACTIVE.contains(ref)) {
                return;
            }
            ACTIVE.remove(ref);
            if (ref.cleaned.compareAndSet(false, true)) {
                ref.action.run();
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
     * Drains enqueued weak references from {@link #REF_QUEUE}, sorts them by registration
     * sequence, optionally shuffles deterministically with {@code rng} when multiple eligible
     * cleanables are ready, and invokes each uncleaned action synchronously on the caller thread.
     *
     * @return the number of cleaning actions invoked
     */
    public static int pollAtStepBoundary(SplitMix64 rng) {
        Reference<?> polled = REF_QUEUE.poll();
        if (polled == null) {
            return 0;
        }
        List<TrackedCleanable> ready = new ArrayList<>();
        while (polled != null) {
            if (polled instanceof TrackedCleanable) {
                TrackedCleanable tc = (TrackedCleanable) polled;
                if (!tc.sessionCleared && ACTIVE.remove(tc) && !tc.cleaned.get()) {
                    ready.add(tc);
                }
            }
            polled = REF_QUEUE.poll();
        }
        if (ready.isEmpty()) {
            return 0;
        }

        ready.sort(Comparator.comparingLong(tc -> tc.seq));
        if (ready.size() > 1 && rng != null) {
            for (int i = ready.size() - 1; i > 0; i--) {
                int j = rng.nextIntBound(i + 1);
                if (i != j) {
                    TrackedCleanable tmp = ready.get(i);
                    ready.set(i, ready.get(j));
                    ready.set(j, tmp);
                }
            }
        }

        int invoked = 0;
        for (TrackedCleanable tc : ready) {
            if (tc.cleaned.compareAndSet(false, true)) {
                invoked++;
                try {
                    tc.action.run();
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
     * Clears session tracking structures without triggering uncollected cleaners.
     */
    public static void clearSession() {
        for (TrackedCleanable tc : ACTIVE) {
            tc.sessionCleared = true;
        }
        ACTIVE.clear();
        while (REF_QUEUE.poll() != null) {
            // Drain queue entries belonging to the finished session.
        }
    }

    private static void releaseUnderlying(TrackedCleanable tc) {
        Cleaner.Cleanable u = tc.underlying;
        if (u != null) {
            u.clean();
        }
    }

    private static final class TrackedCleanable extends WeakReference<Object> implements Cleaner.Cleanable {
        final long seq;
        final AtomicBoolean cleaned = new AtomicBoolean(false);
        final Runnable action;
        volatile boolean sessionCleared = false;
        volatile Cleaner.Cleanable underlying;

        TrackedCleanable(Object referent, ReferenceQueue<Object> queue, long seq, Runnable action) {
            super(referent, queue);
            this.seq = seq;
            this.action = action;
        }

        @Override
        public void clean() {
            ACTIVE.remove(this);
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
