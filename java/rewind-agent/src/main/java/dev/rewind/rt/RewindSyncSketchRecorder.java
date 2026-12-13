package dev.rewind.rt;

import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Comparator;
import java.util.HashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.ConcurrentLinkedQueue;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicIntegerArray;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.atomic.AtomicLongArray;

/**
 * Tier 2 synchronization sketch recorder ({@code mode=profile,tier=tier2}).
 *
 * <p>Uses per-thread pre-allocated ring buffers for a zero-allocation hot path,
 * adaptive sampling under extreme lock contention, and failure-only shutdown
 * flushing to {@code rewind-sync-sketch/v1} JSON. Direct imports are restricted
 * to {@code java.base} for bootstrap classloader safety.
 */
public final class RewindSyncSketchRecorder {

    public static final String SCHEMA_VERSION = "rewind-sync-sketch/v1";
    public static final int PER_THREAD_CAP = 512;
    private static final int PER_THREAD_MASK = PER_THREAD_CAP - 1;
    private static final int MAX_RETAINED_EVENTS = 4096;
    private static final int DEFAULT_WINDOW_SIZE = 64;
    private static final int MAX_THREAD_RINGS = 4096;
    private static final long ADAPTIVE_WINDOW_LOCK_THRESHOLD = 4096L;
    private static final long ADAPTIVE_WINDOW_NANOS = 10_000_000L;

    private static final byte KIND_THREAD_START = 1;
    private static final byte KIND_THREAD_END = 2;
    private static final byte KIND_LOCK_ACQUIRE = 3;
    private static final byte KIND_LOCK_RELEASE = 4;
    private static final byte KIND_EXECUTOR_ENQUEUE = 5;
    private static final byte KIND_EXECUTOR_DEQUEUE = 6;
    private static final byte KIND_FUTURE_REGISTER = 7;
    private static final byte KIND_FUTURE_COMPLETE = 8;

    private static final Object STATE_LOCK = new Object();
    private static final AtomicBoolean SHUTDOWN_HOOK_REGISTERED = new AtomicBoolean(false);
    private static final AtomicBoolean FAILED = new AtomicBoolean(false);
    private static final AtomicBoolean FLUSHED = new AtomicBoolean(false);
    private static final AtomicLong LOGICAL_CLOCK = new AtomicLong(0L);
    private static final AtomicLong SKIPPED_BY_SAMPLING = new AtomicLong(0L);
    private static final AtomicInteger GENERATION = new AtomicInteger(1);
    private static final AtomicInteger RING_COUNT = new AtomicInteger(0);
    /** A2:PROF-04: how far down the ring list a new thread looks for a dead thread's ring to evict. */
    private static final int EVICTION_SCAN_LIMIT = 64;
    /** Threads that got no retained ring (limit reached, no dead ring to evict) and their events. */
    private static final AtomicLong EXCLUDED_THREADS = new AtomicLong(0L);
    private static final AtomicLong EXCLUDED_EVENTS = new AtomicLong(0L);
    /** Rings of exited threads evicted to make room for newer threads, and the events they held. */
    private static final AtomicLong EVICTED_RINGS = new AtomicLong(0L);
    private static final AtomicLong EVICTED_EVENTS = new AtomicLong(0L);

    private static final ConcurrentLinkedQueue<ThreadRing> THREAD_RINGS = new ConcurrentLinkedQueue<ThreadRing>();
    private static final ThreadLocal<ThreadRing> LOCAL_RING = new ThreadLocal<ThreadRing>();

    private static final int RECENT_CAP = 2048;
    private static final int RECENT_MASK = RECENT_CAP - 1;
    private static final AtomicIntegerArray RECENT_ENQUEUES = new AtomicIntegerArray(RECENT_CAP);
    private static final AtomicInteger RECENT_ENQUEUE_IDX = new AtomicInteger(0);
    private static final AtomicLongArray STARTED_CHILD_TIDS = new AtomicLongArray(RECENT_CAP);
    private static final AtomicInteger STARTED_CHILD_IDX = new AtomicInteger(0);

    private static volatile boolean disabled = false;
    private static volatile boolean configured = false;
    private static volatile boolean enabled = false;
    private static volatile Path sketchOut = null;
    private static volatile int configuredSampleRate = 1;
    private static volatile boolean forcedSampleRate = false;
    private static volatile int adaptiveSampleRate = 1;
    private static volatile boolean autoSampled = false;
    private static volatile int windowSize = DEFAULT_WINDOW_SIZE;

    private static volatile String failureTarget = null;
    private static volatile long failureLogicalClock = 0L;
    private static volatile boolean uncaughtHandlerInstalled = false;
    private static volatile Thread.UncaughtExceptionHandler priorUncaughtHandler = null;

    static final class ThreadRing {
        final int generation;
        final long tid;
        final String tidStr;
        final String threadName;
        /** False when the thread got no slot in {@link #THREAD_RINGS}: its events are counted, not stored. */
        final boolean retained;
        final java.lang.ref.WeakReference<Thread> owner;
        final long[] clocks;
        final byte[] kinds;
        final Class<?>[] resTypes;
        final int[] resHashes;
        final String[] locs;
        final long[] peerIds;
        final String[] peerNames;
        final int[] taskHashes;

        long writeCount = 0L;
        volatile long published = 0L;
        int runDepth = 0;
        long acquireCounter = 0L;
        long releaseCounter = 0L;
        /**
         * A1:SK-05: locks this thread acquired while sampling was on (innermost last), each with the sampling
         * decision taken at acquisition, so the matching release keeps or drops the same pair. Allocated lazily.
         */
        Object[] heldLocks;
        boolean[] heldSampled;
        int heldDepth = 0;
        long windowStartNanos = 0L;
        long windowLockEvents = 0L;

        ThreadRing(int generation, Thread thread, boolean retained) {
            this.generation = generation;
            this.tid = thread.getId();
            this.tidStr = "T" + tid;
            String name = thread.getName();
            this.threadName = name != null ? name : this.tidStr;
            this.retained = retained;
            this.owner = new java.lang.ref.WeakReference<Thread>(thread);
            int cap = retained ? PER_THREAD_CAP : 0;
            this.clocks = new long[cap];
            this.kinds = new byte[cap];
            this.resTypes = new Class<?>[cap];
            this.resHashes = new int[cap];
            this.locs = new String[cap];
            this.peerIds = new long[cap];
            this.peerNames = new String[cap];
            this.taskHashes = new int[cap];
        }
    }

    private static final class MaterializedEvent {
        long seq;
        final long logicalClock;
        final String tid;
        final byte kindByte;
        final String kind;
        final String resource;
        final String loc;
        final String peerTid;
        final String taskId;
        String detail;

        MaterializedEvent(
                long logicalClock,
                String tid,
                byte kindByte,
                String kind,
                String resource,
                String loc,
                String peerTid,
                String taskId,
                String detail
        ) {
            this.logicalClock = logicalClock;
            this.tid = tid;
            this.kindByte = kindByte;
            this.kind = kind;
            this.resource = resource;
            this.loc = loc;
            this.peerTid = peerTid;
            this.taskId = taskId;
            this.detail = detail;
        }
    }

    private static final class OrderingEdge {
        final long fromSeq;
        final long toSeq;
        final String fromTid;
        final String toTid;
        final String fromLoc;
        final String toLoc;
        final String resource;
        final String edgeKind;

        OrderingEdge(
                long fromSeq,
                long toSeq,
                String fromTid,
                String toTid,
                String fromLoc,
                String toLoc,
                String resource,
                String edgeKind
        ) {
            this.fromSeq = fromSeq;
            this.toSeq = toSeq;
            this.fromTid = fromTid;
            this.toTid = toTid;
            this.fromLoc = fromLoc;
            this.toLoc = toLoc;
            this.resource = resource;
            this.edgeKind = edgeKind;
        }

        @Override
        public boolean equals(Object o) {
            if (this == o) return true;
            if (!(o instanceof OrderingEdge)) return false;
            OrderingEdge that = (OrderingEdge) o;
            return fromSeq == that.fromSeq
                    && toSeq == that.toSeq
                    && eq(fromTid, that.fromTid)
                    && eq(toTid, that.toTid)
                    && eq(fromLoc, that.fromLoc)
                    && eq(toLoc, that.toLoc)
                    && eq(resource, that.resource)
                    && eq(edgeKind, that.edgeKind);
        }

        @Override
        public int hashCode() {
            int h = Long.hashCode(fromSeq);
            h = 31 * h + Long.hashCode(toSeq);
            h = 31 * h + (fromTid != null ? fromTid.hashCode() : 0);
            h = 31 * h + (toTid != null ? toTid.hashCode() : 0);
            h = 31 * h + (edgeKind != null ? edgeKind.hashCode() : 0);
            h = 31 * h + (resource != null ? resource.hashCode() : 0);
            return h;
        }

        private static boolean eq(String a, String b) {
            return a == null ? b == null : a.equals(b);
        }
    }

    private RewindSyncSketchRecorder() {
    }

    public static void configure(Path out, int sampleRate, int winSize) {
        synchronized (STATE_LOCK) {
            try {
                if (isKillSwitchOffLocal()) {
                    disableInternal();
                    return;
                }
                disabled = false;
                sketchOut = out;
                int resolvedRate = sampleRate > 0
                        ? sampleRate
                        : parsePositiveInt(
                                sysPropOrEnvLocal("rewind.sketchSampleRate", "REWIND_SKETCH_SAMPLE_RATE"),
                                1
                        );
                if (resolvedRate < 1) {
                    resolvedRate = 1;
                }
                configuredSampleRate = resolvedRate;
                forcedSampleRate = resolvedRate > 1;
                adaptiveSampleRate = resolvedRate;
                autoSampled = false;

                int resolvedWindow = winSize > 0
                        ? winSize
                        : parsePositiveInt(
                                sysPropOrEnvLocal("rewind.sketchWindowSize", "REWIND_SKETCH_WINDOW_SIZE"),
                                DEFAULT_WINDOW_SIZE
                        );
                windowSize = resolvedWindow > 0 ? resolvedWindow : DEFAULT_WINDOW_SIZE;
                configured = true;
            } catch (Throwable t) {
                disableInternal();
            }
        }
    }

    public static void start() {
        synchronized (STATE_LOCK) {
            try {
                if (isKillSwitchOffLocal()) {
                    disableInternal();
                    return;
                }
                if (disabled || enabled) {
                    return;
                }
                if (!configured) {
                    configure(sketchOut, configuredSampleRate, windowSize);
                    if (disabled) {
                        return;
                    }
                }
                enabled = true;
                registerShutdownHookOnce();
                installUncaughtHandler();
            } catch (Throwable t) {
                disableInternal();
            }
        }
    }

    public static boolean isEnabled() {
        return enabled && !disabled;
    }

    public static boolean hasFailure() {
        return FAILED.get();
    }

    public static void markFailure(String target, Throwable cause) {
        if (!isEnabled()) {
            return;
        }
        try {
            if (FAILED.compareAndSet(false, true)) {
                failureLogicalClock = LOGICAL_CLOCK.get();
                if (target != null && !isBlankLocal(target)) {
                    failureTarget = target;
                } else if (cause != null) {
                    failureTarget = cause.getClass().getName();
                }
            } else if (failureTarget == null && target != null) {
                failureTarget = target;
            }
        } catch (Throwable t) {
            disableInternal();
        }
    }

    public static void flushNow() {
        if (!FAILED.get() || disabled) {
            return;
        }
        Path out = sketchOut;
        if (out == null) {
            return;
        }
        try {
            if (!FLUSHED.compareAndSet(false, true)) {
                return;
            }
            // A2:PROF-05: freeze writers before reading their rings. Every hook re-checks
            // isEnabled() and then emits at most one event, so after this volatile write each
            // thread can complete at most one more write, and that write lands in the oldest slot
            // of its (full) ring, which buildSketchJson() never reads. Nothing records after a
            // flush anyway: FLUSHED makes it the only export of this JVM.
            enabled = false;
            String json = buildSketchJson();
            RewindProfileRecorder.atomicWriteUtf8(out, json);
        } catch (Throwable t) {
            disableInternal();
        }
    }

    public static void resetForTests() {
        synchronized (STATE_LOCK) {
            restoreUncaughtHandler();
            GENERATION.incrementAndGet();
            THREAD_RINGS.clear();
            RING_COUNT.set(0);
            EXCLUDED_THREADS.set(0L);
            EXCLUDED_EVENTS.set(0L);
            EVICTED_RINGS.set(0L);
            EVICTED_EVENTS.set(0L);
            LOCAL_RING.remove();
            for (int i = 0; i < RECENT_CAP; i++) {
                RECENT_ENQUEUES.set(i, 0);
                STARTED_CHILD_TIDS.set(i, 0L);
            }
            RECENT_ENQUEUE_IDX.set(0);
            STARTED_CHILD_IDX.set(0);
            LOGICAL_CLOCK.set(0L);
            SKIPPED_BY_SAMPLING.set(0L);
            FAILED.set(false);
            FLUSHED.set(false);
            disabled = false;
            configured = false;
            enabled = false;
            sketchOut = null;
            configuredSampleRate = 1;
            forcedSampleRate = false;
            adaptiveSampleRate = 1;
            autoSampled = false;
            windowSize = DEFAULT_WINDOW_SIZE;
            failureTarget = null;
            failureLogicalClock = 0L;
        }
    }

    // -------------------------------------------------------------------------
    // Hot-path bytecode hook entry points (zero allocations, fail-safe)
    // -------------------------------------------------------------------------

    public static void onMonitorEnter(Object lock, String loc) {
        recordLock(KIND_LOCK_ACQUIRE, lock, loc, true);
    }

    public static void onMonitorExit(Object lock, String loc) {
        recordLock(KIND_LOCK_RELEASE, lock, loc, false);
    }

    public static void onLockAcquire(Object lock, String loc) {
        recordLock(KIND_LOCK_ACQUIRE, lock, loc, true);
    }

    public static void onLockRelease(Object lock, String loc) {
        recordLock(KIND_LOCK_RELEASE, lock, loc, false);
    }

    /** A1:SK-01: called after {@code tryLock}; records an acquisition only when it succeeded. Returns the result. */
    public static boolean onLockTryAcquire(Object lock, boolean acquired, String loc) {
        if (acquired) {
            recordLock(KIND_LOCK_ACQUIRE, lock, loc, true);
        }
        return acquired;
    }

    /**
     * A1:SK-01: called after {@code CompletableFuture.complete/completeExceptionally}; records the completion only
     * when this call completed the future. Returns the result.
     */
    public static boolean onFutureCompleteResult(Object future, Object value, boolean completed, String loc) {
        if (completed) {
            onFutureComplete(future, loc);
        }
        return completed;
    }

    public static void onThreadStart(Object threadObj, String loc) {
        if (!isEnabled()) {
            return;
        }
        try {
            long childTid = 0L;
            String childName = null;
            Class<?> resType = Thread.class;
            if (threadObj instanceof Thread) {
                Thread t = (Thread) threadObj;
                childTid = t.getId();
                childName = t.getName();
                resType = t.getClass();
                if (childTid > 0L) {
                    recordStartedChildTid(childTid);
                }
            } else if (threadObj != null) {
                resType = threadObj.getClass();
            }
            ThreadRing ring = getOrCreateRing();
            if (ring == null) {
                return;
            }
            emitToRing(
                    ring,
                    KIND_THREAD_START,
                    resType,
                    safeHash(threadObj),
                    loc,
                    childTid,
                    childName,
                    0
            );
        } catch (Throwable t) {
            disableInternal();
        }
    }

    public static void onExecutorEnqueue(Object task, String loc) {
        if (!isEnabled()) {
            return;
        }
        try {
            int taskHash = safeHash(task);
            if (task != null) {
                recordRecentEnqueue(taskHash);
            }
            ThreadRing ring = getOrCreateRing();
            if (ring == null) {
                return;
            }
            emitToRing(
                    ring,
                    KIND_EXECUTOR_ENQUEUE,
                    task != null ? task.getClass() : null,
                    taskHash,
                    loc,
                    0L,
                    null,
                    taskHash
            );
        } catch (Throwable t) {
            disableInternal();
        }
    }

    public static void onTaskEntry(Object task, String loc) {
        if (!isEnabled()) {
            return;
        }
        try {
            ThreadRing ring = getOrCreateRing();
            if (ring == null) {
                return;
            }
            ring.runDepth++;
            if (task != null) {
                int taskHash = safeHash(task);
                if (consumeRecentEnqueue(taskHash)) {
                    emitToRing(
                            ring,
                            KIND_EXECUTOR_DEQUEUE,
                            task.getClass(),
                            taskHash,
                            loc,
                            0L,
                            null,
                            taskHash
                    );
                }
            }
        } catch (Throwable t) {
            disableInternal();
        }
    }

    public static void onTaskExit(Object task, String loc) {
        if (!isEnabled()) {
            return;
        }
        try {
            ThreadRing ring = LOCAL_RING.get();
            if (ring == null || ring.generation != GENERATION.get()) {
                return;
            }
            if (ring.runDepth > 0) {
                ring.runDepth--;
                if (ring.runDepth == 0 && consumeStartedChildTid(ring.tid)) {
                    emitToRing(
                            ring,
                            KIND_THREAD_END,
                            Thread.class,
                            safeHash(Thread.currentThread()),
                            loc,
                            0L,
                            ring.threadName,
                            0
                    );
                }
            }
        } catch (Throwable t) {
            disableInternal();
        }
    }

    public static void onFutureRegister(Object future, String loc) {
        if (!isEnabled() || future == null) {
            return;
        }
        try {
            ThreadRing ring = getOrCreateRing();
            if (ring == null) {
                return;
            }
            int hash = safeHash(future);
            emitToRing(
                    ring,
                    KIND_FUTURE_REGISTER,
                    future.getClass(),
                    hash,
                    loc,
                    0L,
                    null,
                    hash
            );
        } catch (Throwable t) {
            disableInternal();
        }
    }

    public static void onFutureComplete(Object future, String loc) {
        if (!isEnabled() || future == null) {
            return;
        }
        try {
            ThreadRing ring = getOrCreateRing();
            if (ring == null) {
                return;
            }
            int hash = safeHash(future);
            emitToRing(
                    ring,
                    KIND_FUTURE_COMPLETE,
                    future.getClass(),
                    hash,
                    loc,
                    0L,
                    null,
                    hash
            );
        } catch (Throwable t) {
            disableInternal();
        }
    }

    // -------------------------------------------------------------------------
    // Internal hot-path helpers
    // -------------------------------------------------------------------------

    private static void recordLock(byte kind, Object lock, String loc, boolean isAcquire) {
        if (!isEnabled()) {
            return;
        }
        try {
            ThreadRing ring = getOrCreateRing();
            if (ring == null) {
                return;
            }
            if (!forcedSampleRate) {
                long winCount = ++ring.windowLockEvents;
                if (winCount == 1L) {
                    ring.windowStartNanos = System.nanoTime();
                } else if (winCount >= ADAPTIVE_WINDOW_LOCK_THRESHOLD) {
                    long now = System.nanoTime();
                    long start = ring.windowStartNanos;
                    ring.windowLockEvents = 0L;
                    ring.windowStartNanos = now;
                    if (start != 0L && (now - start) < ADAPTIVE_WINDOW_NANOS) {
                        stepUpAdaptiveRate();
                    }
                }
            }
            int rate = forcedSampleRate ? configuredSampleRate : adaptiveSampleRate;
            // A1:SK-05: sample acquisitions; a release keeps the decision of its own acquisition (independent
            // release counters kept acquire(A) with release(B) of a nested A/B section).
            boolean sampled;
            if (isAcquire) {
                long seq = ring.acquireCounter++;
                sampled = rate <= 1 || (seq % rate) == 0L;
                if (rate > 1) {
                    pushHeldLock(ring, lock, sampled);
                }
            } else {
                ring.releaseCounter++;
                sampled = popHeldLockSampled(ring, lock);
            }
            if (!sampled) {
                SKIPPED_BY_SAMPLING.incrementAndGet();
                return;
            }
            emitToRing(
                    ring,
                    kind,
                    lock != null ? lock.getClass() : null,
                    safeHash(lock),
                    loc,
                    0L,
                    null,
                    0
            );
        } catch (Throwable t) {
            disableInternal();
        }
    }

    private static final int HELD_LOCK_CAP = 32;

    /**
     * Remembers the sampling decision for a lock acquired while sampling is on. Past the cap the acquisition is
     * not remembered; it must then be recorded, because its release (not found) is recorded too.
     */
    private static void pushHeldLock(ThreadRing ring, Object lock, boolean sampled) {
        if (ring.heldLocks == null) {
            ring.heldLocks = new Object[HELD_LOCK_CAP];
            ring.heldSampled = new boolean[HELD_LOCK_CAP];
        }
        int d = ring.heldDepth;
        if (d < HELD_LOCK_CAP) {
            ring.heldLocks[d] = lock;
            ring.heldSampled[d] = sampled;
            ring.heldDepth = d + 1;
        }
    }

    /** Sampling decision of the innermost remembered acquisition of {@code lock} (removed); true if none. */
    private static boolean popHeldLockSampled(ThreadRing ring, Object lock) {
        Object[] held = ring.heldLocks;
        for (int i = ring.heldDepth - 1; i >= 0; i--) {
            if (held[i] == lock) {
                boolean sampled = ring.heldSampled[i];
                int last = ring.heldDepth - 1;
                for (int j = i; j < last; j++) {
                    held[j] = held[j + 1];
                    ring.heldSampled[j] = ring.heldSampled[j + 1];
                }
                held[last] = null;
                ring.heldDepth = last;
                return sampled;
            }
        }
        return true;
    }

    private static void stepUpAdaptiveRate() {
        int cur = adaptiveSampleRate;
        int next;
        if (cur < 2) {
            next = 2;
        } else if (cur < 4) {
            next = 4;
        } else if (cur < 8) {
            next = 8;
        } else if (cur < 16) {
            next = 16;
        } else if (cur < 64) {
            next = 64;
        } else {
            return;
        }
        adaptiveSampleRate = next;
        autoSampled = true;
    }

    private static ThreadRing getOrCreateRing() {
        int gen = GENERATION.get();
        ThreadRing ring = LOCAL_RING.get();
        if (ring != null && ring.generation == gen) {
            return ring;
        }
        // A2:PROF-04: reserve a retained slot atomically BEFORE allocating the ~20 KiB ring. Past the
        // limit, recycle the slot of an exited thread (newest evidence wins; not once a failure has
        // been marked, so post-failure teardown threads cannot push out pre-failure evidence).
        // Otherwise the thread gets an unretained zero-capacity ring and its events are counted.
        Thread cur = Thread.currentThread();
        boolean retained = reserveRingSlot() || (!FAILED.get() && evictExitedThreadRing());
        ThreadRing created = new ThreadRing(gen, cur, retained);
        LOCAL_RING.set(created);
        if (retained) {
            THREAD_RINGS.add(created);
        } else {
            EXCLUDED_THREADS.incrementAndGet();
        }
        return created;
    }

    private static boolean reserveRingSlot() {
        while (true) {
            int n = RING_COUNT.get();
            if (n >= MAX_THREAD_RINGS) {
                return false;
            }
            if (RING_COUNT.compareAndSet(n, n + 1)) {
                return true;
            }
        }
    }

    /** Removes one ring whose owner thread has exited; its slot passes to the caller. */
    private static boolean evictExitedThreadRing() {
        int scanned = 0;
        for (ThreadRing r : THREAD_RINGS) {
            if (++scanned > EVICTION_SCAN_LIMIT) {
                return false;
            }
            Thread owner = r.owner.get();
            if ((owner == null || !owner.isAlive()) && THREAD_RINGS.remove(r)) {
                EVICTED_RINGS.incrementAndGet();
                EVICTED_EVENTS.addAndGet(r.published);
                return true;
            }
        }
        return false;
    }

    private static void emitToRing(
            ThreadRing ring,
            byte kind,
            Class<?> resType,
            int resHash,
            String loc,
            long peerId,
            String peerName,
            int taskHash
    ) {
        if (!ring.retained) {
            EXCLUDED_EVENTS.incrementAndGet();
            return;
        }
        long wc = ring.writeCount;
        int idx = (int) (wc & PER_THREAD_MASK);
        long clock = LOGICAL_CLOCK.incrementAndGet();
        ring.kinds[idx] = kind;
        ring.resTypes[idx] = resType;
        ring.resHashes[idx] = resHash;
        ring.locs[idx] = loc;
        ring.peerIds[idx] = peerId;
        ring.peerNames[idx] = peerName;
        ring.taskHashes[idx] = taskHash;
        ring.clocks[idx] = clock;
        ring.writeCount = wc + 1L;
        ring.published = wc + 1L;
    }

    private static int safeHash(Object obj) {
        if (obj == null) {
            return 0;
        }
        int h = System.identityHashCode(obj);
        return h == 0 ? 1 : h;
    }

    private static void recordRecentEnqueue(int taskHash) {
        if (taskHash == 0) {
            return;
        }
        int base = (taskHash * 0x9E3779B9) >>> 21;
        for (int i = 0; i < 8; i++) {
            int slot = (base + i) & RECENT_MASK;
            if (RECENT_ENQUEUES.compareAndSet(slot, 0, taskHash)) {
                return;
            }
        }
        int fallback = (base + (RECENT_ENQUEUE_IDX.getAndIncrement() & 7)) & RECENT_MASK;
        RECENT_ENQUEUES.set(fallback, taskHash);
    }

    private static boolean consumeRecentEnqueue(int taskHash) {
        if (taskHash == 0) {
            return false;
        }
        int base = (taskHash * 0x9E3779B9) >>> 21;
        for (int i = 0; i < 8; i++) {
            int slot = (base + i) & RECENT_MASK;
            if (RECENT_ENQUEUES.get(slot) == taskHash
                    && RECENT_ENQUEUES.compareAndSet(slot, taskHash, 0)) {
                return true;
            }
        }
        return false;
    }

    private static void recordStartedChildTid(long childTid) {
        if (childTid <= 0L) {
            return;
        }
        int base = ((int) (childTid ^ (childTid >>> 32)) * 0x9E3779B9) >>> 21;
        for (int i = 0; i < 8; i++) {
            int slot = (base + i) & RECENT_MASK;
            long cur = STARTED_CHILD_TIDS.get(slot);
            if (cur == childTid) {
                return;
            }
            if (cur == 0L && STARTED_CHILD_TIDS.compareAndSet(slot, 0L, childTid)) {
                return;
            }
        }
        int fallback = (base + (STARTED_CHILD_IDX.getAndIncrement() & 7)) & RECENT_MASK;
        STARTED_CHILD_TIDS.set(fallback, childTid);
    }

    private static boolean consumeStartedChildTid(long childTid) {
        if (childTid <= 0L) {
            return false;
        }
        int base = ((int) (childTid ^ (childTid >>> 32)) * 0x9E3779B9) >>> 21;
        for (int i = 0; i < 8; i++) {
            int slot = (base + i) & RECENT_MASK;
            if (STARTED_CHILD_TIDS.get(slot) == childTid
                    && STARTED_CHILD_TIDS.compareAndSet(slot, childTid, 0L)) {
                return true;
            }
        }
        return false;
    }

    // -------------------------------------------------------------------------
    // Lifecycle, shutdown & JSON serialization (cold path only)
    // -------------------------------------------------------------------------

    private static void disableInternal() {
        disabled = true;
        enabled = false;
        THREAD_RINGS.clear();
        RING_COUNT.set(0);
    }

    private static void registerShutdownHookOnce() {
        if (SHUTDOWN_HOOK_REGISTERED.compareAndSet(false, true)) {
            try {
                Thread hook = new Thread(new Runnable() {
                    @Override
                    public void run() {
                        onShutdown();
                    }
                }, "rewind-sync-sketch-shutdown");
                Runtime.getRuntime().addShutdownHook(hook);
            } catch (Throwable ignored) {
            }
        }
    }

    private static void onShutdown() {
        try {
            if (!FAILED.get() || disabled) {
                THREAD_RINGS.clear();
                RING_COUNT.set(0);
                return;
            }
            flushNow();
        } catch (Throwable t) {
            disableInternal();
        }
    }

    private static void installUncaughtHandler() {
        if (uncaughtHandlerInstalled) {
            return;
        }
        try {
            final Thread.UncaughtExceptionHandler prev = Thread.getDefaultUncaughtExceptionHandler();
            priorUncaughtHandler = prev;
            Thread.UncaughtExceptionHandler wrapper = new Thread.UncaughtExceptionHandler() {
                @Override
                public void uncaughtException(Thread t, Throwable e) {
                    if (isEnabled()) {
                        try {
                            String tName = t != null ? t.getName() : "unknown";
                            markFailure("uncaught:" + tName, e);
                        } catch (Throwable ignored) {
                        }
                    }
                    if (prev != null) {
                        prev.uncaughtException(t, e);
                    } else {
                        String tName = t != null ? t.getName() : "unknown";
                        System.err.print("Exception in thread \"" + tName + "\" ");
                        if (e != null) {
                            e.printStackTrace(System.err);
                        } else {
                            System.err.println("null");
                        }
                    }
                }
            };
            Thread.setDefaultUncaughtExceptionHandler(wrapper);
            uncaughtHandlerInstalled = true;
        } catch (Throwable ignored) {
        }
    }

    private static void restoreUncaughtHandler() {
        if (uncaughtHandlerInstalled) {
            try {
                Thread.setDefaultUncaughtExceptionHandler(priorUncaughtHandler);
            } catch (Throwable ignored) {
            }
            priorUncaughtHandler = null;
            uncaughtHandlerInstalled = false;
        }
    }

    private static String buildSketchJson() {
        // A2:PROF-04/05: snapshot each ring's published end once (writers are frozen by flushNow),
        // pick the retained clock range with a bounded primitive heap, and materialize only the
        // selected events. Previously every buffered event (up to MAX_THREAD_RINGS * PER_THREAD_CAP,
        // about 2M) was materialized and sorted just to keep MAX_RETAINED_EVENTS of them.
        List<ThreadRing> rings = new ArrayList<ThreadRing>(THREAD_RINGS);
        int ringCount = rings.size();
        long[] starts = new long[ringCount];
        long[] ends = new long[ringCount];
        long failClock = failureLogicalClock;
        long ringOverwritten = 0L;
        long total = 0L;
        long atOrBeforeFail = 0L;
        for (int r = 0; r < ringCount; r++) {
            ThreadRing ring = rings.get(r);
            long end = ring.published;
            // Skip the oldest slot of a full ring: it is the one slot a writer still in flight at
            // the freeze can be overwriting (old clock, new payload).
            long start = end >= PER_THREAD_CAP ? (end - PER_THREAD_CAP + 1L) : 0L;
            starts[r] = start;
            ends[r] = end;
            ringOverwritten += start;
            for (long pos = start; pos < end; pos++) {
                long clock = ring.clocks[(int) (pos & PER_THREAD_MASK)];
                if (clock <= 0L) {
                    continue;
                }
                total++;
                if (failClock > 0L && clock <= failClock) {
                    atOrBeforeFail++;
                }
            }
        }

        // Same window as before: the newest MAX_RETAINED_EVENTS at or before the failure clock, or the
        // oldest MAX_RETAINED_EVENTS when fewer than that precede the failure, or the newest overall.
        long keepLo = Long.MIN_VALUE;
        long keepHi = Long.MAX_VALUE;
        long truncated = 0L;
        if (total > MAX_RETAINED_EVENTS) {
            boolean keepNewest = failClock <= 0L || atOrBeforeFail >= MAX_RETAINED_EVENTS;
            long bound = failClock > 0L && keepNewest ? failClock : Long.MAX_VALUE;
            long[] heap = new long[MAX_RETAINED_EVENTS];
            int size = 0;
            for (int r = 0; r < ringCount; r++) {
                ThreadRing ring = rings.get(r);
                for (long pos = starts[r]; pos < ends[r]; pos++) {
                    long clock = ring.clocks[(int) (pos & PER_THREAD_MASK)];
                    if (clock <= 0L || clock > bound) {
                        continue;
                    }
                    size = offerKeepLargest(heap, size, keepNewest ? clock : -clock);
                }
            }
            if (keepNewest) {
                keepLo = heap[0];
                keepHi = bound;
            } else {
                keepHi = -heap[0];
            }
            truncated = total - MAX_RETAINED_EVENTS;
        }

        List<MaterializedEvent> retained =
                new ArrayList<MaterializedEvent>((int) Math.min(total, (long) MAX_RETAINED_EVENTS));
        for (int r = 0; r < ringCount; r++) {
            ThreadRing ring = rings.get(r);
            for (long pos = starts[r]; pos < ends[r]; pos++) {
                int idx = (int) (pos & PER_THREAD_MASK);
                long clock = ring.clocks[idx];
                if (clock <= 0L || clock < keepLo || clock > keepHi) {
                    continue;
                }
                retained.add(materializeEvent(ring, idx, clock));
            }
        }
        Collections.sort(retained, new Comparator<MaterializedEvent>() {
            @Override
            public int compare(MaterializedEvent a, MaterializedEvent b) {
                return Long.compare(a.logicalClock, b.logicalClock);
            }
        });

        if (autoSampled && !retained.isEmpty()) {
            MaterializedEvent first = retained.get(0);
            first.detail = "sampled@" + adaptiveSampleRate + "x";
        }

        Long failureSeq = null;
        for (int i = 0; i < retained.size(); i++) {
            MaterializedEvent ev = retained.get(i);
            ev.seq = i + 1L;
            if (FAILED.get() && (failClock <= 0L || ev.logicalClock <= failClock)) {
                failureSeq = Long.valueOf(ev.seq);
            }
        }
        if (FAILED.get() && failureSeq == null) {
            failureSeq = Long.valueOf(retained.isEmpty() ? 0L : retained.size());
        }

        long excludedEvents = EXCLUDED_EVENTS.get();
        long evictedEvents = EVICTED_EVENTS.get();
        long totalDropped = ringOverwritten + truncated + SKIPPED_BY_SAMPLING.get() + excludedEvents + evictedEvents;
        List<OrderingEdge> edges = deriveOrderingEdges(retained);

        StringBuilder sb = new StringBuilder(8192);
        sb.append("{\n");
        sb.append("  \"schemaVersion\": ");
        RewindProfileRecorder.appendJsonString(sb, SCHEMA_VERSION);
        sb.append(",\n  \"target\": ");
        RewindProfileRecorder.appendJsonString(sb, failureTarget);
        sb.append(",\n  \"failureSeq\": ").append(failureSeq != null ? failureSeq.toString() : "null");
        sb.append(",\n  \"windowSize\": ").append(windowSize);
        sb.append(",\n  \"droppedEvents\": ").append(totalDropped);
        // Additive v1 fields (A2:PROF-04): which part of droppedEvents came from ring retention.
        sb.append(",\n  \"excludedThreads\": ").append(EXCLUDED_THREADS.get());
        sb.append(",\n  \"excludedEvents\": ").append(excludedEvents);
        sb.append(",\n  \"evictedThreadRings\": ").append(EVICTED_RINGS.get());
        sb.append(",\n  \"evictedEvents\": ").append(evictedEvents);

        sb.append(",\n  \"events\": [");
        for (int i = 0; i < retained.size(); i++) {
            if (i > 0) sb.append(',');
            MaterializedEvent ev = retained.get(i);
            sb.append("\n    {\"seq\": ").append(ev.seq);
            sb.append(", \"logicalClock\": ").append(ev.logicalClock);
            sb.append(", \"tid\": ");
            RewindProfileRecorder.appendJsonString(sb, ev.tid);
            sb.append(", \"kind\": ");
            RewindProfileRecorder.appendJsonString(sb, ev.kind);
            sb.append(", \"resource\": ");
            RewindProfileRecorder.appendJsonString(sb, ev.resource);
            sb.append(", \"loc\": ");
            RewindProfileRecorder.appendJsonString(sb, ev.loc);
            sb.append(", \"peerTid\": ");
            RewindProfileRecorder.appendJsonString(sb, ev.peerTid);
            sb.append(", \"taskId\": ");
            RewindProfileRecorder.appendJsonString(sb, ev.taskId);
            sb.append(", \"detail\": ");
            RewindProfileRecorder.appendJsonString(sb, ev.detail);
            sb.append('}');
        }
        if (!retained.isEmpty()) {
            sb.append("\n  ");
        }
        sb.append(']');

        sb.append(",\n  \"edges\": [");
        for (int i = 0; i < edges.size(); i++) {
            if (i > 0) sb.append(',');
            OrderingEdge e = edges.get(i);
            sb.append("\n    {\"fromSeq\": ").append(e.fromSeq);
            sb.append(", \"toSeq\": ").append(e.toSeq);
            sb.append(", \"fromTid\": ");
            RewindProfileRecorder.appendJsonString(sb, e.fromTid);
            sb.append(", \"toTid\": ");
            RewindProfileRecorder.appendJsonString(sb, e.toTid);
            sb.append(", \"fromLoc\": ");
            RewindProfileRecorder.appendJsonString(sb, e.fromLoc);
            sb.append(", \"toLoc\": ");
            RewindProfileRecorder.appendJsonString(sb, e.toLoc);
            sb.append(", \"resource\": ");
            RewindProfileRecorder.appendJsonString(sb, e.resource);
            sb.append(", \"edgeKind\": ");
            RewindProfileRecorder.appendJsonString(sb, e.edgeKind);
            sb.append('}');
        }
        if (!edges.isEmpty()) {
            sb.append("\n  ");
        }
        sb.append("]\n}\n");
        return sb.toString();
    }

    /** Bounded min-heap that keeps the {@code heap.length} largest keys offered; returns the new size. */
    static int offerKeepLargest(long[] heap, int size, long key) {
        int i;
        if (size < heap.length) {
            i = size++;
            heap[i] = key;
            while (i > 0) {
                int parent = (i - 1) >>> 1;
                if (heap[parent] <= heap[i]) {
                    break;
                }
                long tmp = heap[parent];
                heap[parent] = heap[i];
                heap[i] = tmp;
                i = parent;
            }
            return size;
        }
        if (size == 0 || key <= heap[0]) {
            return size;
        }
        heap[0] = key;
        i = 0;
        while (true) {
            int child = 2 * i + 1;
            if (child >= size) {
                break;
            }
            if (child + 1 < size && heap[child + 1] < heap[child]) {
                child++;
            }
            if (heap[i] <= heap[child]) {
                break;
            }
            long tmp = heap[child];
            heap[child] = heap[i];
            heap[i] = tmp;
            i = child;
        }
        return size;
    }

    private static MaterializedEvent materializeEvent(ThreadRing ring, int idx, long clock) {
        byte k = ring.kinds[idx];
        Class<?> resType = ring.resTypes[idx];
        int resHash = ring.resHashes[idx];
        String loc = ring.locs[idx];
        long peerId = ring.peerIds[idx];
        String peerName = ring.peerNames[idx];
        int taskHash = ring.taskHashes[idx];

        String kindStr = kindName(k);
        String tid = ring.tidStr;
        String peerTid = null;
        String resource = null;
        String taskId = null;

        if (k == KIND_THREAD_START) {
            if (peerId > 0L) {
                tid = "T" + peerId;
                peerTid = ring.tidStr;
            }
            String label = peerName != null ? peerName : tid;
            resource = "thread:" + label;
        } else if (k == KIND_THREAD_END) {
            String label = peerName != null ? peerName : ring.threadName;
            resource = "thread:" + label;
        } else if (k == KIND_EXECUTOR_ENQUEUE || k == KIND_EXECUTOR_DEQUEUE) {
            if (taskHash != 0) {
                taskId = "task@" + Integer.toHexString(taskHash);
            }
            resource = formatResource(resType, resHash, taskId);
        } else if (k == KIND_FUTURE_REGISTER || k == KIND_FUTURE_COMPLETE) {
            if (taskHash != 0) {
                taskId = "future@" + Integer.toHexString(taskHash);
            }
            resource = formatResource(resType, resHash, taskId);
        } else {
            resource = formatResource(resType, resHash, null);
        }

        return new MaterializedEvent(clock, tid, k, kindStr, resource, loc, peerTid, taskId, null);
    }

    private static String formatResource(Class<?> resType, int resHash, String fallback) {
        if (resType != null) {
            return resType.getName() + "@" + Integer.toHexString(resHash);
        }
        if (resHash != 0) {
            return "obj@" + Integer.toHexString(resHash);
        }
        return fallback;
    }

    private static String kindName(byte k) {
        switch (k) {
            case KIND_THREAD_START:
                return "THREAD_START";
            case KIND_THREAD_END:
                return "THREAD_END";
            case KIND_LOCK_ACQUIRE:
                return "LOCK_ACQUIRE";
            case KIND_LOCK_RELEASE:
                return "LOCK_RELEASE";
            case KIND_EXECUTOR_ENQUEUE:
                return "EXECUTOR_ENQUEUE";
            case KIND_EXECUTOR_DEQUEUE:
                return "EXECUTOR_DEQUEUE";
            case KIND_FUTURE_REGISTER:
                return "FUTURE_REGISTER";
            case KIND_FUTURE_COMPLETE:
                return "FUTURE_COMPLETE";
            default:
                return "LOCK_ACQUIRE";
        }
    }

    private static List<OrderingEdge> deriveOrderingEdges(List<MaterializedEvent> events) {
        Set<OrderingEdge> derived = new LinkedHashSet<OrderingEdge>();
        Map<String, MaterializedEvent> lastRelease = new HashMap<String, MaterializedEvent>();
        Map<String, List<HeldLock>> heldLocks = new HashMap<String, List<HeldLock>>();
        Map<String, MaterializedEvent> enqueued = new HashMap<String, MaterializedEvent>();
        Map<String, MaterializedEvent> registered = new HashMap<String, MaterializedEvent>();

        for (MaterializedEvent ev : events) {
            String resKey = nonBlankOrNull(ev.resource);
            String taskKey = nonBlankOrNull(ev.taskId);
            if (taskKey == null) {
                taskKey = resKey;
            }
            switch (ev.kindByte) {
                case KIND_LOCK_ACQUIRE:
                    if (resKey != null) {
                        MaterializedEvent rel = lastRelease.get(resKey);
                        if (rel != null && !rel.tid.equals(ev.tid)) {
                            derived.add(new OrderingEdge(
                                    rel.seq, ev.seq, rel.tid, ev.tid, rel.loc, ev.loc, resKey, "lock_handoff"));
                        }
                        List<HeldLock> stack = heldLocks.get(ev.tid);
                        if (stack == null) {
                            stack = new ArrayList<HeldLock>(4);
                            heldLocks.put(ev.tid, stack);
                        }
                        for (HeldLock held : stack) {
                            if (!held.resource.equals(resKey)) {
                                derived.add(new OrderingEdge(
                                        held.event.seq,
                                        ev.seq,
                                        held.event.tid,
                                        ev.tid,
                                        held.event.loc,
                                        ev.loc,
                                        held.resource + "->" + resKey,
                                        "lock_order"
                                ));
                            }
                        }
                        stack.add(new HeldLock(resKey, ev));
                    }
                    break;
                case KIND_LOCK_RELEASE:
                    if (resKey != null) {
                        lastRelease.put(resKey, ev);
                        List<HeldLock> stack = heldLocks.get(ev.tid);
                        if (stack != null) {
                            for (int i = stack.size() - 1; i >= 0; i--) {
                                if (stack.get(i).resource.equals(resKey)) {
                                    stack.remove(i);
                                    break;
                                }
                            }
                        }
                    }
                    break;
                case KIND_EXECUTOR_ENQUEUE:
                    if (taskKey != null) {
                        enqueued.put(taskKey, ev);
                    }
                    break;
                case KIND_EXECUTOR_DEQUEUE:
                    if (taskKey != null) {
                        MaterializedEvent enq = enqueued.get(taskKey);
                        if (enq != null && !enq.tid.equals(ev.tid)) {
                            derived.add(new OrderingEdge(
                                    enq.seq, ev.seq, enq.tid, ev.tid, enq.loc, ev.loc, taskKey, "executor_handoff"));
                        }
                    }
                    break;
                case KIND_FUTURE_REGISTER:
                    if (taskKey != null) {
                        registered.put(taskKey, ev);
                    }
                    break;
                case KIND_FUTURE_COMPLETE:
                    if (taskKey != null) {
                        MaterializedEvent reg = registered.get(taskKey);
                        if (reg != null && !reg.tid.equals(ev.tid)) {
                            derived.add(new OrderingEdge(
                                    reg.seq, ev.seq, reg.tid, ev.tid, reg.loc, ev.loc, taskKey, "future_handoff"));
                        }
                    }
                    break;
                case KIND_THREAD_START: {
                    String peer = nonBlankOrNull(ev.peerTid);
                    if (peer != null && !peer.equals(ev.tid)) {
                        derived.add(new OrderingEdge(
                                ev.seq, ev.seq, peer, ev.tid, ev.loc, ev.loc, ev.resource, "thread_start"));
                    }
                    break;
                }
                default:
                    break;
            }
        }
        return new ArrayList<OrderingEdge>(derived);
    }

    private static final class HeldLock {
        final String resource;
        final MaterializedEvent event;

        HeldLock(String resource, MaterializedEvent event) {
            this.resource = resource;
            this.event = event;
        }
    }

    private static String nonBlankOrNull(String s) {
        return isBlankLocal(s) ? null : s.trim();
    }

    private static boolean isKillSwitchOffLocal() {
        return "off".equalsIgnoreCase(sysPropOrEnvLocal("rewind.profile", "REWIND_PROFILE"));
    }

    private static String sysPropOrEnvLocal(String propKey, String envKey) {
        String p = System.getProperty(propKey);
        if (p != null) {
            return p.trim();
        }
        String e = System.getenv(envKey);
        return e != null ? e.trim() : null;
    }

    private static int parsePositiveInt(String raw, int defVal) {
        if (isBlankLocal(raw)) {
            return defVal;
        }
        try {
            int v = Integer.parseInt(raw.trim());
            return v > 0 ? v : defVal;
        } catch (NumberFormatException ignored) {
            return defVal;
        }
    }

    private static boolean isBlankLocal(String s) {
        if (s == null || s.isEmpty()) {
            return true;
        }
        for (int i = 0; i < s.length(); i++) {
            if (!Character.isWhitespace(s.charAt(i))) {
                return false;
            }
        }
        return true;
    }
}
