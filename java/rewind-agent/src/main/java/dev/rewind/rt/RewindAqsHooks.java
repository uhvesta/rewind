package dev.rewind.rt;

import java.util.ArrayList;
import java.util.IdentityHashMap;
import java.util.concurrent.locks.AbstractQueuedLongSynchronizer;
import java.util.concurrent.locks.AbstractQueuedSynchronizer;

/**
 * F-JVMSEM-09 (A1:BC-09): call-site hooks for the final entry points of hand-written
 * {@link AbstractQueuedSynchronizer} / {@link AbstractQueuedLongSynchronizer} subclasses (rewritten by
 * {@code dev.rewind.agent.AqsCallSiteRewriter}; receivers arrive typed {@code Object}).
 *
 * <p>The JDK's {@code acquire*} park inside uninstrumented JDK code, invisible to the scheduler. On a thread the
 * scheduler controls, the acquire hooks instead retry the public non-blocking attempt
 * ({@code tryAcquireNanos(arg, 0)} / {@code tryAcquireSharedNanos(arg, 0)}, which run the user's
 * {@code tryAcquire*}) and between attempts park through the scheduler as a registered waiter of that
 * synchronizer; the release hooks run the real release and unpark the registered waiters. A synchronizer that is
 * never released leaves its waiters parked and is reported as a deadlock, not as unmanaged blocking.
 * Everywhere else (scheduler inactive, thread not controlled) the original method runs unchanged.
 *
 * <p>Managed waiters never enter the real AQS queue. {@code hasQueuedThreads}, {@code hasQueuedPredecessors} and
 * {@code getQueueLength} are answered from the real queue plus the registered waiters (fair synchronizers keep
 * their order). The other queue queries and {@code ConditionObject} are not modelled; the transformer records
 * coverage gaps {@code aqs_queue_introspection_not_modelled} / {@code aqs_condition_not_modelled}.
 */
public final class RewindAqsHooks {

    private static final String OP_PREFIX = "aqs.";

    /** Registered managed waiters per synchronizer, in registration order (deterministic under the scheduler). */
    private static final IdentityHashMap<Object, ArrayList<Thread>> WAITERS =
            new IdentityHashMap<Object, ArrayList<Thread>>();

    /** Waiters a release unparked since their last park (guarded by WAITERS). */
    private static final IdentityHashMap<Thread, Boolean> SIGNALLED = new IdentityHashMap<Thread, Boolean>();

    private static final int MAX_STALLED_TIMED_PARKS = 3;

    private static final Object UNSAFE;
    private static final java.lang.reflect.Method UNSAFE_GET_INT_VOLATILE;
    private static final java.lang.reflect.Method UNSAFE_GET_LONG_VOLATILE;
    private static final long AQS_STATE_OFFSET;
    private static final long AQLS_STATE_OFFSET;
    private static final java.lang.reflect.Method AQS_GET_STATE;
    private static final java.lang.reflect.Method AQLS_GET_STATE;

    static {
        Object unsafe = null;
        java.lang.reflect.Method getIntVol = null;
        java.lang.reflect.Method getLongVol = null;
        long aqsOff = -1L;
        long aqlsOff = -1L;
        try {
            Class<?> unsafeCls = Class.forName("sun.misc.Unsafe");
            java.lang.reflect.Field f = unsafeCls.getDeclaredField("theUnsafe");
            f.setAccessible(true);
            unsafe = f.get(null);
            java.lang.reflect.Method offsetMethod = unsafeCls.getMethod(
                    "objectFieldOffset", java.lang.reflect.Field.class);
            getIntVol = unsafeCls.getMethod("getIntVolatile", Object.class, long.class);
            getLongVol = unsafeCls.getMethod("getLongVolatile", Object.class, long.class);
            aqsOff = ((Long) offsetMethod.invoke(
                    unsafe, AbstractQueuedSynchronizer.class.getDeclaredField("state"))).longValue();
            aqlsOff = ((Long) offsetMethod.invoke(
                    unsafe, AbstractQueuedLongSynchronizer.class.getDeclaredField("state"))).longValue();
        } catch (Throwable ignored) {
            unsafe = null;
            getIntVol = null;
            getLongVol = null;
            aqsOff = -1L;
            aqlsOff = -1L;
        }
        UNSAFE = unsafe;
        UNSAFE_GET_INT_VOLATILE = getIntVol;
        UNSAFE_GET_LONG_VOLATILE = getLongVol;
        AQS_STATE_OFFSET = aqsOff;
        AQLS_STATE_OFFSET = aqlsOff;

        java.lang.reflect.Method aqsGet = null;
        if (aqsOff < 0L) {
            try {
                aqsGet = AbstractQueuedSynchronizer.class.getDeclaredMethod("getState");
                aqsGet.setAccessible(true);
            } catch (Throwable ignored) {
                aqsGet = null;
            }
        }
        AQS_GET_STATE = aqsGet;

        java.lang.reflect.Method aqlsGet = null;
        if (aqlsOff < 0L) {
            try {
                aqlsGet = AbstractQueuedLongSynchronizer.class.getDeclaredMethod("getState");
                aqlsGet.setAccessible(true);
            } catch (Throwable ignored) {
                aqlsGet = null;
            }
        }
        AQLS_GET_STATE = aqlsGet;
    }

    private RewindAqsHooks() {
    }

    private static boolean canReadIntState() {
        return (UNSAFE != null && UNSAFE_GET_INT_VOLATILE != null && AQS_STATE_OFFSET >= 0L)
                || AQS_GET_STATE != null;
    }

    private static int readIntState(AbstractQueuedSynchronizer sync, int fallback) {
        try {
            if (UNSAFE != null && UNSAFE_GET_INT_VOLATILE != null && AQS_STATE_OFFSET >= 0L) {
                return ((Integer) UNSAFE_GET_INT_VOLATILE.invoke(UNSAFE, sync, AQS_STATE_OFFSET)).intValue();
            }
            if (AQS_GET_STATE != null) {
                return ((Integer) AQS_GET_STATE.invoke(sync)).intValue();
            }
        } catch (Throwable ignored) {
        }
        return fallback;
    }

    private static boolean canReadLongState() {
        return (UNSAFE != null && UNSAFE_GET_LONG_VOLATILE != null && AQLS_STATE_OFFSET >= 0L)
                || AQLS_GET_STATE != null;
    }

    private static long readLongState(AbstractQueuedLongSynchronizer sync, long fallback) {
        try {
            if (UNSAFE != null && UNSAFE_GET_LONG_VOLATILE != null && AQLS_STATE_OFFSET >= 0L) {
                return ((Long) UNSAFE_GET_LONG_VOLATILE.invoke(UNSAFE, sync, AQLS_STATE_OFFSET)).longValue();
            }
            if (AQLS_GET_STATE != null) {
                return ((Long) AQLS_GET_STATE.invoke(sync)).longValue();
            }
        } catch (Throwable ignored) {
        }
        return fallback;
    }

    // ---- exclusive, int ----

    public static void acquire(Object sync, int arg, String file, int line) {
        RewindScheduler sched = managedScheduler();
        if (sched == null) {
            ((AbstractQueuedSynchronizer) sync).acquire(arg);
            return;
        }
        acquireUninterruptibly(sched, sync, false, arg, "acquire", RewindLoc.fileLoc(file, line));
    }

    public static void acquireInterruptibly(Object sync, int arg, String file, int line)
            throws InterruptedException {
        RewindScheduler sched = managedScheduler();
        if (sched == null) {
            ((AbstractQueuedSynchronizer) sync).acquireInterruptibly(arg);
            return;
        }
        managedAcquire(sched, sync, false, arg, false, 0L, "acquireInterruptibly", RewindLoc.fileLoc(file, line));
    }

    public static boolean tryAcquireNanos(Object sync, int arg, long nanosTimeout, String file, int line)
            throws InterruptedException {
        RewindScheduler sched = managedScheduler();
        if (sched == null) {
            return ((AbstractQueuedSynchronizer) sync).tryAcquireNanos(arg, nanosTimeout);
        }
        return managedAcquire(sched, sync, false, arg, true, nanosTimeout, "tryAcquireNanos",
                RewindLoc.fileLoc(file, line));
    }

    public static boolean release(Object sync, int arg, String file, int line) {
        RewindScheduler sched = activeScheduler();
        if (sched == null) {
            return ((AbstractQueuedSynchronizer) sync).release(arg);
        }
        String loc = RewindLoc.fileLoc(file, line);
        if (!sched.shouldControlCurrentThread()) {
            boolean released = ((AbstractQueuedSynchronizer) sync).release(arg);
            if (released) {
                wakeWaiters(sched, sync, loc);
            }
            return released;
        }
        sched.onWeakMemOpAccess(OP_PREFIX, syncLabel(sync), "release", loc);
        boolean released = ((AbstractQueuedSynchronizer) sync).release(arg);
        if (released) {
            sched.onAqsRelease(sync);
            wakeWaiters(sched, sync, loc);
        }
        return released;
    }

    // ---- shared, int ----

    public static void acquireShared(Object sync, int arg, String file, int line) {
        RewindScheduler sched = managedScheduler();
        if (sched == null) {
            ((AbstractQueuedSynchronizer) sync).acquireShared(arg);
            return;
        }
        acquireUninterruptibly(sched, sync, true, arg, "acquireShared", RewindLoc.fileLoc(file, line));
    }

    public static void acquireSharedInterruptibly(Object sync, int arg, String file, int line)
            throws InterruptedException {
        RewindScheduler sched = managedScheduler();
        if (sched == null) {
            ((AbstractQueuedSynchronizer) sync).acquireSharedInterruptibly(arg);
            return;
        }
        managedAcquire(sched, sync, true, arg, false, 0L, "acquireSharedInterruptibly",
                RewindLoc.fileLoc(file, line));
    }

    public static boolean tryAcquireSharedNanos(Object sync, int arg, long nanosTimeout, String file, int line)
            throws InterruptedException {
        RewindScheduler sched = managedScheduler();
        if (sched == null) {
            return ((AbstractQueuedSynchronizer) sync).tryAcquireSharedNanos(arg, nanosTimeout);
        }
        return managedAcquire(sched, sync, true, arg, true, nanosTimeout, "tryAcquireSharedNanos",
                RewindLoc.fileLoc(file, line));
    }

    public static boolean releaseShared(Object sync, int arg, String file, int line) {
        RewindScheduler sched = activeScheduler();
        if (sched == null) {
            return ((AbstractQueuedSynchronizer) sync).releaseShared(arg);
        }
        String loc = RewindLoc.fileLoc(file, line);
        AbstractQueuedSynchronizer aqs = (AbstractQueuedSynchronizer) sync;
        if (!sched.shouldControlCurrentThread()) {
            boolean released = aqs.releaseShared(arg);
            if (released) {
                wakeWaiters(sched, sync, loc);
            }
            return released;
        }
        sched.onWeakMemOpAccess(OP_PREFIX, syncLabel(sync), "releaseShared", loc);
        boolean trackState = canReadIntState();
        int stateBefore = trackState ? readIntState(aqs, 0) : 0;
        boolean released = aqs.releaseShared(arg);
        boolean stateChanged = trackState && readIntState(aqs, stateBefore) != stateBefore;
        if (released || stateChanged) {
            sched.onAqsRelease(sync);
        }
        if (released) {
            wakeWaiters(sched, sync, loc);
        }
        return released;
    }

    // ---- exclusive, long (AbstractQueuedLongSynchronizer) ----

    public static void acquire(Object sync, long arg, String file, int line) {
        RewindScheduler sched = managedScheduler();
        if (sched == null) {
            ((AbstractQueuedLongSynchronizer) sync).acquire(arg);
            return;
        }
        acquireUninterruptibly(sched, sync, false, arg, "acquire", RewindLoc.fileLoc(file, line));
    }

    public static void acquireInterruptibly(Object sync, long arg, String file, int line)
            throws InterruptedException {
        RewindScheduler sched = managedScheduler();
        if (sched == null) {
            ((AbstractQueuedLongSynchronizer) sync).acquireInterruptibly(arg);
            return;
        }
        managedAcquire(sched, sync, false, arg, false, 0L, "acquireInterruptibly", RewindLoc.fileLoc(file, line));
    }

    public static boolean tryAcquireNanos(Object sync, long arg, long nanosTimeout, String file, int line)
            throws InterruptedException {
        RewindScheduler sched = managedScheduler();
        if (sched == null) {
            return ((AbstractQueuedLongSynchronizer) sync).tryAcquireNanos(arg, nanosTimeout);
        }
        return managedAcquire(sched, sync, false, arg, true, nanosTimeout, "tryAcquireNanos",
                RewindLoc.fileLoc(file, line));
    }

    public static boolean release(Object sync, long arg, String file, int line) {
        RewindScheduler sched = activeScheduler();
        if (sched == null) {
            return ((AbstractQueuedLongSynchronizer) sync).release(arg);
        }
        String loc = RewindLoc.fileLoc(file, line);
        if (!sched.shouldControlCurrentThread()) {
            boolean released = ((AbstractQueuedLongSynchronizer) sync).release(arg);
            if (released) {
                wakeWaiters(sched, sync, loc);
            }
            return released;
        }
        sched.onWeakMemOpAccess(OP_PREFIX, syncLabel(sync), "release", loc);
        boolean released = ((AbstractQueuedLongSynchronizer) sync).release(arg);
        if (released) {
            sched.onAqsRelease(sync);
            wakeWaiters(sched, sync, loc);
        }
        return released;
    }

    // ---- shared, long ----

    public static void acquireShared(Object sync, long arg, String file, int line) {
        RewindScheduler sched = managedScheduler();
        if (sched == null) {
            ((AbstractQueuedLongSynchronizer) sync).acquireShared(arg);
            return;
        }
        acquireUninterruptibly(sched, sync, true, arg, "acquireShared", RewindLoc.fileLoc(file, line));
    }

    public static void acquireSharedInterruptibly(Object sync, long arg, String file, int line)
            throws InterruptedException {
        RewindScheduler sched = managedScheduler();
        if (sched == null) {
            ((AbstractQueuedLongSynchronizer) sync).acquireSharedInterruptibly(arg);
            return;
        }
        managedAcquire(sched, sync, true, arg, false, 0L, "acquireSharedInterruptibly",
                RewindLoc.fileLoc(file, line));
    }

    public static boolean tryAcquireSharedNanos(Object sync, long arg, long nanosTimeout, String file, int line)
            throws InterruptedException {
        RewindScheduler sched = managedScheduler();
        if (sched == null) {
            return ((AbstractQueuedLongSynchronizer) sync).tryAcquireSharedNanos(arg, nanosTimeout);
        }
        return managedAcquire(sched, sync, true, arg, true, nanosTimeout, "tryAcquireSharedNanos",
                RewindLoc.fileLoc(file, line));
    }

    public static boolean releaseShared(Object sync, long arg, String file, int line) {
        RewindScheduler sched = activeScheduler();
        if (sched == null) {
            return ((AbstractQueuedLongSynchronizer) sync).releaseShared(arg);
        }
        String loc = RewindLoc.fileLoc(file, line);
        AbstractQueuedLongSynchronizer aqs = (AbstractQueuedLongSynchronizer) sync;
        if (!sched.shouldControlCurrentThread()) {
            boolean released = aqs.releaseShared(arg);
            if (released) {
                wakeWaiters(sched, sync, loc);
            }
            return released;
        }
        sched.onWeakMemOpAccess(OP_PREFIX, syncLabel(sync), "releaseShared", loc);
        boolean trackState = canReadLongState();
        long stateBefore = trackState ? readLongState(aqs, 0L) : 0L;
        boolean released = aqs.releaseShared(arg);
        boolean stateChanged = trackState && readLongState(aqs, stateBefore) != stateBefore;
        if (released || stateChanged) {
            sched.onAqsRelease(sync);
        }
        if (released) {
            wakeWaiters(sched, sync, loc);
        }
        return released;
    }

    // ---- queue queries (both synchronizer kinds) ----

    public static boolean hasQueuedThreads(Object sync) {
        boolean real = sync instanceof AbstractQueuedSynchronizer
                ? ((AbstractQueuedSynchronizer) sync).hasQueuedThreads()
                : ((AbstractQueuedLongSynchronizer) sync).hasQueuedThreads();
        return real || registeredWaiterCount(sync, null) > 0;
    }

    public static boolean hasQueuedPredecessors(Object sync) {
        boolean real = sync instanceof AbstractQueuedSynchronizer
                ? ((AbstractQueuedSynchronizer) sync).hasQueuedPredecessors()
                : ((AbstractQueuedLongSynchronizer) sync).hasQueuedPredecessors();
        return real || registeredWaiterCount(sync, Thread.currentThread()) > 0;
    }

    public static int getQueueLength(Object sync) {
        int real = sync instanceof AbstractQueuedSynchronizer
                ? ((AbstractQueuedSynchronizer) sync).getQueueLength()
                : ((AbstractQueuedLongSynchronizer) sync).getQueueLength();
        return real + registeredWaiterCount(sync, null);
    }

    // ---- implementation ----

    private static RewindScheduler activeScheduler() {
        if (!RewindScheduler.isActive()) {
            return null;
        }
        return RewindScheduler.current();
    }

    private static RewindScheduler managedScheduler() {
        RewindScheduler sched = activeScheduler();
        if (sched != null && sched.shouldControlCurrentThread()) {
            return sched;
        }
        return null;
    }

    /** acquire/acquireShared ignore interrupts while waiting and re-assert the status once they hold it. */
    private static void acquireUninterruptibly(
            RewindScheduler sched, Object sync, boolean shared, long arg, String op, String loc) {
        boolean interrupted = false;
        try {
            while (true) {
                try {
                    managedAcquire(sched, sync, shared, arg, false, 0L, op, loc);
                    return;
                } catch (InterruptedException ie) {
                    // The non-blocking attempt consumed the interrupt status without trying: try again.
                    interrupted = true;
                }
            }
        } finally {
            if (interrupted) {
                Thread.currentThread().interrupt();
            }
        }
    }

    /**
     * Register as a waiter first, so a release between a failed attempt and the park is never lost (it leaves an
     * unpark permit), then: scheduling point, attempt, park through the scheduler; repeat.
     */
    private static boolean managedAcquire(
            RewindScheduler sched, Object sync, boolean shared, long arg,
            boolean timed, long nanosTimeout, String op, String loc) throws InterruptedException {
        String label = syncLabel(sync);
        long deadline = timed ? satAdd(sched.getVirtualTimeNs(), nanosTimeout) : 0L;
        Thread me = Thread.currentThread();
        int stalledTimedParks = 0;
        boolean acquired = false;
        register(sync, me);
        try {
            while (true) {
                sched.onWeakMemOpAccess(OP_PREFIX, label, op, loc);
                if (RewindHooks.threadInterrupted()) {
                    throw new InterruptedException();
                }
                if (attempt(sync, shared, arg)) {
                    sched.onAqsAcquire(sync);
                    acquired = true;
                    return true;
                }
                long parkNs = -1L;
                long before = 0L;
                if (timed) {
                    before = sched.getVirtualTimeNs();
                    parkNs = deadline - before;
                    if (parkNs <= 0L || stalledTimedParks >= MAX_STALLED_TIMED_PARKS) {
                        return false;
                    }
                }
                sched.park(parkNs, false, loc);
                boolean signalled = takeSignal(me);
                if (timed) {
                    // A timed park the scheduler ends with no release and no virtual time passing is a shortened
                    // timeout (sleep-scale perturbation, factor 0): after a few, the acquire times out instead of
                    // spinning. Chaos spurious wakeups come at most twice in a row and do not reach the limit.
                    boolean stalled = !signalled && !me.isInterrupted() && sched.getVirtualTimeNs() == before;
                    stalledTimedParks = stalled ? stalledTimedParks + 1 : 0;
                }
            }
        } finally {
            unregister(sched, sync, me, !acquired || shared, loc);
        }
    }

    private static boolean takeSignal(Thread t) {
        synchronized (WAITERS) {
            return SIGNALLED.remove(t) != null;
        }
    }

    /** The public non-blocking attempt; throws InterruptedException (clearing the status) when interrupted. */
    private static boolean attempt(Object sync, boolean shared, long arg) throws InterruptedException {
        if (sync instanceof AbstractQueuedSynchronizer) {
            AbstractQueuedSynchronizer s = (AbstractQueuedSynchronizer) sync;
            return shared ? s.tryAcquireSharedNanos((int) arg, 0L) : s.tryAcquireNanos((int) arg, 0L);
        }
        AbstractQueuedLongSynchronizer s = (AbstractQueuedLongSynchronizer) sync;
        return shared ? s.tryAcquireSharedNanos(arg, 0L) : s.tryAcquireNanos(arg, 0L);
    }

    private static void wakeWaiters(RewindScheduler sched, Object sync, String loc) {
        ArrayList<Thread> targets;
        synchronized (WAITERS) {
            ArrayList<Thread> list = WAITERS.get(sync);
            if (list == null || list.isEmpty()) {
                return;
            }
            targets = new ArrayList<Thread>(list);
            for (Thread t : targets) {
                SIGNALLED.put(t, Boolean.TRUE);
            }
        }
        Thread me = Thread.currentThread();
        for (Thread t : targets) {
            if (t != me) {
                sched.unparkWithoutHb(t, loc);
            }
        }
    }

    private static void register(Object sync, Thread t) {
        synchronized (WAITERS) {
            ArrayList<Thread> list = WAITERS.get(sync);
            if (list == null) {
                list = new ArrayList<Thread>(2);
                WAITERS.put(sync, list);
            }
            list.add(t);
        }
    }

    private static void unregister(
            RewindScheduler sched, Object sync, Thread t, boolean wakeSuccessors, String loc) {
        ArrayList<Thread> targets = null;
        synchronized (WAITERS) {
            boolean wasSignalled = SIGNALLED.remove(t) != null;
            ArrayList<Thread> list = WAITERS.get(sync);
            if (list == null) {
                return;
            }
            int idx = identityIndexOf(list, t);
            if (idx < 0) {
                return;
            }
            list.remove(idx);
            if (list.isEmpty()) {
                WAITERS.remove(sync);
                return;
            }
            if (wakeSuccessors && (idx == 0 || wasSignalled || idx < list.size())) {
                targets = new ArrayList<Thread>(list);
                for (Thread w : targets) {
                    SIGNALLED.put(w, Boolean.TRUE);
                }
            }
        }
        if (targets != null) {
            for (Thread w : targets) {
                if (w != t) {
                    sched.unparkWithoutHb(w, loc);
                }
            }
        }
    }

    /** Registered waiters; with {@code self} non-null, those registered before it (all of them if it is not). */
    private static int registeredWaiterCount(Object sync, Thread self) {
        synchronized (WAITERS) {
            ArrayList<Thread> list = WAITERS.get(sync);
            if (list == null) {
                return 0;
            }
            if (self == null) {
                return list.size();
            }
            int idx = identityIndexOf(list, self);
            return idx < 0 ? list.size() : idx;
        }
    }

    private static int identityIndexOf(ArrayList<Thread> list, Thread target) {
        for (int i = 0, n = list.size(); i < n; i++) {
            if (list.get(i) == target) {
                return i;
            }
        }
        return -1;
    }

    /** Test seam: registered managed waiters of {@code sync}. */
    static int waiterCountForTest(Object sync) {
        return registeredWaiterCount(sync, null);
    }

    private static String syncLabel(Object sync) {
        if (sync == null) {
            throw new NullPointerException();
        }
        return sync.getClass().getName();
    }

    private static long satAdd(long a, long b) {
        long r = a + b;
        if (((a ^ r) & (b ^ r)) < 0) {
            return a < 0 ? Long.MIN_VALUE : Long.MAX_VALUE;
        }
        return r;
    }
}
