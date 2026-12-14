package dev.rewind.rt;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.lang.ref.WeakReference;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.Comparator;
import java.util.Iterator;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.TimeZone;
import java.util.TreeMap;
import java.util.TreeSet;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ConcurrentLinkedQueue;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.atomic.AtomicLongArray;

/**
 * Failure-only binary {@code rewind-capsule/v2} recorder.
 *
 * <p>Uses only {@code java.base} classes so it can be loaded safely on the
 * bootstrap classloader. Passing tests perform zero disk writes and reset ring
 * cursors in O(1) via generation bumping.
 */
public final class RewindCapsuleV2Recorder {

    public static final byte[] MAGIC = {'R', 'W', 'C', 'A', 'P', '0', '0', '2'};
    public static final int VERSION = 2;
    public static final int SLAB_COUNT = 5;

    public static final int SYNC_RING_BYTES_PER_THREAD = 65536;
    private static final int SYNC_SLOTS_PER_THREAD = 2048;
    private static final int SYNC_SLOT_MASK = SYNC_SLOTS_PER_THREAD - 1;

    private static final int LOCK_EPOCH_BUCKETS = 4096;
    private static final int LOCK_EPOCH_MASK = LOCK_EPOCH_BUCKETS - 1;

    private static final int CLOCK_RNG_CAP = 4096;

    public static final int WIRE_SLAB_MAX_BYTES = 262144;
    /** A2:PROF-08: frame-count budget; payload bytes alone let empty frames grow the slab without bound. */
    public static final int WIRE_SLAB_MAX_FRAMES = 4096;

    private static final int HEADER_LEN = 16;
    private static final int FOOTER_LEN = 32;
    private static final int MAX_FAILURE_STACK_FRAMES = 64;
    private static final int MAX_SAMPLED_THREADS = 64;
    private static final int MAX_THREAD_STACK_FRAMES = 64;
    private static final byte[] EMPTY_BYTES = new byte[0];

    private static final int SLAB_TAG_SYNC = 1;
    private static final int SLAB_TAG_ENTROPY_CLOCK = 2;
    private static final int SLAB_TAG_WIRE = 3;
    private static final int SLAB_TAG_ENV_FILE = 4;
    private static final int SLAB_TAG_FAILURE = 5;
    public static final int SLAB_TAG_SITE_TABLE = 6;

    public enum SyncOpKind {
        LOCK(1),
        UNLOCK(2),
        PARK(3),
        UNPARK(4),
        VOLATILE_READ(5),
        VOLATILE_WRITE(6),
        ATOMIC_RMW(7),
        TASK_SUBMIT(8),
        TASK_RUN(9),
        AWAIT(10);

        private final byte code;

        SyncOpKind(int code) {
            this.code = (byte) code;
        }

        public byte code() {
            return code;
        }

        public static SyncOpKind fromCode(byte c) {
            switch (c) {
                case 1:
                    return LOCK;
                case 2:
                    return UNLOCK;
                case 3:
                    return PARK;
                case 4:
                    return UNPARK;
                case 5:
                    return VOLATILE_READ;
                case 6:
                    return VOLATILE_WRITE;
                case 7:
                    return ATOMIC_RMW;
                case 8:
                    return TASK_SUBMIT;
                case 9:
                    return TASK_RUN;
                case 10:
                    return AWAIT;
                default:
                    return null;
            }
        }
    }

    public enum ClockRngKind {
        SYSTEM_CLOCK(1),
        NANO_TIME(2),
        UNSEEDED_RNG(3),
        SECURE_RANDOM(4),
        UUID(5),
        HASH_SALT(6);

        private final byte code;

        ClockRngKind(int code) {
            this.code = (byte) code;
        }

        public byte code() {
            return code;
        }
    }

    public enum WireProtocol {
        TCP(1),
        HTTP(2),
        GRPC(3),
        JDBC(4),
        DB_API2(5);

        private final byte code;

        WireProtocol(int code) {
            this.code = (byte) code;
        }

        public byte code() {
            return code;
        }
    }

    public enum WireDirection {
        INBOUND(1),
        OUTBOUND(2);

        private final byte code;

        WireDirection(int code) {
            this.code = (byte) code;
        }

        public byte code() {
            return code;
        }
    }

    public static final class SyncRingEntry {
        public final long threadId;
        public final long lamportClock;
        public final SyncOpKind opKind;
        public final long resourceId;
        public final int siteId;

        public SyncRingEntry(
                long threadId,
                long lamportClock,
                SyncOpKind opKind,
                long resourceId,
                int siteId
        ) {
            this.threadId = threadId;
            this.lamportClock = lamportClock;
            this.opKind = opKind;
            this.resourceId = resourceId;
            this.siteId = siteId;
        }
    }

    public static final class EntropyHeader {
        public final long masterEntropySeed;
        public final Long salt32l;
        public final Integer pythonHashSeed;
        public final long virtualClockEpochNs;
        public final String timezone;
        public final String locale;

        public EntropyHeader(
                long masterEntropySeed,
                Long salt32l,
                Integer pythonHashSeed,
                long virtualClockEpochNs,
                String timezone,
                String locale
        ) {
            this.masterEntropySeed = masterEntropySeed;
            this.salt32l = salt32l;
            this.pythonHashSeed = pythonHashSeed;
            this.virtualClockEpochNs = virtualClockEpochNs;
            this.timezone = timezone != null ? timezone : "";
            this.locale = locale != null ? locale : "";
        }
    }

    public static final class ClockRngEntry {
        public final long seq;
        public final long threadId;
        public final ClockRngKind kind;
        public final int siteId;
        public final long valueU64;
        public final long valueI64;

        public ClockRngEntry(
                long seq,
                long threadId,
                ClockRngKind kind,
                int siteId,
                long valueU64,
                long valueI64
        ) {
            this.seq = seq;
            this.threadId = threadId;
            this.kind = kind;
            this.siteId = siteId;
            this.valueU64 = valueU64;
            this.valueI64 = valueI64;
        }
    }

    public static final class WireFrame {
        public final long connId;
        public final WireProtocol protocol;
        public final WireDirection direction;
        public final long seq;
        public final byte[] payloadBytes;

        public WireFrame(
                long connId,
                WireProtocol protocol,
                WireDirection direction,
                long seq,
                byte[] payloadBytes
        ) {
            this.connId = connId;
            this.protocol = protocol;
            this.direction = direction;
            this.seq = seq;
            this.payloadBytes = payloadBytes != null ? payloadBytes : EMPTY_BYTES;
        }
    }

    public static final class SampledThread {
        public final long threadId;
        public final String name;
        public final String state;
        public final List<String> stackFrames;

        public SampledThread(long threadId, String name, String state, List<String> stackFrames) {
            this.threadId = threadId;
            this.name = name != null ? name : "";
            this.state = state != null ? state : "";
            this.stackFrames = stackFrames != null
                    ? Collections.unmodifiableList(new ArrayList<String>(stackFrames))
                    : Collections.<String>emptyList();
        }
    }

    public static final class FailureAnchor {
        public final String targetId;
        public final String exceptionClass;
        public final String message;
        public final List<String> stackFrames;
        public final boolean frozenBeforeTeardown;
        public final List<SampledThread> sampledThreads;

        public FailureAnchor(
                String targetId,
                String exceptionClass,
                String message,
                List<String> stackFrames,
                boolean frozenBeforeTeardown,
                List<SampledThread> sampledThreads
        ) {
            this.targetId = targetId != null ? targetId : "";
            this.exceptionClass = exceptionClass != null ? exceptionClass : "";
            this.message = message != null ? message : "";
            this.stackFrames = stackFrames != null
                    ? Collections.unmodifiableList(new ArrayList<String>(stackFrames))
                    : Collections.<String>emptyList();
            this.frozenBeforeTeardown = frozenBeforeTeardown;
            this.sampledThreads = sampledThreads != null
                    ? Collections.unmodifiableList(new ArrayList<SampledThread>(sampledThreads))
                    : Collections.<SampledThread>emptyList();
        }

        private static FailureAnchor empty() {
            return new FailureAnchor(
                    "",
                    "",
                    "",
                    Collections.<String>emptyList(),
                    false,
                    Collections.<SampledThread>emptyList()
            );
        }
    }

    private static final class ThreadSyncRing {
        final long threadId;
        /** A2:PROF-06: weak, so the ring registry never keeps a terminated thread alive. */
        final WeakReference<Thread> owner;
        final long[] lamportClocks = new long[SYNC_SLOTS_PER_THREAD];
        final long[] resourceIds = new long[SYNC_SLOTS_PER_THREAD];
        final int[] siteIds = new int[SYNC_SLOTS_PER_THREAD];
        final byte[] opKinds = new byte[SYNC_SLOTS_PER_THREAD];
        volatile int generation;
        long writeCount;
        volatile long published;
        final AtomicLong inFlightSeq = new AtomicLong(0L);
        volatile long inFlightSlotSeq = -1L;
        long threadEpoch;

        ThreadSyncRing(Thread owner, int generation) {
            this.threadId = owner.getId();
            this.owner = new WeakReference<Thread>(owner);
            this.generation = generation;
        }

        boolean ownerAlive() {
            Thread t = owner.get();
            return t != null && t.isAlive();
        }
    }

    private static final Object STATE_LOCK = new Object();
    private static final Object CLOCK_RNG_LOCK = new Object();
    private static final Object WIRE_LOCK = new Object();
    private static final Object TABLE_LOCK = new Object();

    private static final AtomicBoolean FROZEN = new AtomicBoolean(false);
    private static final AtomicInteger GENERATION = new AtomicInteger(1);
    private static final AtomicLongArray LOCK_EPOCHS = new AtomicLongArray(LOCK_EPOCH_BUCKETS);
    private static final ConcurrentLinkedQueue<ThreadSyncRing> ALL_RINGS =
            new ConcurrentLinkedQueue<ThreadSyncRing>();
    private static final ThreadLocal<ThreadSyncRing> THREAD_RING = new ThreadLocal<ThreadSyncRing>() {
        @Override
        protected ThreadSyncRing initialValue() {
            pruneDeadRings();
            ThreadSyncRing ring = new ThreadSyncRing(Thread.currentThread(), GENERATION.get());
            ALL_RINGS.add(ring);
            return ring;
        }
    };

    /**
     * A2:PROF-06: releases rings of terminated threads so retained ring memory is bounded by the live
     * recording threads, not by every thread ever seen in a warm worker. A dead thread's ring that holds
     * data of the current generation is kept until the next reset, so a failure dump still sees it.
     * Called on ring registration and after every generation bump; never on the per-event path.
     */
    private static void pruneDeadRings() {
        int curGen = GENERATION.get();
        for (Iterator<ThreadSyncRing> it = ALL_RINGS.iterator(); it.hasNext(); ) {
            ThreadSyncRing ring = it.next();
            if (ring.ownerAlive()) {
                continue;
            }
            if (ring.generation == curGen && ring.published > 0L) {
                continue;
            }
            it.remove();
        }
    }

    /** Test hook (A2:PROF-06): number of rings currently held by the registry. */
    static int ringRegistrySize() {
        return ALL_RINGS.size();
    }

    private static final ClockRngEntry[] CLOCK_RNG_RING = new ClockRngEntry[CLOCK_RNG_CAP];
    private static final AtomicLong CLOCK_RNG_SEQ = new AtomicLong(0L);
    private static int clockRngHead = 0;
    private static int clockRngCount = 0;

    private static final ArrayDeque<WireFrame> WIRE_SLAB = new ArrayDeque<WireFrame>();
    private static final AtomicLong WIRE_SEQ = new AtomicLong(0L);
    private static int wireBytesUsed = 0;
    private static long wireFramesEvicted = 0L;
    private static long wireFramesTruncated = 0L;

    private static final TreeMap<String, String> ENV_VARS = new TreeMap<String, String>();
    private static final TreeMap<String, String> SYS_PROPS = new TreeMap<String, String>();
    private static final TreeSet<String> WORKSPACE_FILES_READ = new TreeSet<String>();
    private static final List<String> WORKER_PREFIX_TESTS = new ArrayList<String>();

    private static final ConcurrentHashMap<Integer, String> SITE_ID_TO_SYMBOL =
            new ConcurrentHashMap<Integer, String>();
    private static final ConcurrentHashMap<String, Integer> SYMBOL_TO_SITE_ID =
            new ConcurrentHashMap<String, Integer>();

    private static volatile boolean enabled = false;
    private static volatile Path outputFile = null;
    private static volatile String currentTargetId = "";
    private static volatile EntropyHeader entropyHeader = defaultEntropyHeader();
    private static volatile FailureAnchor failureAnchor = FailureAnchor.empty();
    private static volatile long syncRingsDropped = 0L;
    private static volatile long syncIncompleteRings = 0L;
    private static volatile long syncEntriesDropped = 0L;

    private RewindCapsuleV2Recorder() {
    }

    private static EntropyHeader defaultEntropyHeader() {
        TimeZone tz = TimeZone.getDefault();
        Locale loc = Locale.getDefault();
        return new EntropyHeader(
                0L,
                null,
                null,
                0L,
                tz != null ? tz.getID() : "UTC",
                loc != null ? loc.toLanguageTag() : "en-US"
        );
    }

    public static void configure(Path outputFile) {
        synchronized (STATE_LOCK) {
            RewindCapsuleV2Recorder.outputFile = outputFile;
            enabled = true;
        }
    }

    public static void configure(
            Path outputFile,
            long masterEntropySeed,
            Long salt32l,
            Integer pythonHashSeed,
            long virtualClockEpochNs,
            String timezone,
            String locale
    ) {
        synchronized (STATE_LOCK) {
            RewindCapsuleV2Recorder.outputFile = outputFile;
            RewindCapsuleV2Recorder.entropyHeader = new EntropyHeader(
                    masterEntropySeed,
                    salt32l,
                    pythonHashSeed,
                    virtualClockEpochNs,
                    timezone,
                    locale
            );
            enabled = true;
        }
    }

    public static void setEnabled(boolean value) {
        enabled = value;
    }

    public static boolean isEnabled() {
        return enabled;
    }

    public static boolean isFrozen() {
        return FROZEN.get();
    }

    public static void registerSite(int siteId, String symbol) {
        if (symbol == null || symbol.isEmpty()) {
            return;
        }
        Integer boxed = Integer.valueOf(siteId);
        SITE_ID_TO_SYMBOL.put(boxed, symbol);
        SYMBOL_TO_SITE_ID.putIfAbsent(symbol, boxed);
    }

    public static int internSite(String className, String methodName, int line, int bci) {
        String cls = className != null ? className.replace('/', '.') : "";
        String mtd = methodName != null ? methodName : "";
        String symbol = cls + "#" + mtd + ":" + line + "@" + bci;
        Integer existing = SYMBOL_TO_SITE_ID.get(symbol);
        if (existing != null) {
            return existing.intValue();
        }
        byte[] bytes = symbol.getBytes(StandardCharsets.UTF_8);
        int h = 0x811c9dc5;
        for (int i = 0; i < bytes.length; i++) {
            h ^= (bytes[i] & 0xFF);
            h *= 0x01000193;
        }
        if (h == 0) {
            h = 1;
        }
        int candidate = h;
        while (true) {
            Integer boxed = Integer.valueOf(candidate);
            String prev = SITE_ID_TO_SYMBOL.putIfAbsent(boxed, symbol);
            if (prev == null || symbol.equals(prev)) {
                SYMBOL_TO_SITE_ID.putIfAbsent(symbol, boxed);
                return candidate;
            }
            candidate = (candidate == -1) ? 1 : (candidate + 1);
            if (candidate == 0) {
                candidate = 1;
            }
        }
    }

    public static String resolveSite(int siteId) {
        return SITE_ID_TO_SYMBOL.get(Integer.valueOf(siteId));
    }

    public static Map<Integer, String> snapshotSiteTable() {
        TreeMap<Integer, String> sorted = new TreeMap<Integer, String>(new Comparator<Integer>() {
            @Override
            public int compare(Integer a, Integer b) {
                return Integer.compareUnsigned(a.intValue(), b.intValue());
            }
        });
        sorted.putAll(SITE_ID_TO_SYMBOL);
        return sorted;
    }

    public static void beginTest(String targetId) {
        if (!enabled) {
            return;
        }
        currentTargetId = targetId != null ? targetId : "";
        if (!FROZEN.get()) {
            resetOnPass();
        }
    }

    public static Path flushOnFailure(String targetId, Throwable cause) {
        String effective = (targetId != null && !targetId.isEmpty()) ? targetId : currentTargetId;
        return freezeOnFailure(effective, cause, true);
    }

    public static long recordSync(SyncOpKind opKind, long resourceId, int siteId) {
        if (!enabled || FROZEN.get() || opKind == null) {
            return 0L;
        }
        ThreadSyncRing ring = THREAD_RING.get();
        int gen = GENERATION.get();
        if (ring.generation != gen) {
            ring.inFlightSlotSeq = -1L;
            ring.inFlightSeq.incrementAndGet();
            try {
                ring.published = 0L;
                ring.writeCount = 0L;
                ring.threadEpoch = 0L;
                ring.generation = gen;
            } finally {
                ring.inFlightSeq.incrementAndGet();
            }
        }

        int bucket = lockBucket(resourceId);
        long next;
        // A2:PROF-07: unpark(t) publishes (release) to t's resource and park by t consumes it
        // (acquire); the two were swapped, which drew the wakeup edge from parker to unparker.
        switch (opKind) {
            case LOCK:
            case PARK:
            case VOLATILE_READ:
            case TASK_RUN:
            case AWAIT:
                next = Math.max(ring.threadEpoch, readLockEpoch(bucket, gen)) + 1L;
                ring.threadEpoch = next;
                break;
            case UNLOCK:
            case UNPARK:
            case VOLATILE_WRITE:
            case TASK_SUBMIT:
                next = ring.threadEpoch + 1L;
                ring.threadEpoch = next;
                updateLockEpochMax(bucket, gen, next);
                break;
            case ATOMIC_RMW:
                next = Math.max(ring.threadEpoch, readLockEpoch(bucket, gen)) + 1L;
                ring.threadEpoch = next;
                updateLockEpochMax(bucket, gen, next);
                break;
            default:
                return 0L;
        }

        long slotSeq = ring.writeCount;
        ring.inFlightSlotSeq = slotSeq;
        ring.inFlightSeq.incrementAndGet();
        try {
            int idx = (int) (slotSeq & SYNC_SLOT_MASK);
            ring.lamportClocks[idx] = next;
            ring.resourceIds[idx] = resourceId;
            ring.siteIds[idx] = siteId;
            ring.opKinds[idx] = opKind.code();

            long nextCount = slotSeq + 1L;
            ring.writeCount = nextCount;
            ring.published = nextCount;
        } finally {
            ring.inFlightSeq.incrementAndGet();
            ring.inFlightSlotSeq = -1L;
        }
        return next;
    }

    private static int lockBucket(long resourceId) {
        long mixed = resourceId ^ (resourceId >>> 32);
        mixed = (mixed ^ (mixed >>> 16)) * 0x9E3779B97F4A7C15L;
        return (int) (mixed ^ (mixed >>> 32)) & LOCK_EPOCH_MASK;
    }

    private static long readLockEpoch(int bucket, int gen) {
        long raw = LOCK_EPOCHS.get(bucket);
        return ((int) (raw >>> 32)) == gen ? (raw & 0xFFFFFFFFL) : 0L;
    }

    private static void updateLockEpochMax(int bucket, int gen, long candidate) {
        long clamped = candidate & 0xFFFFFFFFL;
        long desired = (((long) gen) << 32) | clamped;
        while (true) {
            long raw = LOCK_EPOCHS.get(bucket);
            long curEpoch = ((int) (raw >>> 32)) == gen ? (raw & 0xFFFFFFFFL) : 0L;
            if (((int) (raw >>> 32)) == gen && curEpoch >= clamped) {
                return;
            }
            if (LOCK_EPOCHS.compareAndSet(bucket, raw, desired)) {
                return;
            }
        }
    }

    public static void recordClockRng(ClockRngKind kind, int siteId, long valueU64, long valueI64) {
        if (!enabled || FROZEN.get() || kind == null) {
            return;
        }
        long seq = CLOCK_RNG_SEQ.incrementAndGet();
        long tid = Thread.currentThread().getId();
        ClockRngEntry entry = new ClockRngEntry(seq, tid, kind, siteId, valueU64, valueI64);
        synchronized (CLOCK_RNG_LOCK) {
            if (FROZEN.get()) {
                return;
            }
            CLOCK_RNG_RING[clockRngHead] = entry;
            clockRngHead = (clockRngHead + 1) % CLOCK_RNG_CAP;
            if (clockRngCount < CLOCK_RNG_CAP) {
                clockRngCount++;
            }
        }
    }

    public static void recordWireFrame(
            long connId,
            WireProtocol protocol,
            WireDirection direction,
            byte[] payload
    ) {
        if (!enabled || FROZEN.get() || protocol == null || direction == null) {
            return;
        }
        byte[] copy;
        if (payload == null || payload.length == 0) {
            copy = EMPTY_BYTES;
        } else if (payload.length > WIRE_SLAB_MAX_BYTES) {
            copy = Arrays.copyOf(payload, WIRE_SLAB_MAX_BYTES);
        } else {
            copy = payload.clone();
        }
        synchronized (WIRE_LOCK) {
            if (FROZEN.get()) {
                return;
            }
            long seq = WIRE_SEQ.incrementAndGet();
            WireFrame frame = new WireFrame(connId, protocol, direction, seq, copy);
            WIRE_SLAB.addLast(frame);
            wireBytesUsed += copy.length;
            if (payload != null && payload.length > copy.length) {
                wireFramesTruncated++;
            }
            while ((wireBytesUsed > WIRE_SLAB_MAX_BYTES || WIRE_SLAB.size() > WIRE_SLAB_MAX_FRAMES)
                    && !WIRE_SLAB.isEmpty()) {
                WireFrame evicted = WIRE_SLAB.removeFirst();
                wireBytesUsed -= evicted.payloadBytes.length;
                wireFramesEvicted++;
            }
        }
    }

    public static void recordEnvVar(String key, String value) {
        if (!enabled || FROZEN.get() || key == null) {
            return;
        }
        synchronized (TABLE_LOCK) {
            if (FROZEN.get()) {
                return;
            }
            ENV_VARS.put(key, value != null ? value : "");
        }
    }

    public static void recordSysProp(String key, String value) {
        if (!enabled || FROZEN.get() || key == null) {
            return;
        }
        synchronized (TABLE_LOCK) {
            if (FROZEN.get()) {
                return;
            }
            SYS_PROPS.put(key, value != null ? value : "");
        }
    }

    public static void recordWorkspaceFileRead(String path) {
        if (!enabled || FROZEN.get() || path == null || path.trim().isEmpty()) {
            return;
        }
        synchronized (TABLE_LOCK) {
            if (FROZEN.get()) {
                return;
            }
            WORKSPACE_FILES_READ.add(path);
        }
    }

    public static void recordWorkerPrefixTest(String testId) {
        if (!enabled || FROZEN.get() || testId == null || testId.trim().isEmpty()) {
            return;
        }
        synchronized (TABLE_LOCK) {
            if (FROZEN.get()) {
                return;
            }
            WORKER_PREFIX_TESTS.add(testId);
        }
    }

    public static void resetOnPass() {
        // A2:PROF-07: GENERATION increment resets generation-tagged LOCK_EPOCHS in O(1), so the next
        // test does not inherit synchronization epochs (or false happens-before edges) from this one.
        GENERATION.incrementAndGet();
        pruneDeadRings();
        FROZEN.set(false);
        failureAnchor = FailureAnchor.empty();
        syncRingsDropped = 0L;
        syncIncompleteRings = 0L;
        syncEntriesDropped = 0L;
        synchronized (CLOCK_RNG_LOCK) {
            clockRngHead = 0;
            clockRngCount = 0;
            CLOCK_RNG_SEQ.set(0L);
        }
        synchronized (WIRE_LOCK) {
            WIRE_SLAB.clear();
            wireBytesUsed = 0;
            wireFramesEvicted = 0L;
            wireFramesTruncated = 0L;
            WIRE_SEQ.set(0L);
        }
        synchronized (TABLE_LOCK) {
            WORKSPACE_FILES_READ.clear();
        }
    }

    public static void resetForTest() {
        synchronized (STATE_LOCK) {
            enabled = false;
            outputFile = null;
            entropyHeader = defaultEntropyHeader();
        }
        GENERATION.incrementAndGet();
        pruneDeadRings();
        FROZEN.set(false);
        failureAnchor = FailureAnchor.empty();
        syncRingsDropped = 0L;
        syncIncompleteRings = 0L;
        syncEntriesDropped = 0L;
        synchronized (CLOCK_RNG_LOCK) {
            Arrays.fill(CLOCK_RNG_RING, null);
            clockRngHead = 0;
            clockRngCount = 0;
            CLOCK_RNG_SEQ.set(0L);
        }
        synchronized (WIRE_LOCK) {
            WIRE_SLAB.clear();
            wireBytesUsed = 0;
            wireFramesEvicted = 0L;
            wireFramesTruncated = 0L;
            WIRE_SEQ.set(0L);
        }
        synchronized (TABLE_LOCK) {
            ENV_VARS.clear();
            SYS_PROPS.clear();
            WORKSPACE_FILES_READ.clear();
            WORKER_PREFIX_TESTS.clear();
        }
        SITE_ID_TO_SYMBOL.clear();
        SYMBOL_TO_SITE_ID.clear();
        currentTargetId = "";
    }

    public static Path freezeOnFailure(String targetId, Throwable cause) {
        return freezeOnFailure(targetId, cause, true);
    }

    public static Path freezeOnFailure(String targetId, Throwable cause, boolean beforeTeardown) {
        if (!enabled || !FROZEN.compareAndSet(false, true)) {
            return null;
        }
        failureAnchor = captureFailureAnchor(targetId, cause, beforeTeardown);
        Path out = outputFile;
        if (out == null) {
            return null;
        }
        try {
            return flushToFile(out);
        } catch (IOException ignored) {
            return null;
        }
    }

    private static FailureAnchor captureFailureAnchor(
            String targetId,
            Throwable cause,
            boolean beforeTeardown
    ) {
        String exClass = cause != null ? cause.getClass().getName() : "";
        String msg = (cause != null && cause.getMessage() != null) ? cause.getMessage() : "";
        List<String> frames = cause != null
                ? formatStackFrames(cause.getStackTrace(), MAX_FAILURE_STACK_FRAMES)
                : Collections.<String>emptyList();
        List<SampledThread> sampledThreads = captureSampledThreads();
        return new FailureAnchor(
                targetId != null ? targetId : "",
                exClass,
                msg,
                frames,
                beforeTeardown,
                sampledThreads
        );
    }

    private static List<String> formatStackFrames(StackTraceElement[] trace, int maxFrames) {
        if (trace == null || trace.length == 0) {
            return Collections.emptyList();
        }
        int limit = Math.min(trace.length, maxFrames);
        List<String> frames = new ArrayList<String>(limit);
        for (int i = 0; i < limit; i++) {
            StackTraceElement ste = trace[i];
            if (ste != null) {
                frames.add(ste.toString());
            }
        }
        return frames;
    }

    private static List<SampledThread> captureSampledThreads() {
        Map<Thread, StackTraceElement[]> all = Thread.getAllStackTraces();
        if (all == null || all.isEmpty()) {
            return Collections.emptyList();
        }
        List<SampledThread> threads = new ArrayList<SampledThread>(all.size());
        for (Map.Entry<Thread, StackTraceElement[]> entry : all.entrySet()) {
            Thread t = entry.getKey();
            if (t == null) {
                continue;
            }
            long tid = t.getId();
            String name = t.getName() != null ? t.getName() : ("thread-" + tid);
            Thread.State state = t.getState();
            String stateName = state != null ? state.name() : "UNKNOWN";
            List<String> frames = formatStackFrames(entry.getValue(), MAX_THREAD_STACK_FRAMES);
            threads.add(new SampledThread(tid, name, stateName, frames));
        }
        Collections.sort(threads, new Comparator<SampledThread>() {
            @Override
            public int compare(SampledThread a, SampledThread b) {
                return Long.compare(a.threadId, b.threadId);
            }
        });
        if (threads.size() > MAX_SAMPLED_THREADS) {
            return new ArrayList<SampledThread>(threads.subList(0, MAX_SAMPLED_THREADS));
        }
        return threads;
    }

    public static byte[] encodeBinary() {
        Map<Integer, String> siteTable = snapshotSiteTable();
        int slabCount = siteTable.isEmpty() ? SLAB_COUNT : (SLAB_COUNT + 1);
        ByteArrayOutputStream out = new ByteArrayOutputStream(512);
        out.write(MAGIC, 0, MAGIC.length);
        writeU32LE(out, VERSION);
        writeU32LE(out, slabCount);

        // Slab 1: SyncRing
        List<SyncRingEntry> syncEntries = snapshotSyncEntries();
        ByteArrayOutputStream s1 = new ByteArrayOutputStream(4 + syncEntries.size() * 29);
        writeU32LE(s1, syncEntries.size());
        for (int i = 0; i < syncEntries.size(); i++) {
            SyncRingEntry entry = syncEntries.get(i);
            writeU64LE(s1, entry.threadId);
            writeU64LE(s1, entry.lamportClock);
            writeU8(s1, entry.opKind.code());
            writeU64LE(s1, entry.resourceId);
            writeU32LE(s1, entry.siteId);
        }
        writeSlab(out, SLAB_TAG_SYNC, s1.toByteArray());

        // Slab 2: EntropyHeader + ClockRngRing
        EntropyHeader header = entropyHeader;
        List<ClockRngEntry> clockEntries = snapshotClockRngEntries();
        ByteArrayOutputStream s2 = new ByteArrayOutputStream(64 + clockEntries.size() * 37);
        writeU64LE(s2, header.masterEntropySeed);
        if (header.salt32l != null) {
            writeU8(s2, 1);
            writeU64LE(s2, header.salt32l.longValue());
        } else {
            writeU8(s2, 0);
        }
        if (header.pythonHashSeed != null) {
            writeU8(s2, 1);
            writeU32LE(s2, header.pythonHashSeed.intValue());
        } else {
            writeU8(s2, 0);
        }
        writeU64LE(s2, header.virtualClockEpochNs);
        writeString(s2, header.timezone);
        writeString(s2, header.locale);
        writeU32LE(s2, clockEntries.size());
        for (int i = 0; i < clockEntries.size(); i++) {
            ClockRngEntry entry = clockEntries.get(i);
            writeU64LE(s2, entry.seq);
            writeU64LE(s2, entry.threadId);
            writeU8(s2, entry.kind.code());
            writeU32LE(s2, entry.siteId);
            writeU64LE(s2, entry.valueU64);
            writeU64LE(s2, entry.valueI64);
        }
        writeSlab(out, SLAB_TAG_ENTROPY_CLOCK, s2.toByteArray());

        // Slab 3: WireFrameSlab
        List<WireFrame> frames = snapshotWireFrames();
        ByteArrayOutputStream s3 = new ByteArrayOutputStream(4 + frames.size() * 32);
        writeU32LE(s3, frames.size());
        for (int i = 0; i < frames.size(); i++) {
            WireFrame frame = frames.get(i);
            writeU64LE(s3, frame.connId);
            writeU8(s3, frame.protocol.code());
            writeU8(s3, frame.direction.code());
            writeU64LE(s3, frame.seq);
            writeBytes(s3, frame.payloadBytes);
        }
        writeSlab(out, SLAB_TAG_WIRE, s3.toByteArray());

        // Slab 4: EnvFileTable + WorkerPrefixLog
        TreeMap<String, String> envCopy;
        TreeMap<String, String> sysCopy;
        List<String> filesCopy;
        List<String> prefixCopy;
        synchronized (TABLE_LOCK) {
            envCopy = new TreeMap<String, String>(ENV_VARS);
            sysCopy = new TreeMap<String, String>(SYS_PROPS);
            filesCopy = new ArrayList<String>(WORKSPACE_FILES_READ);
            prefixCopy = new ArrayList<String>(WORKER_PREFIX_TESTS);
        }
        ByteArrayOutputStream s4 = new ByteArrayOutputStream(128);
        writeSortedMap(s4, envCopy);
        writeSortedMap(s4, sysCopy);
        writeStringList(s4, filesCopy);
        writeStringList(s4, prefixCopy);
        writeSlab(out, SLAB_TAG_ENV_FILE, s4.toByteArray());

        // Slab 5: FailureAnchor
        FailureAnchor anchor = failureAnchor;
        ByteArrayOutputStream s5 = new ByteArrayOutputStream(128);
        writeString(s5, anchor.targetId);
        writeString(s5, anchor.exceptionClass);
        writeString(s5, anchor.message);
        writeStringList(s5, anchor.stackFrames);
        writeU8(s5, anchor.frozenBeforeTeardown ? 1 : 0);
        writeU32LE(s5, anchor.sampledThreads.size());
        for (int i = 0; i < anchor.sampledThreads.size(); i++) {
            SampledThread thread = anchor.sampledThreads.get(i);
            writeU64LE(s5, thread.threadId);
            writeString(s5, thread.name);
            writeString(s5, thread.state);
            writeStringList(s5, thread.stackFrames);
        }
        writeSlab(out, SLAB_TAG_FAILURE, s5.toByteArray());

        // Slab 6 (optional): SiteInternTable
        if (!siteTable.isEmpty()) {
            ByteArrayOutputStream s6 = new ByteArrayOutputStream(4 + siteTable.size() * 32);
            writeU32LE(s6, siteTable.size());
            for (Map.Entry<Integer, String> e : siteTable.entrySet()) {
                writeU32LE(s6, e.getKey().intValue());
                writeString(s6, e.getValue());
            }
            writeSlab(out, SLAB_TAG_SITE_TABLE, s6.toByteArray());
        }

        byte[] body = out.toByteArray();
        byte[] digest = sha256(body);
        byte[] full = new byte[body.length + FOOTER_LEN];
        System.arraycopy(body, 0, full, 0, body.length);
        System.arraycopy(digest, 0, full, body.length, FOOTER_LEN);
        return full;
    }

    public static Path flushToFile(Path path) throws IOException {
        if (path == null) {
            throw new IOException("Capsule output path is null");
        }
        Path parent = path.getParent();
        if (parent != null) {
            Files.createDirectories(parent);
        }
        byte[] encoded = encodeBinary();
        Files.write(path, encoded);
        return path;
    }

    public static boolean verifyBinarySha256(byte[] bytes) {
        if (bytes == null || bytes.length < HEADER_LEN + FOOTER_LEN) {
            return false;
        }
        int bodyLen = bytes.length - FOOTER_LEN;
        MessageDigest md = newSha256Digest();
        md.update(bytes, 0, bodyLen);
        byte[] computed = md.digest();
        byte[] footer = Arrays.copyOfRange(bytes, bodyLen, bytes.length);
        return MessageDigest.isEqual(computed, footer);
    }

    private static final int SYNC_SNAPSHOT_MAX_RETRIES = 64;

    private static List<SyncRingEntry> copySyncRingEntries(
            ThreadSyncRing ring, long published, int skipIdx, long[] skippedOut) {
        long start = Math.max(0L, published - SYNC_SLOTS_PER_THREAD);
        List<SyncRingEntry> ringEntries = new ArrayList<SyncRingEntry>((int) (published - start));
        long skipped = 0L;
        for (long seq = start; seq < published; seq++) {
            int idx = (int) (seq & SYNC_SLOT_MASK);
            if (idx == skipIdx) {
                skipped++;
                continue;
            }
            SyncOpKind kind = SyncOpKind.fromCode(ring.opKinds[idx]);
            if (kind == null) {
                continue;
            }
            ringEntries.add(new SyncRingEntry(
                    ring.threadId,
                    ring.lamportClocks[idx],
                    kind,
                    ring.resourceIds[idx],
                    ring.siteIds[idx]
            ));
        }
        if (skippedOut != null && skippedOut.length > 0) {
            skippedOut[0] = skipped;
        }
        return ringEntries;
    }

    public static List<SyncRingEntry> snapshotSyncEntries() {
        int curGen = GENERATION.get();
        List<SyncRingEntry> out = new ArrayList<SyncRingEntry>();
        long ringsDroppedInPass = 0L;
        long incompleteRingsInPass = 0L;
        long entriesDroppedInPass = 0L;
        long[] skippedHolder = new long[1];
        for (ThreadSyncRing ring : ALL_RINGS) {
            List<SyncRingEntry> committedRingEntries = null;
            boolean ringResolved = false;
            for (int attempt = 0; attempt < SYNC_SNAPSHOT_MAX_RETRIES; attempt++) {
                long seqBefore = ring.inFlightSeq.get();
                if ((seqBefore & 1L) != 0L) {
                    if (attempt >= 8) {
                        Thread.yield();
                    }
                    continue;
                }
                if (ring.generation != curGen) {
                    committedRingEntries = Collections.emptyList();
                    ringResolved = true;
                    break;
                }
                long published = ring.published;
                if (published <= 0L) {
                    committedRingEntries = Collections.emptyList();
                    ringResolved = true;
                    break;
                }
                List<SyncRingEntry> ringEntries = copySyncRingEntries(ring, published, -1, null);
                long publishedAfter = ring.published;
                long seqAfter = ring.inFlightSeq.get();
                if ((seqAfter & 1L) == 0L
                        && seqAfter == seqBefore
                        && ring.generation == curGen
                        && publishedAfter == published) {
                    committedRingEntries = ringEntries;
                    ringResolved = true;
                    break;
                }
                if (attempt >= 8) {
                    Thread.yield();
                }
            }
            if (!ringResolved) {
                // Retries exhausted: if a single paused in-flight slot is identifiable and the writer
                // stays stationary across the read, copy the committed prefix skipping only that slot.
                long seqBefore = ring.inFlightSeq.get();
                long activeSlotSeq = ring.inFlightSlotSeq;
                int ringGen = ring.generation;
                long published = ring.published;
                if (ringGen != curGen) {
                    committedRingEntries = Collections.emptyList();
                    ringResolved = true;
                } else if ((seqBefore & 1L) == 0L) {
                    if (published <= 0L) {
                        committedRingEntries = Collections.emptyList();
                        ringResolved = true;
                    } else {
                        List<SyncRingEntry> ringEntries = copySyncRingEntries(ring, published, -1, null);
                        long publishedAfter = ring.published;
                        long seqAfter = ring.inFlightSeq.get();
                        if ((seqAfter & 1L) == 0L
                                && seqAfter == seqBefore
                                && ring.generation == curGen
                                && publishedAfter == published) {
                            committedRingEntries = ringEntries;
                            ringResolved = true;
                        }
                    }
                } else if (activeSlotSeq >= 0L) {
                    int skipIdx = (int) (activeSlotSeq & SYNC_SLOT_MASK);
                    List<SyncRingEntry> ringEntries = published > 0L
                            ? copySyncRingEntries(ring, published, skipIdx, skippedHolder)
                            : Collections.<SyncRingEntry>emptyList();
                    long publishedAfter = ring.published;
                    long seqAfter = ring.inFlightSeq.get();
                    if (seqAfter == seqBefore
                            && ring.generation == curGen
                            && publishedAfter == published) {
                        committedRingEntries = ringEntries;
                        ringResolved = true;
                        incompleteRingsInPass++;
                        if (published > 0L) {
                            entriesDroppedInPass += skippedHolder[0];
                        }
                    }
                }
                if (!ringResolved) {
                    ringsDroppedInPass++;
                    incompleteRingsInPass++;
                    if (published > 0L) {
                        entriesDroppedInPass += Math.min(published, (long) SYNC_SLOTS_PER_THREAD);
                    }
                }
            }
            if (committedRingEntries != null && !committedRingEntries.isEmpty()) {
                out.addAll(committedRingEntries);
            }
        }
        syncRingsDropped = ringsDroppedInPass;
        syncIncompleteRings = incompleteRingsInPass;
        syncEntriesDropped = entriesDroppedInPass;
        Collections.sort(out, new Comparator<SyncRingEntry>() {
            @Override
            public int compare(SyncRingEntry a, SyncRingEntry b) {
                int cmp = Long.compare(a.lamportClock, b.lamportClock);
                if (cmp != 0) {
                    return cmp;
                }
                return Long.compare(a.threadId, b.threadId);
            }
        });
        return out;
    }

    public static List<ClockRngEntry> snapshotClockRngEntries() {
        synchronized (CLOCK_RNG_LOCK) {
            if (clockRngCount == 0) {
                return Collections.emptyList();
            }
            List<ClockRngEntry> out = new ArrayList<ClockRngEntry>(clockRngCount);
            int start = (clockRngHead - clockRngCount + CLOCK_RNG_CAP) % CLOCK_RNG_CAP;
            for (int i = 0; i < clockRngCount; i++) {
                ClockRngEntry entry = CLOCK_RNG_RING[(start + i) % CLOCK_RNG_CAP];
                if (entry != null) {
                    out.add(entry);
                }
            }
            return out;
        }
    }

    public static List<WireFrame> snapshotWireFrames() {
        synchronized (WIRE_LOCK) {
            if (WIRE_SLAB.isEmpty()) {
                return Collections.emptyList();
            }
            return new ArrayList<WireFrame>(WIRE_SLAB);
        }
    }

    public static FailureAnchor getFailureAnchor() {
        return failureAnchor;
    }

    public static int getWireSlabBytesUsed() {
        synchronized (WIRE_LOCK) {
            return wireBytesUsed;
        }
    }

    /**
     * Frames dropped from the wire slab by its byte or frame budget since the last reset (A2:PROF-08).
     * Not part of the v2 binary (the decoder rejects unknown slab bytes); a non-zero value means the
     * captured wire stream is incomplete.
     */
    public static long getWireFramesEvicted() {
        synchronized (WIRE_LOCK) {
            return wireFramesEvicted;
        }
    }

    /** Frames whose payload exceeded {@link #WIRE_SLAB_MAX_BYTES} and was cut to that length (A2:PROF-08). */
    public static long getWireFramesTruncated() {
        synchronized (WIRE_LOCK) {
            return wireFramesTruncated;
        }
    }

    /**
     * Thread sync rings dropped completely in the most recent {@link #snapshotSyncEntries()} call because
     * seqlock retries were exhausted without a stationary single-slot prefix.
     */
    public static long getSyncRingsDropped() {
        return syncRingsDropped;
    }

    /**
     * Thread sync rings in the most recent {@link #snapshotSyncEntries()} call that exhausted seqlock
     * retries (either salvaged as a committed prefix with the in-flight slot skipped, or dropped).
     */
    public static long getSyncIncompleteRings() {
        return syncIncompleteRings;
    }

    /**
     * Committed sync-ring entries omitted in the most recent {@link #snapshotSyncEntries()} call due to
     * seqlock retry exhaustion (the skipped overlapped slot or the dropped ring window).
     */
    public static long getSyncEntriesDropped() {
        return syncEntriesDropped;
    }

    /** Returns {@code true} if the most recent sync snapshot omitted any in-flight or dropped ring data. */
    public static boolean isSyncCaptureIncomplete() {
        return syncIncompleteRings > 0L || syncRingsDropped > 0L || syncEntriesDropped > 0L;
    }

    private static void writeU8(ByteArrayOutputStream buf, int v) {
        buf.write(v & 0xFF);
    }

    private static void writeU32LE(ByteArrayOutputStream buf, int v) {
        buf.write(v & 0xFF);
        buf.write((v >>> 8) & 0xFF);
        buf.write((v >>> 16) & 0xFF);
        buf.write((v >>> 24) & 0xFF);
    }

    private static void writeU64LE(ByteArrayOutputStream buf, long v) {
        buf.write((int) (v & 0xFFL));
        buf.write((int) ((v >>> 8) & 0xFFL));
        buf.write((int) ((v >>> 16) & 0xFFL));
        buf.write((int) ((v >>> 24) & 0xFFL));
        buf.write((int) ((v >>> 32) & 0xFFL));
        buf.write((int) ((v >>> 40) & 0xFFL));
        buf.write((int) ((v >>> 48) & 0xFFL));
        buf.write((int) ((v >>> 56) & 0xFFL));
    }

    private static void writeBytes(ByteArrayOutputStream buf, byte[] bytes) {
        byte[] data = bytes != null ? bytes : EMPTY_BYTES;
        writeU32LE(buf, data.length);
        buf.write(data, 0, data.length);
    }

    private static void writeString(ByteArrayOutputStream buf, String s) {
        byte[] utf8 = (s != null ? s : "").getBytes(StandardCharsets.UTF_8);
        writeU32LE(buf, utf8.length);
        buf.write(utf8, 0, utf8.length);
    }

    private static void writeStringList(ByteArrayOutputStream buf, List<String> items) {
        writeU32LE(buf, items.size());
        for (int i = 0; i < items.size(); i++) {
            writeString(buf, items.get(i));
        }
    }

    private static void writeSortedMap(ByteArrayOutputStream buf, Map<String, String> map) {
        writeU32LE(buf, map.size());
        for (Map.Entry<String, String> entry : map.entrySet()) {
            writeString(buf, entry.getKey());
            writeString(buf, entry.getValue());
        }
    }

    private static void writeSlab(ByteArrayOutputStream out, int tag, byte[] payload) {
        writeU8(out, tag);
        writeU32LE(out, payload.length);
        out.write(payload, 0, payload.length);
    }

    private static MessageDigest newSha256Digest() {
        try {
            return MessageDigest.getInstance("SHA-256");
        } catch (NoSuchAlgorithmException e) {
            throw new IllegalStateException("SHA-256 MessageDigest unavailable", e);
        }
    }

    private static byte[] sha256(byte[] input) {
        return newSha256Digest().digest(input);
    }
}
