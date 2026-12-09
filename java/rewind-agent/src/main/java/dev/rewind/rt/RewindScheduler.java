package dev.rewind.rt;

import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.EventLog.EventKind;
import dev.rewind.rt.ScheduleCodec.ScheduleData;
import dev.rewind.rt.ScheduleCodec.StepRecord;

import java.io.BufferedReader;
import java.io.IOException;
import java.io.InputStreamReader;
import java.lang.ref.ReferenceQueue;
import java.lang.ref.WeakReference;
import java.net.InetAddress;
import java.net.SocketAddress;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.LinkOption;
import java.nio.file.Path;
import java.time.Instant;
import java.time.ZoneId;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collection;
import java.util.Collections;
import java.util.Comparator;
import java.util.Deque;
import java.util.HashMap;
import java.util.IdentityHashMap;
import java.util.Iterator;
import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Objects;
import java.util.Optional;
import java.util.Set;
import java.util.TreeMap;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.locks.Condition;
import java.util.concurrent.locks.ReentrantLock;
import java.util.function.Function;
import java.util.stream.Stream;

/**
 * Single-token cooperative deterministic scheduler for JVM concurrency testing.
 * Zero external dependencies (java.base only).
 */
public final class RewindScheduler {

    public enum Mode {
        RUN, REPLAY, FORK
    }

    public enum Strategy {
        PCT, RANDOM, WAKEUP, PCT_SYNC, CONFLICT, STARVE;

        public static Strategy parse(String raw) {
            if (raw == null || raw.isBlank()) {
                return PCT;
            }
            String norm = raw.trim().toLowerCase(Locale.ROOT);
            if ("random".equals(norm)) {
                return RANDOM;
            }
            if ("wakeup".equals(norm)) {
                return WAKEUP;
            }
            if ("pct-sync".equals(norm) || "pct_sync".equals(norm)) {
                return PCT_SYNC;
            }
            if ("conflict".equals(norm)) {
                return CONFLICT;
            }
            if ("starve".equals(norm)) {
                return STARVE;
            }
            return PCT;
        }
    }

    public static Strategy parseStrategy(String raw) {
        return Strategy.parse(raw);
    }

    public enum ThreadStatus {
        RUNNABLE, BLOCKED, EXITED
    }

    public static final class SessionConfig {
        public String runId = "local";
        public Path runDir;
        public Mode mode = Mode.RUN;
        public Strategy strategy = Strategy.PCT;
        public long seed = 0L;
        public int depth = 3;
        public long maxSteps = 100_000L;
        public long timeoutVirtualNs = 30_000_000_000L;
        public Long forkFromStep = null;
        public Path parentSchedulePath = null;
        public Path parentEventsPath = null;
        public long unmanagedBlockMs = 2000L;
        public boolean haltOnUnwindTimeout = false;
        public Path workerResultPath = null;
        public boolean debug = false;
        public boolean detectExternalIo = false;
        public boolean failOnExternalIo = false;
        public List<String> faultInject = new ArrayList<>();
        public int virtualCpus = 4;
        public String timezone = "UTC";
        public String locale = "ROOT";
        public boolean clockChaos = false;
        public String clockEpochPreset = null;
        public boolean listdirShuffle = false;
        public boolean hermeticFs = false;
        public boolean failOnUnhermeticFs = false;
        public boolean gcChaos = false;
        public Long testOrderSeed = null;
        public boolean checkStateLeak = false;
        public boolean detectSubprocess = false;
        public Path projectRoot = null;
        public boolean detectLockCycles = false;
        public boolean detectRaces = false;
        public boolean checkResourceLeaks = false;
        public boolean seedEntropy = false;
        public Long pctHorizon = null;
        public Set<String> conflictSites = null;
        public boolean spuriousWakeups = false;
        public boolean staleReads = false;
        public boolean timeoutChaos = false;
        public boolean interruptChaos = false;
    }

    private static String propOrEnv(String prop, String env) {
        String p = System.getProperty(prop);
        if (p != null && !p.isBlank()) {
            return p.trim();
        }
        String e = System.getenv(env);
        if (e != null && !e.isBlank()) {
            return e.trim();
        }
        return null;
    }

    private static Boolean propOrEnvBool(String prop, String env) {
        String v = propOrEnv(prop, env);
        if (v == null) {
            return null;
        }
        return "true".equalsIgnoreCase(v) || "1".equals(v);
    }

    private static List<String> splitCsvTokens(String raw) {
        List<String> out = new ArrayList<>();
        if (raw == null || raw.isBlank()) {
            return out;
        }
        for (String part : raw.split(",")) {
            String trimmed = part.trim();
            if (!trimmed.isEmpty()) {
                out.add(trimmed);
            }
        }
        return out;
    }

    public static void applySystemProperties(SessionConfig cfg) {
        if (cfg == null) {
            return;
        }
        String strat = propOrEnv("rewind.strategy", "REWIND_STRATEGY");
        if (strat != null) cfg.strategy = Strategy.parse(strat);

        String depth = propOrEnv("rewind.depth", "REWIND_DEPTH");
        if (depth != null) cfg.depth = Integer.parseInt(depth);

        String maxSteps = propOrEnv("rewind.maxSteps", "REWIND_MAX_STEPS");
        if (maxSteps != null) cfg.maxSteps = Long.parseLong(maxSteps);

        String timeoutMs = propOrEnv("rewind.timeoutVirtualMs", "REWIND_TIMEOUT_VIRTUAL_MS");
        if (timeoutMs != null) cfg.timeoutVirtualNs = satMul(Long.parseLong(timeoutMs), 1_000_000L);

        String blockMs = propOrEnv("rewind.unmanagedBlockMs", "REWIND_UNMANAGED_BLOCK_MS");
        if (blockMs != null) cfg.unmanagedBlockMs = Long.parseLong(blockMs);

        String vCpus = propOrEnv("rewind.virtualCpus", "REWIND_VIRTUAL_CPUS");
        if (vCpus != null) {
            int parsed = Integer.parseInt(vCpus);
            if (parsed > 0) cfg.virtualCpus = parsed;
        }

        String tz = propOrEnv("rewind.timezone", "REWIND_TIMEZONE");
        if (tz != null) cfg.timezone = tz;

        String loc = propOrEnv("rewind.locale", "REWIND_LOCALE");
        if (loc != null) cfg.locale = loc;

        Boolean clockChaos = propOrEnvBool("rewind.clockChaos", "REWIND_CLOCK_CHAOS");
        if (clockChaos != null) cfg.clockChaos = clockChaos;

        String clockPreset = propOrEnv("rewind.clockEpochPreset", "REWIND_CLOCK_EPOCH_PRESET");
        if (clockPreset != null) cfg.clockEpochPreset = clockPreset;

        Boolean listdirShuffle = propOrEnvBool("rewind.listdirShuffle", "REWIND_LISTDIR_SHUFFLE");
        if (listdirShuffle != null) cfg.listdirShuffle = listdirShuffle;

        Boolean hermeticFs = propOrEnvBool("rewind.hermeticFs", "REWIND_HERMETIC_FS");
        if (hermeticFs != null) cfg.hermeticFs = hermeticFs;

        Boolean failUnhermetic = propOrEnvBool("rewind.failOnUnhermeticFs", "REWIND_FAIL_ON_UNHERMETIC_FS");
        if (failUnhermetic != null) cfg.failOnUnhermeticFs = failUnhermetic;

        Boolean gcChaos = propOrEnvBool("rewind.gcChaos", "REWIND_GC_CHAOS");
        if (gcChaos != null) cfg.gcChaos = gcChaos;

        Boolean checkStateLeak = propOrEnvBool("rewind.checkStateLeak", "REWIND_CHECK_STATE_LEAK");
        if (checkStateLeak != null) cfg.checkStateLeak = checkStateLeak;

        Boolean detectSubprocess = propOrEnvBool("rewind.detectSubprocess", "REWIND_DETECT_SUBPROCESS");
        if (detectSubprocess != null) cfg.detectSubprocess = detectSubprocess;

        Boolean detectExtIo = propOrEnvBool("rewind.detectExternalIo", "REWIND_DETECT_EXTERNAL_IO");
        if (detectExtIo != null) cfg.detectExternalIo = detectExtIo;

        Boolean failExtIo = propOrEnvBool("rewind.failOnExternalIo", "REWIND_FAIL_ON_EXTERNAL_IO");
        if (failExtIo != null) cfg.failOnExternalIo = failExtIo;

        String faultInject = propOrEnv("rewind.faultInject", "REWIND_FAULT_INJECT");
        if (faultInject != null) {
            List<String> faults = splitCsvTokens(faultInject);
            if (!faults.isEmpty()) cfg.faultInject = faults;
        }

        String testOrderSeed = propOrEnv("rewind.testOrderSeed", "REWIND_TEST_ORDER_SEED");
        if (testOrderSeed != null) cfg.testOrderSeed = Long.parseUnsignedLong(testOrderSeed);

        String projectRoot = propOrEnv("rewind.projectRoot", "REWIND_PROJECT_ROOT");
        if (projectRoot != null) cfg.projectRoot = Path.of(projectRoot);

        Boolean detectLockCycles = propOrEnvBool("rewind.detectLockCycles", "REWIND_DETECT_LOCK_CYCLES");
        if (detectLockCycles != null) cfg.detectLockCycles = detectLockCycles;

        Boolean detectRaces = propOrEnvBool("rewind.detectRaces", "REWIND_DETECT_RACES");
        if (detectRaces != null) cfg.detectRaces = detectRaces;

        Boolean checkResourceLeaks = propOrEnvBool("rewind.checkResourceLeaks", "REWIND_CHECK_RESOURCE_LEAKS");
        if (checkResourceLeaks != null) cfg.checkResourceLeaks = checkResourceLeaks;

        Boolean seedEntropy = propOrEnvBool("rewind.seedEntropy", "REWIND_SEED_ENTROPY");
        if (seedEntropy != null) cfg.seedEntropy = seedEntropy;

        String pctHorizon = propOrEnv("rewind.pctHorizon", "REWIND_PCT_HORIZON");
        if (pctHorizon != null) cfg.pctHorizon = Long.parseLong(pctHorizon);

        String conflictSites = propOrEnv("rewind.conflictSites", "REWIND_CONFLICT_SITES");
        if (conflictSites != null) {
            List<String> tokens = splitCsvTokens(conflictSites);
            if (!tokens.isEmpty()) cfg.conflictSites = new LinkedHashSet<>(tokens);
        }

        Boolean spuriousWakeups = propOrEnvBool("rewind.spuriousWakeups", "REWIND_SPURIOUS_WAKEUPS");
        if (spuriousWakeups != null) cfg.spuriousWakeups = spuriousWakeups;

        Boolean staleReads = propOrEnvBool("rewind.staleReads", "REWIND_STALE_READS");
        if (staleReads != null) cfg.staleReads = staleReads;

        Boolean timeoutChaos = propOrEnvBool("rewind.timeoutChaos", "REWIND_TIMEOUT_CHAOS");
        if (timeoutChaos != null) cfg.timeoutChaos = timeoutChaos;

        Boolean interruptChaos = propOrEnvBool("rewind.interruptChaos", "REWIND_INTERRUPT_CHAOS");
        if (interruptChaos != null) cfg.interruptChaos = interruptChaos;
    }

    public static final class DeadlockEdge {
        public final String thread;
        public final List<String> holds;
        public final String waitsFor;

        public DeadlockEdge(String thread, List<String> holds, String waitsFor) {
            this.thread = thread;
            this.holds = holds;
            this.waitsFor = waitsFor;
        }
    }

    public static final class FailureInfo {
        public String kind;
        public String message;
        public Long step;
        public String thread;
        public String locFile;
        public Integer locLine;
        public String locFunction;
        public List<DeadlockEdge> deadlockCycle;
        public Long divStep;
        public String divExpected;
        public String divActual;
    }

    public static final class SessionResult {
        public String status = "pass";
        public int exitCode = 0;
        public long steps = 0;
        public long virtualTimeNs = 0;
        public long eventCount = 0;
        public String eventHash = "";
        public FailureInfo failure = null;
        public long durationMs = 0;
        public Path runDir;
    }

    static final class ThreadState {
        final int id;
        final String tid;
        final Thread javaThread;
        ThreadStatus status = ThreadStatus.RUNNABLE;
        boolean started = false;
        boolean exited = false;
        boolean hasTimeout = false;
        long wakeTimeNs = 0L;
        boolean unparkPermit = false;
        String waitingForResource = null;
        final Set<String> heldResources = new LinkedHashSet<>();
        final List<String> heldLockStack = new ArrayList<>();
        final Map<Integer, Long> hbClock = new HashMap<>();
        Map<Integer, Long> exitHb = null;
        Map<Integer, Long> unparkHb = null;
        int consecutiveSpuriousWakeups = 0;
        int tinyPollCount = 0;
        long pctBand = 0L;
        long pctSubprio = 0L;
        int clinitDepth = 0;
        int consecutiveSteps = 0;
        int consecutiveSyncSteps = 0;
        int spinStepCount = 0;
        int nonSpinSteps = 0;
        volatile boolean waitingInScheduler = false;
        volatile boolean yieldedByWatchdog = false;
        final Condition turnCond;

        ThreadState(int id, Thread javaThread, Condition turnCond) {
            this.id = id;
            this.tid = "T" + id;
            this.javaThread = javaThread;
            this.turnCond = turnCond;
        }
    }

    static final class VirtualMonitor {
        final String id;
        ThreadState owner = null;
        int recursion = 0;
        Map<Integer, Long> releaseHb = null;
        final List<ThreadState> entryWaiters = new ArrayList<>();
        final List<ThreadState> condWaiters = new ArrayList<>();

        VirtualMonitor(String id) {
            this.id = id;
        }
    }

    static final class VirtualLock {
        final String id;
        final boolean fair;
        final boolean internal;
        ThreadState owner = null;
        int holdCount = 0;
        Map<Integer, Long> releaseHb = null;
        final List<ThreadState> waiters = new ArrayList<>();

        VirtualLock(String id, boolean fair) {
            this(id, fair, false);
        }

        VirtualLock(String id, boolean fair, boolean internal) {
            this.id = id;
            this.fair = fair;
            this.internal = internal;
        }
    }

    static final class VirtualCondition {
        final String id;
        final VirtualLock lock;
        final List<ThreadState> waiters = new ArrayList<>();

        VirtualCondition(String id, VirtualLock lock) {
            this.id = id;
            this.lock = lock;
        }
    }

    private static final long BASE_EPOCH_MS = 1_770_000_000_000L;

    private static final Set<String> INTERNAL_THREAD_NAMES = Set.of(
            "Finalizer",
            "Reference Handler",
            "Signal Dispatcher",
            "Notification Thread",
            "Common-Cleaner",
            "Attach Listener",
            "rewind-watchdog",
            "DestroyJavaVM",
            "Coroutines Debugger Cleaner"
    );

    static boolean isJvmInternalThread(String name) {
        if (name == null) {
            return false;
        }
        return INTERNAL_THREAD_NAMES.contains(name)
                || name.endsWith(" handler")
                || name.startsWith("Cleaner-")
                || "com.google.common.base.internal.Finalizer".equals(name)
                || "Native reference cleanup thread".equals(name)
                || "com.amazon.corretto.crypto.provider.Janitor".equals(name)
                || name.startsWith("com.amazon.corretto.crypto.provider.Janitor$")
                || "kotlinx.coroutines.debug.internal.DebugProbesImpl".equals(name)
                || name.startsWith("kotlinx.coroutines.debug.internal.DebugProbesImpl$");
    }

    private static final class TrackedProcess {
        final Process process;
        final String loc;
        final String cmd;

        TrackedProcess(Process process, String loc, String cmd) {
            this.process = process;
            this.loc = loc;
            this.cmd = cmd;
        }
    }

    private static volatile boolean active = false;
    private static volatile boolean externalBoundaryActive = false;
    private static volatile boolean subprocessBoundaryActive = false;
    private static volatile boolean hermeticFsBoundaryActive = false;
    private static volatile boolean listdirShuffleBoundaryActive = false;
    private static volatile boolean checkResourceLeaksBoundaryActive = false;
    private static volatile boolean seedEntropyBoundaryActive = false;
    private static volatile boolean detectRacesBoundaryActive = false;
    private static volatile boolean staleReadsBoundaryActive = false;
    private static RewindScheduler currentInstance = null;

    public static boolean isActive() {
        return active;
    }

    public static boolean isExternalBoundaryActive() {
        return active && externalBoundaryActive;
    }

    public static boolean isSubprocessBoundaryActive() {
        return active && subprocessBoundaryActive;
    }

    public static boolean isHermeticFsActive() {
        return active && hermeticFsBoundaryActive;
    }

    public static boolean isListdirShuffleActive() {
        return active && listdirShuffleBoundaryActive;
    }

    public static boolean isCheckResourceLeaksActive() {
        return active && checkResourceLeaksBoundaryActive;
    }

    public static boolean isSeedEntropyActive() {
        return active && seedEntropyBoundaryActive;
    }

    public static boolean isDetectRacesActive() {
        return active && detectRacesBoundaryActive;
    }

    public static boolean isStaleReadsActive() {
        return active && staleReadsBoundaryActive;
    }

    public static void touchHeartbeat() {
        RewindScheduler sched = currentInstance;
        if (sched != null) {
            sched.lastStepWallNs = System.nanoTime();
        }
    }

    public static RewindScheduler current() {
        return currentInstance;
    }

    private final SessionConfig config;
    private final ZoneId virtualZoneId;
    private final Locale virtualLocale;
    private final long baseWallEpochMs;
    private final ReentrantLock schedLock = new ReentrantLock();

    static long satAdd(long a, long b) {
        if (b > 0 && a > Long.MAX_VALUE - b) return Long.MAX_VALUE;
        if (b < 0 && a < Long.MIN_VALUE - b) return Long.MIN_VALUE;
        return a + b;
    }

    static long satMul(long a, long b) {
        if (a == 0 || b == 0) return 0L;
        if (a > 0) {
            if (b > 0) {
                return a > Long.MAX_VALUE / b ? Long.MAX_VALUE : a * b;
            }
            return b < Long.MIN_VALUE / a ? Long.MIN_VALUE : a * b;
        }
        if (b > 0) {
            return a < Long.MIN_VALUE / b ? Long.MIN_VALUE : a * b;
        }
        if (a == Long.MIN_VALUE || b == Long.MIN_VALUE) return Long.MAX_VALUE;
        return (-a) > Long.MAX_VALUE / (-b) ? Long.MAX_VALUE : a * b;
    }

    static final class WeakIdentityMap<K, V> {
        private static final class WeakIdentityKey<K> extends WeakReference<K> {
            final int hash;

            WeakIdentityKey(K referent, ReferenceQueue<K> queue) {
                super(referent, queue);
                this.hash = System.identityHashCode(referent);
            }

            @Override
            public int hashCode() {
                return hash;
            }

            @Override
            public boolean equals(Object other) {
                if (this == other) return true;
                if (!(other instanceof WeakIdentityKey<?>)) return false;
                Object a = this.get();
                Object b = ((WeakIdentityKey<?>) other).get();
                return a != null && a == b;
            }
        }

        private final ReferenceQueue<K> queue = new ReferenceQueue<>();
        private final HashMap<WeakIdentityKey<K>, V> map = new HashMap<>();

        @SuppressWarnings("unchecked")
        void expungeStale() {
            WeakIdentityKey<K> ref;
            while ((ref = (WeakIdentityKey<K>) queue.poll()) != null) {
                map.remove(ref);
            }
        }

        V get(K key) {
            if (key == null) return null;
            expungeStale();
            return map.get(new WeakIdentityKey<>(key, null));
        }

        void put(K key, V value) {
            if (key == null) return;
            expungeStale();
            WeakIdentityKey<K> lookup = new WeakIdentityKey<>(key, null);
            if (map.containsKey(lookup)) {
                map.put(lookup, value);
            } else {
                map.put(new WeakIdentityKey<>(key, queue), value);
            }
        }

        V computeIfAbsent(K key, Function<? super K, ? extends V> mappingFunction) {
            expungeStale();
            WeakIdentityKey<K> lookup = new WeakIdentityKey<>(key, null);
            V val = map.get(lookup);
            if (val == null) {
                val = mappingFunction.apply(key);
                if (val != null) {
                    map.put(new WeakIdentityKey<>(key, queue), val);
                }
            }
            return val;
        }

        Collection<V> values() {
            expungeStale();
            return map.values();
        }
    }

    private final IdentityHashMap<Thread, ThreadState> threadMap = new IdentityHashMap<>();
    private final TreeMap<Integer, ThreadState> threadsById = new TreeMap<>();
    private final WeakIdentityMap<Object, VirtualMonitor> monitors = new WeakIdentityMap<>();
    private final WeakIdentityMap<Object, VirtualLock> locks = new WeakIdentityMap<>();
    private final WeakIdentityMap<Object, VirtualCondition> conditions = new WeakIdentityMap<>();
    private final WeakIdentityMap<Object, Integer> identityHashes = new WeakIdentityMap<>();
    private final WeakIdentityMap<Object, Map<Integer, Long>> atomicHb = new WeakIdentityMap<>();

    private int nextThreadId = 0;
    private int nextMonitorId = 1;
    private int nextLockId = 1;
    private int nextCondId = 1;
    private int nextIdentityHash = 1;

    private int activeTid = 0;
    volatile int liveThreadCount = 1;
    private volatile long step = 0L;
    private volatile long syncStep = 0L;
    private long virtualTimeNs = 0L;
    private long nanoReadOffset = 0L;
    private int spinSinceProgress = 0;
    private int consecutiveClockPolls = 0;

    private SplitMix64 schedRng;
    private SplitMix64 strategyRng;
    private SplitMix64 userRng;
    private SplitMix64 clockRng;
    private SplitMix64 wallChaosRng;
    private SplitMix64 fsRng;
    private SplitMix64 gcRng;
    private SplitMix64 entropyRng;
    private SplitMix64 spuriousWakeupRng;
    private SplitMix64 staleReadRng;
    private SplitMix64 timeoutChaosRng;
    private SplitMix64 interruptChaosRng;
    private boolean forkSwitched = false;
    private int starveVictimTid = -1;
    private int starveStepsRemaining = 0;
    private long wallClockSkewNs = 0L;
    private long wallClockReads = 0L;
    private int gcChaosCount = 0;
    private static final int MAX_GC_TRIGGERS = 16;
    private static final ThreadLocal<Boolean> IN_GC_CHAOS = new ThreadLocal<>();

    private boolean pctInitialized = false;
    private long[] changePoints = new long[0];
    private int cpCursor = 0;
    private long lowestBand = 0L;
    private long forkBaseSyncStep = 0L;
    private boolean conflictInitialized = false;
    private int conflictBudgetRemaining = 0;
    private int conflictSkipRemaining = 0;
    private final Set<String> normalizedConflictSites = new LinkedHashSet<>();
    private final Map<String, Integer> resourceFirstTid = new HashMap<>();
    private final Set<String> dynamicConflictResources = new LinkedHashSet<>();

    private static final int MAX_LOCK_EDGE_OBS = 16;
    private static final int MAX_LOCK_CYCLE_LEN = 8;
    private static final class LockEdgeObs {
        final int tid;
        final Set<String> guards;
        final String loc;

        LockEdgeObs(int tid, Set<String> guards, String loc) {
            this.tid = tid;
            this.guards = guards;
            this.loc = loc != null ? loc : "";
        }
    }
    private final Map<String, Map<String, List<LockEdgeObs>>> lockOrderGraph = new LinkedHashMap<>();
    private final Set<String> reportedLockCycles = new LinkedHashSet<>();

    private static final int MAX_RACE_FIELD_ENTRIES = 65_536;
    private static final class FieldKey extends WeakReference<Object> {
        final int targetHash;
        final String fieldId;
        final int hash;

        FieldKey(Object target, String fieldId, ReferenceQueue<Object> queue) {
            super(target, queue);
            this.targetHash = System.identityHashCode(target);
            this.fieldId = fieldId;
            this.hash = 31 * targetHash + fieldId.hashCode();
        }

        @Override
        public int hashCode() {
            return hash;
        }

        @Override
        public boolean equals(Object other) {
            if (this == other) return true;
            if (!(other instanceof FieldKey)) return false;
            FieldKey o = (FieldKey) other;
            if (this.targetHash != o.targetHash || !this.fieldId.equals(o.fieldId)) return false;
            Object a = this.get();
            Object b = o.get();
            return a != null && a == b;
        }
    }

    private static final class ThreadFieldAccess {
        long writeEpoch = 0L;
        Set<String> writeLocks = Collections.emptySet();
        String writeLoc = "";
        long readEpoch = 0L;
        Set<String> readLocks = Collections.emptySet();
        String readLoc = "";
    }

    private static final class FieldAccessEntry {
        final Map<Integer, ThreadFieldAccess> byThread = new HashMap<>();
        Set<String> concurrentLockset = null;
        boolean concurrentHasWrite = false;
    }

    private final ReferenceQueue<Object> raceFieldQueue = new ReferenceQueue<>();
    private final Map<FieldKey, FieldAccessEntry> raceFieldAccesses =
            new LinkedHashMap<>(1024, 0.75f, false) {
                @Override
                protected boolean removeEldestEntry(Map.Entry<FieldKey, FieldAccessEntry> eldest) {
                    return size() > MAX_RACE_FIELD_ENTRIES;
                }
            };
    private final Set<String> reportedRaceSites = new LinkedHashSet<>();

    private final ReferenceQueue<Object> volatileHbQueue = new ReferenceQueue<>();
    private final Map<FieldKey, Map<Integer, Long>> volatileHb =
            new LinkedHashMap<>(1024, 0.75f, false) {
                @Override
                protected boolean removeEldestEntry(Map.Entry<FieldKey, Map<Integer, Long>> eldest) {
                    return size() > MAX_RACE_FIELD_ENTRIES;
                }
            };

    private static final int MAX_STALE_FIELD_ENTRIES = 16_384;
    private static final int MAX_WRITE_HISTORY = 8;
    private static final class WriteRecord {
        final int writerTid;
        final long writerEpoch;
        final Object previousValue;
        final Object writtenValue;

        WriteRecord(int writerTid, long writerEpoch, Object previousValue, Object writtenValue) {
            this.writerTid = writerTid;
            this.writerEpoch = writerEpoch;
            this.previousValue = previousValue;
            this.writtenValue = writtenValue;
        }
    }
    private final ReferenceQueue<Object> staleFieldQueue = new ReferenceQueue<>();
    private final Map<FieldKey, ArrayDeque<WriteRecord>> staleFieldWrites =
            new LinkedHashMap<>(1024, 0.75f, false) {
                @Override
                protected boolean removeEldestEntry(Map.Entry<FieldKey, ArrayDeque<WriteRecord>> eldest) {
                    return size() > MAX_STALE_FIELD_ENTRIES;
                }
            };

    private static final class TrackedServerSocket {
        final WeakReference<java.net.ServerSocket> ref;
        final String createdLoc;

        TrackedServerSocket(java.net.ServerSocket sock, String createdLoc) {
            this.ref = new WeakReference<>(sock);
            this.createdLoc = createdLoc != null ? createdLoc : "";
        }
    }

    private static final class ResourceLeakRecord {
        final String loc;
        final String resourceKind;
        final String detail;

        ResourceLeakRecord(String loc, String resourceKind, String detail) {
            this.loc = loc != null ? loc : "";
            this.resourceKind = resourceKind;
            this.detail = detail != null ? detail : "";
        }
    }

    private final List<TrackedServerSocket> trackedServerSockets = new ArrayList<>();
    private final List<ResourceLeakRecord> recordedThreadLocalLeaks = new ArrayList<>();
    private final Deque<Integer> wakeupQueue = new ArrayDeque<>();
    private int wakeupDeferRemaining = 0;
    private boolean pendingWakeupHandoff = false;

    private ScheduleData parentSchedule = null;
    private ScheduleCodec.Writer scheduleWriter = null;
    private EventLog eventLog = null;

    private volatile boolean aborted = false;
    private volatile boolean finished = false;
    private volatile boolean sessionEnded = false;
    private final java.util.concurrent.CountDownLatch sessionEndedLatch = new java.util.concurrent.CountDownLatch(1);
    private String abortStatus = "error";
    private FailureInfo abortFailure = null;

    private boolean externalIoActive = false;
    private boolean faultNetLatency = false;
    private boolean faultNetError = false;
    private boolean faultTcpPartialRead = false;
    private boolean faultProcLatency = false;
    private boolean faultProcError = false;
    private boolean hermeticFsActive = false;
    private final List<Path> hermeticAllowedRoots = new ArrayList<>();
    private StateSnapshot sessionStartSnapshot = null;
    private final Object processSnapshotLock = new Object();
    private volatile boolean preSpawnSnapshotTaken = false;
    private long ourPgid = -1L;
    private final Set<Long> preSpawnPids = new LinkedHashSet<>();
    private final List<TrackedProcess> trackedProcesses = new ArrayList<>();

    private final long wallStartNs = System.nanoTime();
    private volatile long lastStepWallNs = System.nanoTime();
    private volatile Thread activeJavaThread = null;
    private volatile ThreadState activeThreadState = null;
    private Thread watchdogThread = null;
    private RewindExecutor commonPool = null;
    private RewindExecutor delayPool = null;

    private RewindScheduler(SessionConfig config) {
        this.config = config;
        this.virtualZoneId = parseZoneId(config.timezone);
        this.virtualLocale = parseLocale(config.locale);
        this.baseWallEpochMs = resolveBaseEpochMs(config.clockEpochPreset);
    }

    private static long resolveBaseEpochMs(String preset) {
        if (preset == null || preset.isBlank()) {
            return BASE_EPOCH_MS;
        }
        String norm = preset.trim().toLowerCase(Locale.ROOT);
        switch (norm) {
            case "midnight":
                return Instant.parse("2026-06-15T23:59:59.500Z").toEpochMilli();
            case "leap_day":
            case "leap-day":
                return Instant.parse("2024-02-29T23:59:59.500Z").toEpochMilli();
            case "y2038":
                return Instant.parse("2038-01-19T03:14:06.500Z").toEpochMilli();
            case "dst":
                return Instant.parse("2025-11-02T05:59:59.500Z").toEpochMilli();
            default:
                throw new IllegalArgumentException(
                        "Invalid clockEpochPreset '" + preset + "' (expected midnight, leap_day, y2038, or dst)");
        }
    }

    public SessionConfig getConfig() {
        return config;
    }

    public long getStep() {
        return step;
    }

    public long getSyncStep() {
        return syncStep;
    }

    private static ZoneId parseZoneId(String tz) {
        if (tz == null || tz.isBlank() || "UTC".equalsIgnoreCase(tz.trim())) {
            return ZoneId.of("UTC");
        }
        return ZoneId.of(tz.trim());
    }

    private static Locale parseLocale(String loc) {
        if (loc == null || loc.isBlank()
                || "ROOT".equalsIgnoreCase(loc.trim())
                || "C".equals(loc.trim())
                || "POSIX".equals(loc.trim())) {
            return Locale.ROOT;
        }
        return Locale.forLanguageTag(loc.trim().replace('_', '-'));
    }

    public int getVirtualCpus() {
        return config.virtualCpus > 0 ? config.virtualCpus : 4;
    }

    public ZoneId getVirtualZoneId() {
        return virtualZoneId;
    }

    public Locale getVirtualLocale() {
        return virtualLocale;
    }

    public static synchronized RewindScheduler startSession(SessionConfig config) throws IOException {
        if (active) {
            throw new IllegalStateException("RewindScheduler session already active");
        }
        RewindScheduler sched = new RewindScheduler(config);
        sched.init();
        return sched;
    }

    private void init() throws IOException {
        // Preload RewindAbortError before any worker threads or dynamic agents attach to avoid ClassCircularityError on abort/endSession.
        try {
            Class.forName("dev.rewind.rt.RewindAbortError", true, RewindScheduler.class.getClassLoader());
        } catch (ClassNotFoundException ignored) {
        }
        if (config.runDir != null) {
            Files.createDirectories(config.runDir);
            scheduleWriter = new ScheduleCodec.Writer(config.runDir.resolve("schedule.bin"), config.seed);
            String recordEvents = System.getProperty("rewind.recordEvents", "always").trim();
            if ("never".equalsIgnoreCase(recordEvents)) {
                eventLog = null;
            } else if ("onFailure".equalsIgnoreCase(recordEvents) || "on_failure".equalsIgnoreCase(recordEvents)) {
                eventLog = new EventLog(config.runDir.resolve("events.jsonl"), true);
            } else {
                eventLog = new EventLog(config.runDir.resolve("events.jsonl"), false);
            }
        }

        if (config.mode == Mode.REPLAY || config.mode == Mode.FORK) {
            if (config.parentSchedulePath == null) {
                throw new IOException("parentSchedulePath is required for replay/fork");
            }
            parentSchedule = ScheduleCodec.read(config.parentSchedulePath);
        }

        long initialSeed = ((config.mode == Mode.FORK || config.mode == Mode.REPLAY) && parentSchedule != null)
                ? parentSchedule.seed
                : config.seed;
        schedRng = new SplitMix64(initialSeed ^ SplitMix64.SCHED_XOR);
        strategyRng = new SplitMix64(initialSeed ^ 0x524557494E445354L);
        userRng = new SplitMix64(initialSeed ^ SplitMix64.USER_XOR);
        clockRng = new SplitMix64(initialSeed ^ 0x524557494E44434CL);
        wallChaosRng = new SplitMix64(initialSeed ^ 0x524557494E445743L);
        fsRng = new SplitMix64(initialSeed ^ 0x524557494E444653L);
        gcRng = new SplitMix64(initialSeed ^ 0x524557494E444743L);
        entropyRng = new SplitMix64(initialSeed ^ 0x524557494E44454EL);
        spuriousWakeupRng = new SplitMix64(initialSeed ^ 0x524557494E445357L);
        staleReadRng = new SplitMix64(initialSeed ^ 0x524557494E445352L);
        timeoutChaosRng = new SplitMix64(initialSeed ^ 0x524557494E44544FL);
        interruptChaosRng = new SplitMix64(initialSeed ^ 0x524557494E44494EL);

        Thread mainThread = Thread.currentThread();
        ThreadState t0 = new ThreadState(nextThreadId++, mainThread, schedLock.newCondition());
        t0.started = true;
        t0.hbClock.put(t0.id, 1L);
        t0.pctBand = 0L;
        t0.pctSubprio = schedRng.nextU64();
        threadMap.put(mainThread, t0);
        threadsById.put(t0.id, t0);
        activeTid = t0.id;
        activeJavaThread = mainThread;
        activeThreadState = t0;
        lastStepWallNs = System.nanoTime();

        emitEventLocked(0L, t0.tid, EventKind.RUN_START, "session.start", "", "",
                "seed=" + initialSeed);

        Set<String> faults = new LinkedHashSet<>();
        if (config.faultInject != null) {
            for (String f : config.faultInject) {
                if (f != null && !f.isBlank()) {
                    faults.add(f.trim().toLowerCase(java.util.Locale.ROOT));
                }
            }
        }
        boolean hasAll = faults.contains("all");
        this.faultNetLatency = hasAll || faults.contains("net-latency");
        this.faultNetError = hasAll || faults.contains("net-error");
        this.faultTcpPartialRead = hasAll || faults.contains("tcp_partial_read") || faults.contains("tcp-partial-read");
        this.faultProcLatency = hasAll || faults.contains("proc-latency")
                || faults.contains("subprocess_slow") || faults.contains("subprocess-slow");
        this.faultProcError = hasAll || faults.contains("proc-error")
                || faults.contains("subprocess_fail") || faults.contains("subprocess-fail");
        this.externalIoActive = config.detectExternalIo || config.failOnExternalIo || !faults.isEmpty();
        this.hermeticFsActive = config.hermeticFs || config.failOnUnhermeticFs;
        if (this.hermeticFsActive) {
            initHermeticAllowedRoots();
        }
        if (config.checkStateLeak) {
            this.sessionStartSnapshot = StateSnapshot.capture(this);
        }
        externalBoundaryActive = this.externalIoActive;
        subprocessBoundaryActive = this.externalIoActive || config.detectSubprocess;
        hermeticFsBoundaryActive = this.hermeticFsActive;
        listdirShuffleBoundaryActive = config.listdirShuffle;
        checkResourceLeaksBoundaryActive = config.checkResourceLeaks;
        seedEntropyBoundaryActive = config.seedEntropy;
        detectRacesBoundaryActive = config.detectRaces;
        staleReadsBoundaryActive = config.staleReads;
        RewindHooks.STALE_READS_ACTIVE = config.staleReads;

        if (config.conflictSites != null) {
            for (String site : config.conflictSites) {
                if (site != null && !site.isBlank()) {
                    normalizedConflictSites.add(normalizeConflictKey(site.trim()));
                }
            }
        }

        currentInstance = this;
        active = true;

        if (config.unmanagedBlockMs > 0) {
            startWatchdog();
        }
    }

    private void startWatchdog() {
        watchdogThread = new Thread(this::watchdogLoop, "rewind-watchdog");
        watchdogThread.setDaemon(true);
        watchdogThread.start();
    }

    private static final String[] NATIVE_BLOCKING_TOKENS = {
            "sleep", "park", "wait", "socket", "read", "accept", "connect",
            "poll", "select", "epoll", "kqueue"
    };

    private static final long CLASSLOADING_GRACE_NS = 10_000_000_000L;
    private static final long MONITOR_HANDOFF_POLL_NS = 5_000_000L;

    private static volatile java.lang.reflect.Method getThreadMXBeanMethod;
    private static volatile java.lang.reflect.Method getThreadInfoMethod;
    private static volatile java.lang.reflect.Method getLockOwnerIdMethod;
    private static volatile boolean threadMxBeanInitAttempted = false;

    private static long getMonitorLockOwnerId(long javaThreadId) {
        try {
            if (!threadMxBeanInitAttempted) {
                threadMxBeanInitAttempted = true;
                Class<?> mfClass = Class.forName("java.lang.management.ManagementFactory");
                getThreadMXBeanMethod = mfClass.getMethod("getThreadMXBean");
                Class<?> tmxClass = Class.forName("java.lang.management.ThreadMXBean");
                getThreadInfoMethod = tmxClass.getMethod("getThreadInfo", long.class);
                Class<?> tiClass = Class.forName("java.lang.management.ThreadInfo");
                getLockOwnerIdMethod = tiClass.getMethod("getLockOwnerId");
            }
            if (getThreadMXBeanMethod == null || getThreadInfoMethod == null || getLockOwnerIdMethod == null) {
                return -1L;
            }
            Object mxBean = getThreadMXBeanMethod.invoke(null);
            if (mxBean == null) return -1L;
            Object info = getThreadInfoMethod.invoke(mxBean, javaThreadId);
            if (info == null) return -1L;
            Object ownerId = getLockOwnerIdMethod.invoke(info);
            return ownerId instanceof Long ? (Long) ownerId : -1L;
        } catch (Throwable ignored) {
            return -1L;
        }
    }

    static boolean isDirectThreadSleep(StackTraceElement[] stack) {
        if (stack == null || stack.length == 0) {
            return false;
        }
        int limit = Math.min(stack.length, 4);
        for (int i = 0; i < limit; i++) {
            StackTraceElement el = stack[i];
            if ("java.lang.Thread".equals(el.getClassName())
                    && el.getMethodName() != null
                    && el.getMethodName().startsWith("sleep")) {
                return true;
            }
        }
        return false;
    }

    static boolean isClassloadingOrStartupIo(StackTraceElement[] stack) {
        if (stack == null || stack.length == 0) {
            return false;
        }
        int limit = Math.min(stack.length, 10);
        for (int i = 0; i < limit; i++) {
            StackTraceElement el = stack[i];
            String cls = el.getClassName();
            String method = el.getMethodName();
            if (cls == null) continue;
            if ("java.lang.Thread".equals(cls) && method != null && method.startsWith("sleep")) {
                return false;
            }
            if (cls.endsWith(".Unsafe") && method != null && method.contains("park")) {
                return false;
            }
            if ("java.lang.Object".equals(cls) && method != null && method.startsWith("wait")) {
                return false;
            }
            if (cls.contains("Socket") || cls.contains("EPoll") || cls.contains("KQueue")) {
                return false;
            }
            if (cls.startsWith("java.lang.ClassLoader")
                    || cls.startsWith("java.util.jar.JarFile")
                    || cls.startsWith("java.util.zip.ZipFile")
                    || cls.startsWith("java.util.zip.Inflater")
                    || cls.startsWith("jdk.internal.loader.")
                    || ("java.io.RandomAccessFile".equals(cls) && "readBytes".equals(method))) {
                return true;
            }
        }
        return false;
    }

    private boolean tryHandTurnToMonitorOwner(ThreadState activeSt, Thread blockedTarget) {
        long ownerJavaTid = getMonitorLockOwnerId(blockedTarget.getId());
        if (ownerJavaTid <= 0L) {
            return false;
        }
        schedLock.lock();
        try {
            if (!active || finished || aborted || activeJavaThread != blockedTarget || activeSt.waitingInScheduler) {
                return false;
            }
            ThreadState ownerSt = null;
            for (ThreadState cand : threadsById.values()) {
                if (!cand.exited && cand.javaThread.getId() == ownerJavaTid) {
                    ownerSt = cand;
                    break;
                }
            }
            if (ownerSt == null || ownerSt.id == activeTid || !ownerSt.waitingInScheduler) {
                return false;
            }
            if (ownerSt.status == ThreadStatus.BLOCKED && ownerSt.hasTimeout) {
                long deltaNs = Math.max(0L, ownerSt.wakeTimeNs - virtualTimeNs);
                try {
                    advanceVirtualClockLocked(deltaNs);
                } catch (RewindAbortError timeoutAbort) {
                    flushLogsQuietly();
                    return true;
                }
                if (deltaNs > 0L) {
                    emitEventLocked(step, "T" + activeTid, EventKind.CLOCK_JUMP, "advance", "",
                            "delta_ns=" + deltaNs, "vtime_ns=" + virtualTimeNs);
                }
            }
            if (ownerSt.status != ThreadStatus.RUNNABLE) {
                return false;
            }
            activeSt.yieldedByWatchdog = true;
            activeTid = ownerSt.id;
            activeJavaThread = ownerSt.javaThread;
            activeThreadState = ownerSt;
            lastStepWallNs = System.nanoTime();
            ownerSt.turnCond.signal();
            return true;
        } finally {
            schedLock.unlock();
        }
    }

    static boolean isKnownNativeBlocking(StackTraceElement[] stack) {
        if (stack == null || stack.length == 0) {
            return false;
        }
        StackTraceElement top = stack[0];
        String method = top.getMethodName() != null
                ? top.getMethodName().toLowerCase(java.util.Locale.ROOT)
                : "";
        String cls = top.getClassName() != null
                ? top.getClassName().toLowerCase(java.util.Locale.ROOT)
                : "";
        if ("java.lang.thread".equals(cls) && method.startsWith("sleep")) {
            return true;
        }
        if (cls.endsWith(".unsafe") && method.contains("park")) {
            return true;
        }
        if ("java.lang.object".equals(cls) && method.startsWith("wait")) {
            return true;
        }
        if (top.isNativeMethod()) {
            for (String token : NATIVE_BLOCKING_TOKENS) {
                if (method.contains(token)) {
                    return true;
                }
            }
            if (cls.contains("socket") || cls.contains("epoll") || cls.contains("kqueue")) {
                return true;
            }
        }
        return false;
    }

    static boolean isNonPureJavaTopFrame(StackTraceElement[] stack) {
        return stack != null && stack.length > 0 && stack[0].isNativeMethod();
    }

    static boolean isLikelyCpuBoundClassloading(Thread.State state, StackTraceElement[] stack) {
        if (state != Thread.State.RUNNABLE || stack == null || stack.length == 0) {
            return false;
        }
        return !isKnownNativeBlocking(stack);
    }

    private void watchdogLoop() {
        long thresholdNs = config.unmanagedBlockMs * 1_000_000L;
        long blockedCheckNs = Math.min(thresholdNs, MONITOR_HANDOFF_POLL_NS);
        StackTraceElement[] prevRunnableStack = null;
        long prevSeenStep = -1L;
        Thread prevTarget = null;
        while (active && !finished && !aborted) {
            try {
                Thread.sleep(5L);
            } catch (InterruptedException e) {
                return;
            }
            if (!active || finished || aborted) {
                return;
            }
            ThreadState activeSt = activeThreadState;
            if (activeSt == null || activeSt.waitingInScheduler) {
                prevRunnableStack = null;
                continue;
            }
            Thread target = activeJavaThread;
            if (target == null) {
                prevRunnableStack = null;
                continue;
            }
            long currentStep = step;
            if (currentStep != prevSeenStep || target != prevTarget) {
                prevRunnableStack = null;
                prevSeenStep = currentStep;
                prevTarget = target;
            }
            long now = System.nanoTime();
            long elapsed = now - lastStepWallNs;
            Thread.State state = target.getState();
            if (state == Thread.State.BLOCKED && elapsed > blockedCheckNs) {
                if (tryHandTurnToMonitorOwner(activeSt, target)) {
                    prevRunnableStack = null;
                    continue;
                }
            }
            if (state == Thread.State.RUNNABLE) {
                if (elapsed < 50_000_000L) {
                    continue;
                }
                StackTraceElement[] stack = target.getStackTrace();
                if (!active || finished || aborted || activeJavaThread != target || activeSt.waitingInScheduler) {
                    continue;
                }
                if (currentStep != step) {
                    prevRunnableStack = null;
                    continue;
                }
                boolean knownNativeBlocking = isKnownNativeBlocking(stack);
                boolean stuckNonJava = currentStep > 0
                        && isNonPureJavaTopFrame(stack)
                        && prevRunnableStack != null
                        && Arrays.equals(prevRunnableStack, stack);
                if (!knownNativeBlocking && !stuckNonJava) {
                    prevRunnableStack = stack;
                    lastStepWallNs = System.nanoTime();
                    continue;
                }
                prevRunnableStack = stack;
                if (elapsed > thresholdNs) {
                    long graceThresholdNs = Math.max(thresholdNs, CLASSLOADING_GRACE_NS);
                    if (elapsed < graceThresholdNs
                            && ((currentStep == 0 && !isDirectThreadSleep(stack)) || isClassloadingOrStartupIo(stack))) {
                        continue;
                    }
                    handleUnmanagedBlocking(target, stack);
                    return;
                }
            } else if (state == Thread.State.WAITING
                    || state == Thread.State.TIMED_WAITING
                    || state == Thread.State.BLOCKED) {
                prevRunnableStack = null;
                if (elapsed > thresholdNs) {
                    StackTraceElement[] stack = target.getStackTrace();
                    if (!active || finished || aborted || activeJavaThread != target || activeSt.waitingInScheduler) {
                        continue;
                    }
                    if (state == Thread.State.BLOCKED && tryHandTurnToMonitorOwner(activeSt, target)) {
                        continue;
                    }
                    long graceThresholdNs = Math.max(thresholdNs, CLASSLOADING_GRACE_NS);
                    if (elapsed < graceThresholdNs
                            && ((currentStep == 0 && !isDirectThreadSleep(stack)) || isClassloadingOrStartupIo(stack))) {
                        continue;
                    }
                    handleUnmanagedBlocking(target, stack);
                    return;
                }
            } else {
                prevRunnableStack = null;
                lastStepWallNs = now;
            }
        }
    }

    private void handleUnmanagedBlocking(Thread blockedThread, StackTraceElement[] capturedStack) {
        StackTraceElement[] stack = (capturedStack != null && capturedStack.length > 0)
                ? capturedStack
                : blockedThread.getStackTrace();
        String loc = "";
        String fn = "";
        for (StackTraceElement el : stack) {
            String cls = el.getClassName();
            if (!cls.startsWith("dev.rewind.rt.")) {
                loc = cls.replace('.', '/') + ":" + el.getLineNumber();
                fn = cls + "." + el.getMethodName();
                break;
            }
        }

        FailureInfo info = new FailureInfo();
        info.kind = "unmanaged_blocking";
        info.message = "unmanaged blocking exceeded limit " + config.unmanagedBlockMs + "ms at " + fn;
        info.step = step;
        info.locFile = loc.contains(":") ? loc.substring(0, loc.indexOf(':')) : loc;
        int rawLine = stack.length > 0 ? stack[0].getLineNumber() : 0;
        info.locLine = rawLine > 0 ? rawLine : 0;
        info.locFunction = fn;

        schedLock.lock();
        try {
            if (finished || aborted) {
                return;
            }
            ThreadState st = threadMap.get(blockedThread);
            String tid = st != null ? st.tid : "T" + activeTid;
            info.thread = tid;
            emitEventLocked(step, tid, EventKind.UNMANAGED, "blocking", loc, "", info.message);
            abortLocked("unmanaged_error", info);
            flushLogsQuietly();
            if (config.workerResultPath != null) {
                SessionResult partial = buildResultLocked(null);
                writeWorkerResultQuietly(config.workerResultPath, partial);
            }
        } finally {
            schedLock.unlock();
        }

        blockedThread.interrupt();

        if (config.haltOnUnwindTimeout) {
            try {
                sessionEndedLatch.await(250L, java.util.concurrent.TimeUnit.MILLISECONDS);
            } catch (InterruptedException ignored) {
            }
            if (!sessionEnded) {
                if (schedLock.tryLock()) {
                    try {
                        flushLogsQuietly();
                        if (config.workerResultPath != null) {
                            SessionResult partial = buildResultLocked(null);
                            writeWorkerResultQuietly(config.workerResultPath, partial);
                        }
                        closeLogsQuietly();
                    } finally {
                        schedLock.unlock();
                    }
                }
                Runtime.getRuntime().halt(1);
            }
        }
    }

    private ThreadState requireManagedThreadLocked() {
        Thread curr = Thread.currentThread();
        ThreadState st = threadMap.get(curr);
        if (st == null) {
            String name = curr.getName();
            if (isJvmInternalThread(name)
                    || (curr instanceof RewindThread && ((RewindThread) curr).isInternalJvmBypass())) {
                return null;
            }
            FailureInfo info = new FailureInfo();
            info.kind = "unmanaged_thread";
            info.message = "unmanaged thread entered instrumented code: " + name;
            info.step = step;
            info.thread = name;
            emitEventLocked(step, name, EventKind.UNMANAGED, "thread", "", "", info.message);
            abortLocked("unmanaged_error", info);
            throw new RewindAbortError("unmanaged_thread", info.message);
        }
        if (st.yieldedByWatchdog && !aborted && !finished) {
            st.yieldedByWatchdog = false;
            waitForTurnLocked(st);
        }
        return st;
    }

    public boolean isAborted() {
        return aborted;
    }

    public boolean isManagedCurrentThread() {
        schedLock.lock();
        try {
            return threadMap.containsKey(Thread.currentThread());
        } finally {
            schedLock.unlock();
        }
    }

    public RewindExecutor getOrCreateCommonPool() {
        schedLock.lock();
        try {
            if (commonPool == null) {
                commonPool = new RewindExecutor(Math.max(1, getVirtualCpus() - 1), null);
                commonPool.markInternalPool();
            }
            return commonPool;
        } finally {
            schedLock.unlock();
        }
    }

    public RewindExecutor getOrCreateDelayPool() {
        schedLock.lock();
        try {
            if (delayPool == null) {
                delayPool = new RewindExecutor(4, null);
                delayPool.markInternalPool();
            }
            return delayPool;
        } finally {
            schedLock.unlock();
        }
    }

    public void checkStep(String loc, String op) {
        if (!active) return;
        if (liveThreadCount <= 1) {
            if (config.gcChaos) {
                maybeTriggerGcChaos(loc);
            }
            return;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return;
            checkAbortedLocked();
            yieldPointLocked(me, EventKind.STEP, op, loc, "", "", ScheduleCodec.KIND_YIELD);
        } finally {
            schedLock.unlock();
        }
        if (config.gcChaos) {
            maybeTriggerGcChaos(loc);
        }
    }

    public boolean isGcChaosEnabled() {
        return active && config.gcChaos;
    }

    public void maybeTriggerGcChaos(String loc) {
        if (!active || !config.gcChaos || Boolean.TRUE.equals(IN_GC_CHAOS.get())) {
            return;
        }
        boolean shouldGc = false;
        schedLock.lock();
        try {
            if (!active || !config.gcChaos || finished || aborted) {
                return;
            }
            if (gcChaosCount < MAX_GC_TRIGGERS && gcRng.nextIntBound(32) == 0) {
                gcChaosCount++;
                shouldGc = true;
                ThreadState me = threadMap.get(Thread.currentThread());
                String tid = me != null ? me.tid : "T" + activeTid;
                emitEventLocked(step, tid, EventKind.STEP, "gc.collect",
                        loc != null ? loc : "", "gc", "count=" + gcChaosCount);
            }
        } finally {
            schedLock.unlock();
        }
        if (shouldGc) {
            IN_GC_CHAOS.set(Boolean.TRUE);
            try {
                System.gc();
                lastStepWallNs = System.nanoTime();
            } finally {
                IN_GC_CHAOS.remove();
            }
        }
    }

    public boolean isDetectRacesEnabled() {
        return active && config.detectRaces;
    }

    public boolean isStaleReadsEnabled() {
        return active && config.staleReads;
    }

    public boolean isTimeoutChaosEnabled() {
        return active && config.timeoutChaos;
    }

    public boolean hasSpawnedMultipleThreads() {
        return nextThreadId > 1;
    }

    private static void mergeHbClock(Map<Integer, Long> dst, Map<Integer, Long> src) {
        if (src == null || src.isEmpty()) {
            return;
        }
        for (Map.Entry<Integer, Long> e : src.entrySet()) {
            dst.merge(e.getKey(), e.getValue(), Math::max);
        }
    }

    private static void bumpHbClock(ThreadState me) {
        me.hbClock.put(me.id, me.hbClock.getOrDefault(me.id, 1L) + 1L);
    }

    public static boolean shouldInjectTimeoutChaosIfActive(String res, String loc) {
        RewindScheduler sched = currentInstance;
        if (!active || sched == null || !sched.config.timeoutChaos) {
            return false;
        }
        return sched.shouldInjectTimeoutChaos("", res, loc);
    }

    public boolean shouldInjectTimeoutChaos(String opDetail, String res, String loc) {
        if (!active || !config.timeoutChaos) {
            return false;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) {
                return false;
            }
            checkAbortedLocked();
            return shouldInjectTimeoutChaosLocked(me, opDetail, res, loc);
        } finally {
            schedLock.unlock();
        }
    }

    private boolean shouldInjectTimeoutChaosLocked(ThreadState me, String res, String loc) {
        return shouldInjectTimeoutChaosLocked(me, "", res, loc);
    }

    private boolean shouldInjectTimeoutChaosLocked(ThreadState me, String opDetail, String res, String loc) {
        if (!config.timeoutChaos || me == null || me.clinitDepth > 0) {
            return false;
        }
        if (timeoutChaosRng.nextIntBound(100) < 35) {
            yieldPointLocked(
                    me,
                    EventKind.STEP,
                    "chaos.timeout",
                    loc != null ? loc : "",
                    res != null ? res : "",
                    opDetail != null ? opDetail : "",
                    ScheduleCodec.KIND_YIELD
            );
            return true;
        }
        return false;
    }

    private boolean shouldInjectInterruptChaosLocked(ThreadState me, String res, String loc) {
        if (!config.interruptChaos || me == null || me.clinitDepth > 0) {
            return false;
        }
        if (interruptChaosRng.nextIntBound(100) < 25) {
            yieldPointLocked(
                    me,
                    EventKind.STEP,
                    "chaos.interrupt",
                    loc != null ? loc : "",
                    res != null ? res : "",
                    "",
                    ScheduleCodec.KIND_YIELD
            );
            return true;
        }
        return false;
    }

    public void onFieldAccess(String owner, String name, boolean isWrite, String loc) {
        onFieldAccess(owner, owner, name, isWrite, false, loc);
    }

    public void onFieldAccess(Object target, String owner, String name, boolean isWrite, boolean isVolatile, String loc) {
        if (!active || (liveThreadCount <= 1 && !((config.detectRaces || config.staleReads) && nextThreadId > 1))) {
            return;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0) return;
            checkAbortedLocked();
            if (isVolatile && (config.detectRaces || config.staleReads) && nextThreadId > 1 && target != null) {
                recordVolatileHbLocked(me, target, owner, name, isWrite);
            }
            if (config.detectRaces && nextThreadId > 1 && target != null && !isVolatile) {
                recordFieldAccessLocked(me, target, owner, name, isWrite, loc);
            }
            if (liveThreadCount > 1) {
                yieldPointLocked(
                        me,
                        isWrite ? EventKind.MEM_WRITE : EventKind.MEM_READ,
                        isWrite ? "putfield" : "getfield",
                        loc,
                        owner + "." + name,
                        "",
                        ScheduleCodec.KIND_YIELD
                );
            }
        } finally {
            schedLock.unlock();
        }
    }

    @SuppressWarnings("unchecked")
    private void expungeStaleVolatileHbLocked() {
        FieldKey ref;
        while ((ref = (FieldKey) volatileHbQueue.poll()) != null) {
            volatileHb.remove(ref);
        }
    }

    private void recordVolatileHbLocked(
            ThreadState me,
            Object target,
            String owner,
            String name,
            boolean isWrite
    ) {
        expungeStaleVolatileHbLocked();
        String fieldId = (owner != null ? owner : "") + "#" + (name != null ? name : "");
        FieldKey lookup = new FieldKey(target, fieldId, null);
        if (isWrite) {
            Map<Integer, Long> snapshot = new HashMap<>(me.hbClock);
            if (volatileHb.containsKey(lookup)) {
                volatileHb.put(lookup, snapshot);
            } else {
                volatileHb.put(new FieldKey(target, fieldId, volatileHbQueue), snapshot);
            }
            bumpHbClock(me);
        } else {
            Map<Integer, Long> writeClock = volatileHb.get(lookup);
            if (writeClock != null) {
                mergeHbClock(me.hbClock, writeClock);
            }
        }
    }

    @SuppressWarnings("unchecked")
    private void expungeStaleFieldWritesLocked() {
        FieldKey ref;
        while ((ref = (FieldKey) staleFieldQueue.poll()) != null) {
            staleFieldWrites.remove(ref);
        }
    }

    public void recordNonVolatileWrite(
            Object target,
            String owner,
            String name,
            Object oldVal,
            Object newVal,
            String loc
    ) {
        if (!active || !config.staleReads || nextThreadId <= 1 || target == null) {
            return;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0) return;
            checkAbortedLocked();
            expungeStaleFieldWritesLocked();
            String safeOwner = owner != null ? owner : "";
            String safeName = name != null ? name : "";
            String fieldId = safeOwner + "#" + safeName;
            FieldKey lookup = new FieldKey(target, fieldId, null);
            ArrayDeque<WriteRecord> history = staleFieldWrites.get(lookup);
            if (history == null) {
                history = new ArrayDeque<>(MAX_WRITE_HISTORY);
                staleFieldWrites.put(new FieldKey(target, fieldId, staleFieldQueue), history);
            }
            while (history.size() >= MAX_WRITE_HISTORY) {
                history.pollFirst();
            }
            long epoch = me.hbClock.getOrDefault(me.id, 1L);
            history.addLast(new WriteRecord(me.id, epoch, oldVal, newVal));
        } finally {
            schedLock.unlock();
        }
    }

    private static String formatDeterministicValue(Object v) {
        if (v == null) {
            return "null";
        }
        if (v instanceof Number || v instanceof Boolean || v instanceof Character) {
            return String.valueOf(v);
        }
        if (v instanceof String) {
            String s = (String) v;
            return s.length() <= 32 ? ("\"" + s + "\"") : ("\"" + s.substring(0, 32) + "...\"");
        }
        return v.getClass().getName();
    }

    public Object maybeStaleRead(
            Object target,
            String owner,
            String name,
            Object actualVal,
            String loc
    ) {
        if (!active || !config.staleReads || nextThreadId <= 1 || target == null) {
            return actualVal;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0) return actualVal;
            checkAbortedLocked();
            expungeStaleFieldWritesLocked();
            String safeOwner = owner != null ? owner : "";
            String safeName = name != null ? name : "";
            String fieldId = safeOwner + "#" + safeName;
            ArrayDeque<WriteRecord> history = staleFieldWrites.get(new FieldKey(target, fieldId, null));
            if (history == null || history.isEmpty()) {
                return actualVal;
            }
            List<WriteRecord> eligible = null;
            for (WriteRecord w : history) {
                if (w.writerTid != me.id
                        && me.hbClock.getOrDefault(w.writerTid, 0L) < w.writerEpoch
                        && !Objects.equals(w.previousValue, actualVal)) {
                    if (eligible == null) {
                        eligible = new ArrayList<>(history.size());
                    }
                    eligible.add(w);
                }
            }
            if (eligible != null && !eligible.isEmpty() && staleReadRng.nextIntBound(100) < 50) {
                WriteRecord chosen = eligible.get(staleReadRng.nextIntBound(eligible.size()));
                String safeLoc = loc != null ? loc : "";
                String res = safeOwner.replace('/', '.') + "#" + safeName;
                String detail = "stale=" + formatDeterministicValue(chosen.previousValue)
                        + " actual=" + formatDeterministicValue(actualVal)
                        + " writer=T" + chosen.writerTid;
                emitEventLocked(step, me.tid, EventKind.STEP, "chaos.stale_read", safeLoc, res, detail);
                return chosen.previousValue;
            }
            return actualVal;
        } finally {
            schedLock.unlock();
        }
    }

    @SuppressWarnings("unchecked")
    private void expungeStaleRaceFieldsLocked() {
        FieldKey ref;
        while ((ref = (FieldKey) raceFieldQueue.poll()) != null) {
            raceFieldAccesses.remove(ref);
        }
    }

    private void recordFieldAccessLocked(
            ThreadState me,
            Object target,
            String owner,
            String name,
            boolean isWrite,
            String loc
    ) {
        expungeStaleRaceFieldsLocked();
        String safeOwner = owner != null ? owner : "";
        String safeName = name != null ? name : "";
        String fieldId = safeOwner + "#" + safeName;
        String res = safeOwner.replace('/', '.') + "#" + safeName;
        FieldKey lookup = new FieldKey(target, fieldId, null);
        FieldAccessEntry entry = raceFieldAccesses.get(lookup);
        if (entry == null) {
            entry = new FieldAccessEntry();
            raceFieldAccesses.put(new FieldKey(target, fieldId, raceFieldQueue), entry);
        }

        long myEpoch = me.hbClock.getOrDefault(me.id, 1L);
        Set<String> locksNow = me.heldResources.isEmpty()
                ? Collections.emptySet()
                : new LinkedHashSet<>(me.heldResources);

        boolean anyPriorConcurrent = false;
        boolean anyConcurrentWrite = isWrite;
        int conflictTid = -1;
        String conflictOp = null;
        String conflictLoc = null;
        int fallbackConcurrentTid = -1;
        String fallbackConcurrentOp = null;
        String fallbackConcurrentLoc = null;

        for (Map.Entry<Integer, ThreadFieldAccess> e : entry.byThread.entrySet()) {
            int otherTid = e.getKey();
            if (otherTid == me.id) {
                continue;
            }
            long knownHb = me.hbClock.getOrDefault(otherTid, 0L);
            ThreadFieldAccess other = e.getValue();
            boolean writeConcurrent = other.writeEpoch > knownHb;
            boolean readConcurrent = other.readEpoch > knownHb;
            if (!writeConcurrent && !readConcurrent) {
                continue;
            }
            anyPriorConcurrent = true;
            if (writeConcurrent) {
                anyConcurrentWrite = true;
            }
            if (fallbackConcurrentTid < 0) {
                fallbackConcurrentTid = otherTid;
                fallbackConcurrentOp = writeConcurrent ? "WRITE" : "READ";
                fallbackConcurrentLoc = writeConcurrent ? other.writeLoc : other.readLoc;
            }
            if (conflictTid < 0) {
                if (writeConcurrent && Collections.disjoint(locksNow, other.writeLocks)) {
                    conflictTid = otherTid;
                    conflictOp = "WRITE";
                    conflictLoc = other.writeLoc;
                } else if (isWrite && readConcurrent && Collections.disjoint(locksNow, other.readLocks)) {
                    conflictTid = otherTid;
                    conflictOp = "READ";
                    conflictLoc = other.readLoc;
                }
            }
        }

        if (!anyPriorConcurrent) {
            entry.concurrentLockset = new LinkedHashSet<>(locksNow);
            entry.concurrentHasWrite = isWrite;
        } else {
            if (entry.concurrentLockset == null) {
                entry.concurrentLockset = new LinkedHashSet<>(locksNow);
            } else {
                entry.concurrentLockset.retainAll(locksNow);
            }
            entry.concurrentHasWrite = entry.concurrentHasWrite || anyConcurrentWrite;
            if (conflictTid < 0 && entry.concurrentLockset.isEmpty() && entry.concurrentHasWrite && fallbackConcurrentTid >= 0) {
                conflictTid = fallbackConcurrentTid;
                conflictOp = fallbackConcurrentOp;
                conflictLoc = fallbackConcurrentLoc;
            }
        }

        if (conflictTid >= 0 && reportedRaceSites.add(res)) {
            String myOp = isWrite ? "WRITE" : "READ";
            String safeLoc = loc != null ? loc : "";
            String detail = me.tid + " " + myOp + "@" + safeLoc
                    + " vs T" + conflictTid + " " + conflictOp + "@" + conflictLoc;
            emitEventLocked(step, me.tid, EventKind.STEP, "diag.data_race", safeLoc, res, detail);
        }

        ThreadFieldAccess mine = entry.byThread.computeIfAbsent(me.id, k -> new ThreadFieldAccess());
        if (isWrite) {
            mine.writeEpoch = myEpoch;
            mine.writeLocks = locksNow;
            mine.writeLoc = loc != null ? loc : "";
        } else {
            mine.readEpoch = myEpoch;
            mine.readLocks = locksNow;
            mine.readLoc = loc != null ? loc : "";
        }
    }

    public void onAtomicAccess(String owner, String methodName, String loc) {
        if (!active) return;
        boolean isWrite = !("get".equals(methodName)
                || "getAcquire".equals(methodName)
                || "getOpaque".equals(methodName)
                || "getPlain".equals(methodName));
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0) return;
            checkAbortedLocked();
            yieldPointLocked(
                    me,
                    isWrite ? EventKind.MEM_WRITE : EventKind.MEM_READ,
                    "atomic." + methodName,
                    loc,
                    owner,
                    "",
                    ScheduleCodec.KIND_YIELD
            );
        } finally {
            schedLock.unlock();
        }
    }

    public void onAtomicAfter(Object target, String methodName, boolean succeeded) {
        if (!active || !config.staleReads || target == null || methodName == null) {
            return;
        }
        if ("getPlain".equals(methodName) || "setPlain".equals(methodName)
                || "getOpaque".equals(methodName) || "setOpaque".equals(methodName)) {
            return;
        }
        boolean isPureRead = "get".equals(methodName) || "getAcquire".equals(methodName);
        boolean isPureWrite = "set".equals(methodName) || "lazySet".equals(methodName) || "setRelease".equals(methodName);
        boolean isConditionalCas = "compareAndSet".equals(methodName) || methodName.startsWith("weakCompareAndSet");
        boolean doRead = isPureRead || !isPureWrite;
        boolean doWrite = isPureWrite || (!isPureRead && (!isConditionalCas || succeeded));
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0) return;
            if (doRead) {
                Map<Integer, Long> prev = atomicHb.get(target);
                if (prev != null) {
                    mergeHbClock(me.hbClock, prev);
                }
            }
            if (doWrite) {
                atomicHb.put(target, new HashMap<>(me.hbClock));
                bumpHbClock(me);
            }
        } finally {
            schedLock.unlock();
        }
    }

    private void reacquireMonitorLocked(VirtualMonitor mon, ThreadState me, int savedRec, String loc) {
        while (mon.owner != null && mon.owner != me) {
            me.status = ThreadStatus.BLOCKED;
            me.waitingForResource = mon.id;
            mon.entryWaiters.add(me);
            yieldPointLocked(me, EventKind.SYNC_BLOCK, "monitor.reacquire", loc, mon.id, "", ScheduleCodec.KIND_YIELD);
            mon.entryWaiters.remove(me);
            me.waitingForResource = null;
        }
        mon.owner = me;
        mon.recursion = savedRec;
        me.heldResources.add(mon.id);
        onLockAcquiredForCycleLocked(me, mon.id, true, loc);
        if (mon.releaseHb != null) {
            mergeHbClock(me.hbClock, mon.releaseHb);
        }
        emitEventLocked(step, me.tid, EventKind.SYNC_ACQUIRE, "object.wait.resume", loc, mon.id, "");
    }

    public void monitorEnter(Object obj, String loc) {
        if (obj == null) {
            throw new NullPointerException("Cannot enter synchronized block on null");
        }
        if (!active) return;
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return;
            checkAbortedLocked();
            VirtualMonitor mon = monitors.computeIfAbsent(obj, k -> new VirtualMonitor("mon:" + (nextMonitorId++)));
            if (mon.owner == me) {
                mon.recursion++;
                return;
            }
            yieldPointLocked(me, EventKind.SYNC_TRY, "monitor.try", loc, mon.id, "", ScheduleCodec.KIND_YIELD);
            while (mon.owner != null && mon.owner != me) {
                me.status = ThreadStatus.BLOCKED;
                me.waitingForResource = mon.id;
                mon.entryWaiters.add(me);
                yieldPointLocked(me, EventKind.SYNC_BLOCK, "monitor.block", loc, mon.id, "", ScheduleCodec.KIND_YIELD);
                mon.entryWaiters.remove(me);
                me.waitingForResource = null;
            }
            mon.owner = me;
            mon.recursion = 1;
            me.heldResources.add(mon.id);
            onLockAcquiredForCycleLocked(me, mon.id, true, loc);
            if (mon.releaseHb != null) {
                mergeHbClock(me.hbClock, mon.releaseHb);
            }
            emitEventLocked(step, me.tid, EventKind.SYNC_ACQUIRE, "monitor.enter", loc, mon.id, "");
        } finally {
            schedLock.unlock();
        }
    }

    public void monitorExit(Object obj, String loc) {
        if (obj == null) {
            throw new NullPointerException("Cannot exit synchronized block on null");
        }
        if (!active) return;
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return;
            VirtualMonitor mon = monitors.get(obj);
            if (mon == null || mon.owner != me) {
                if (aborted) {
                    return;
                }
                if (RewindHooks.releaseFallbackMonitorIfHeld(obj)) {
                    return;
                }
                throw new IllegalMonitorStateException("Current thread is not owner of monitor");
            }
            mon.recursion--;
            boolean released = false;
            if (mon.recursion == 0) {
                mon.owner = null;
                me.heldResources.remove(mon.id);
                onLockReleasedForCycleLocked(me, mon.id);
                mon.releaseHb = new HashMap<>(me.hbClock);
                bumpHbClock(me);
                emitEventLocked(step, me.tid, EventKind.SYNC_RELEASE, "monitor.exit", loc, mon.id, "");
                released = true;
                List<ThreadState> woken = wakeAllMonitorEntryWaitersLocked(mon);
                if (!woken.isEmpty()) {
                    recordWakeupTargetsLocked(woken);
                    pendingWakeupHandoff = true;
                }
            }
            if (!aborted) {
                yieldPointLocked(me, EventKind.STEP, "monitor.yield", loc, mon.id, "", ScheduleCodec.KIND_YIELD, released);
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void objectWait(Object obj, long timeoutMs, int nanos, String loc) throws InterruptedException {
        if (obj == null) {
            throw new NullPointerException();
        }
        if (timeoutMs < 0 || nanos < 0 || nanos > 999999) {
            throw new IllegalArgumentException("Invalid wait timeout");
        }
        if (!active) {
            RewindHooks.objectWait(obj, timeoutMs, nanos, "", 0);
            return;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return;
            checkAbortedLocked();
            VirtualMonitor mon = monitors.get(obj);
            if (mon == null || mon.owner != me) {
                throw new IllegalMonitorStateException("Current thread is not owner of monitor");
            }
            if (Thread.interrupted()) {
                throw new InterruptedException();
            }

            int savedRec = mon.recursion;
            mon.recursion = 0;
            mon.owner = null;
            me.heldResources.remove(mon.id);
            onLockReleasedForCycleLocked(me, mon.id);
            mon.releaseHb = new HashMap<>(me.hbClock);
            bumpHbClock(me);
            List<ThreadState> woken = wakeAllMonitorEntryWaitersLocked(mon);
            if (!woken.isEmpty()) {
                recordWakeupTargetsLocked(woken);
            }

            if (config.spuriousWakeups && me.consecutiveSpuriousWakeups < 2
                    && spuriousWakeupRng.nextIntBound(100) < 40) {
                me.consecutiveSpuriousWakeups++;
                yieldPointLocked(me, EventKind.STEP, "chaos.spurious_wakeup", loc, mon.id, "", ScheduleCodec.KIND_YIELD);
                reacquireMonitorLocked(mon, me, savedRec, loc);
                return;
            }
            me.consecutiveSpuriousWakeups = 0;

            if ((timeoutMs > 0 || nanos > 0) && shouldInjectTimeoutChaosLocked(me, mon.id, loc)) {
                reacquireMonitorLocked(mon, me, savedRec, loc);
                return;
            }

            if (shouldInjectInterruptChaosLocked(me, mon.id, loc)) {
                reacquireMonitorLocked(mon, me, savedRec, loc);
                throw new InterruptedException();
            }

            me.status = ThreadStatus.BLOCKED;
            me.waitingForResource = mon.id + ".wait";
            if (timeoutMs > 0 || nanos > 0) {
                long timeoutNs = satAdd(satMul(timeoutMs, 1_000_000L), nanos);
                me.hasTimeout = true;
                me.wakeTimeNs = computeTinyPollWakeTimeLocked(me, timeoutNs, Long.MAX_VALUE);
            } else {
                me.tinyPollCount = 0;
                me.hasTimeout = false;
            }
            mon.condWaiters.add(me);
            boolean interrupted = false;
            try {
                yieldPointLocked(me, EventKind.SYNC_BLOCK, "object.wait", loc, mon.id, "", ScheduleCodec.KIND_YIELD);
                interrupted = Thread.interrupted();
            } finally {
                mon.condWaiters.remove(me);
                me.hasTimeout = false;
                me.waitingForResource = null;
            }

            reacquireMonitorLocked(mon, me, savedRec, loc);
            if (interrupted) {
                throw new InterruptedException();
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void objectNotify(Object obj, boolean all, String loc) {
        if (obj == null) {
            throw new NullPointerException();
        }
        if (!active) {
            if (all) RewindHooks.objectNotifyAll(obj, "", 0); else RewindHooks.objectNotify(obj, "", 0);
            return;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return;
            checkAbortedLocked();
            VirtualMonitor mon = monitors.get(obj);
            if (mon == null || mon.owner != me) {
                throw new IllegalMonitorStateException("Current thread is not owner of monitor");
            }
            if (all) {
                List<ThreadState> woken = new ArrayList<>(mon.condWaiters.size());
                for (ThreadState w : new ArrayList<>(mon.condWaiters)) {
                    w.status = ThreadStatus.RUNNABLE;
                    w.hasTimeout = false;
                    w.waitingForResource = null;
                    w.tinyPollCount = 0;
                    if (!w.exited) {
                        woken.add(w);
                    }
                }
                mon.condWaiters.clear();
                if (!woken.isEmpty()) {
                    recordWakeupTargetsLocked(woken);
                    pendingWakeupHandoff = true;
                }
            } else if (!mon.condWaiters.isEmpty()) {
                int idx = mon.condWaiters.size() == 1 ? 0 : schedRng.nextIntBound(mon.condWaiters.size());
                ThreadState w = mon.condWaiters.remove(idx);
                w.status = ThreadStatus.RUNNABLE;
                w.hasTimeout = false;
                w.waitingForResource = null;
                w.tinyPollCount = 0;
                if (!w.exited) {
                    recordWakeupTargetLocked(w);
                    pendingWakeupHandoff = true;
                }
            }
            yieldPointLocked(me, EventKind.STEP, all ? "object.notifyAll" : "object.notify", loc, mon.id, "", ScheduleCodec.KIND_YIELD);
        } finally {
            schedLock.unlock();
        }
    }

    private List<ThreadState> wakeAllMonitorEntryWaitersLocked(VirtualMonitor mon) {
        List<ThreadState> woken = null;
        for (ThreadState w : mon.entryWaiters) {
            if (w.status != ThreadStatus.EXITED) {
                boolean wasBlocked = (w.status == ThreadStatus.BLOCKED);
                w.status = ThreadStatus.RUNNABLE;
                w.waitingForResource = null;
                if (wasBlocked) {
                    if (woken == null) woken = new ArrayList<>(4);
                    woken.add(w);
                }
            }
        }
        return woken != null ? woken : Collections.emptyList();
    }

    private static boolean canAcquireLockLocked(VirtualLock lock, ThreadState me) {
        if (lock.owner != null && lock.owner != me) {
            return false;
        }
        if (lock.owner == null && lock.fair && !lock.waiters.isEmpty() && lock.waiters.get(0) != me) {
            return false;
        }
        return true;
    }

    private static List<ThreadState> wakeLockWaitersLocked(VirtualLock lock) {
        List<ThreadState> woken = null;
        if (lock.fair) {
            for (ThreadState w : lock.waiters) {
                if (w.status != ThreadStatus.EXITED) {
                    boolean wasBlocked = (w.status == ThreadStatus.BLOCKED);
                    w.status = ThreadStatus.RUNNABLE;
                    w.hasTimeout = false;
                    w.waitingForResource = null;
                    if (wasBlocked) {
                        if (woken == null) woken = new ArrayList<>(1);
                        woken.add(w);
                    }
                    break;
                }
            }
        } else {
            for (ThreadState w : lock.waiters) {
                if (w.status != ThreadStatus.EXITED) {
                    boolean wasBlocked = (w.status == ThreadStatus.BLOCKED);
                    w.status = ThreadStatus.RUNNABLE;
                    w.hasTimeout = false;
                    w.waitingForResource = null;
                    if (wasBlocked) {
                        if (woken == null) woken = new ArrayList<>(4);
                        woken.add(w);
                    }
                }
            }
        }
        return woken != null ? woken : Collections.emptyList();
    }

    private VirtualLock getOrCreateVirtualLockLocked(Object lockObj, boolean fair) {
        boolean isInternal = lockObj instanceof RewindReentrantLock && ((RewindReentrantLock) lockObj).isInternal();
        return locks.computeIfAbsent(lockObj, k -> new VirtualLock("lock:" + (nextLockId++), fair, isInternal));
    }

    private void onLockAcquiredForCycleLocked(ThreadState me, String lockId, boolean blocking, String loc) {
        if (!config.detectLockCycles || lockId == null) {
            return;
        }
        if (!me.heldLockStack.contains(lockId)) {
            me.heldLockStack.add(lockId);
        }
        if (!blocking || me.heldLockStack.size() < 2) {
            return;
        }
        int acquiredIdx = me.heldLockStack.size() - 1;
        for (int i = 0; i < acquiredIdx; i++) {
            String u = me.heldLockStack.get(i);
            if (u.equals(lockId)) {
                continue;
            }
            Set<String> guards = new LinkedHashSet<>();
            for (int g = 0; g < i; g++) {
                guards.add(me.heldLockStack.get(g));
            }
            recordLockEdgeAndCheckCycleLocked(me, u, lockId, new LockEdgeObs(me.id, guards, loc), loc);
        }
    }

    private void onLockReleasedForCycleLocked(ThreadState me, String lockId) {
        if (!config.detectLockCycles || lockId == null) {
            return;
        }
        for (int i = me.heldLockStack.size() - 1; i >= 0; i--) {
            if (me.heldLockStack.get(i).equals(lockId)) {
                me.heldLockStack.remove(i);
                break;
            }
        }
    }

    private void recordLockEdgeAndCheckCycleLocked(
            ThreadState me,
            String u,
            String v,
            LockEdgeObs obs,
            String loc
    ) {
        Map<String, List<LockEdgeObs>> adj = lockOrderGraph.computeIfAbsent(u, k -> new LinkedHashMap<>());
        List<LockEdgeObs> list = adj.computeIfAbsent(v, k -> new ArrayList<>());
        boolean duplicate = false;
        for (LockEdgeObs existing : list) {
            if (existing.tid == obs.tid && existing.guards.equals(obs.guards) && existing.loc.equals(obs.loc)) {
                duplicate = true;
                break;
            }
        }
        if (!duplicate && list.size() < MAX_LOCK_EDGE_OBS) {
            list.add(obs);
        }

        List<String> cycleNodes = new ArrayList<>();
        cycleNodes.add(u);
        cycleNodes.add(v);
        List<LockEdgeObs> cycleObs = new ArrayList<>();
        cycleObs.add(obs);
        Set<String> visited = new LinkedHashSet<>();
        visited.add(v);
        findLockCycleDfsLocked(me, u, v, obs.tid, false, new LinkedHashSet<>(obs.guards),
                cycleNodes, cycleObs, visited, loc);
    }

    private static boolean hasEmptyIntersection(Set<String> a, Set<String> b) {
        if (a.isEmpty() || b.isEmpty()) {
            return true;
        }
        for (String s : a) {
            if (b.contains(s)) {
                return false;
            }
        }
        return true;
    }

    private static Set<String> intersectGuards(Set<String> a, Set<String> b) {
        if (a.isEmpty() || b.isEmpty()) {
            return Collections.emptySet();
        }
        Set<String> out = new LinkedHashSet<>();
        for (String s : a) {
            if (b.contains(s)) {
                out.add(s);
            }
        }
        return out;
    }

    private void findLockCycleDfsLocked(
            ThreadState me,
            String target,
            String cur,
            int firstTid,
            boolean hasSecondTid,
            Set<String> gateIntersection,
            List<String> cycleNodes,
            List<LockEdgeObs> cycleObs,
            Set<String> visited,
            String loc
    ) {
        Map<String, List<LockEdgeObs>> outgoing = lockOrderGraph.get(cur);
        if (outgoing == null || outgoing.isEmpty()) {
            return;
        }
        for (Map.Entry<String, List<LockEdgeObs>> entry : outgoing.entrySet()) {
            String next = entry.getKey();
            List<LockEdgeObs> edgeObsList = entry.getValue();
            if (next.equals(target)) {
                for (LockEdgeObs eObs : edgeObsList) {
                    boolean twoTids = hasSecondTid || eObs.tid != firstTid;
                    if (twoTids && hasEmptyIntersection(gateIntersection, eObs.guards)) {
                        cycleObs.add(eObs);
                        emitLockCycleLocked(me, cycleNodes, cycleObs, loc);
                        cycleObs.remove(cycleObs.size() - 1);
                        break;
                    }
                }
            } else if (!visited.contains(next) && cycleNodes.size() < MAX_LOCK_CYCLE_LEN) {
                for (LockEdgeObs eObs : edgeObsList) {
                    boolean twoTids = hasSecondTid || eObs.tid != firstTid;
                    Set<String> nextGates = intersectGuards(gateIntersection, eObs.guards);
                    visited.add(next);
                    cycleNodes.add(next);
                    cycleObs.add(eObs);
                    findLockCycleDfsLocked(me, target, next, firstTid, twoTids, nextGates,
                            cycleNodes, cycleObs, visited, loc);
                    cycleObs.remove(cycleObs.size() - 1);
                    cycleNodes.remove(cycleNodes.size() - 1);
                    visited.remove(next);
                }
            }
        }
    }

    private void emitLockCycleLocked(
            ThreadState me,
            List<String> nodes,
            List<LockEdgeObs> edges,
            String loc
    ) {
        int n = nodes.size();
        int minIdx = 0;
        for (int i = 1; i < n; i++) {
            if (nodes.get(i).compareTo(nodes.get(minIdx)) < 0) {
                minIdx = i;
            }
        }
        StringBuilder cycleStr = new StringBuilder();
        StringBuilder detail = new StringBuilder("edges=[");
        for (int k = 0; k < n; k++) {
            int idx = (minIdx + k) % n;
            int nextIdx = (idx + 1) % n;
            String from = nodes.get(idx);
            String to = nodes.get(nextIdx);
            if (k > 0) {
                cycleStr.append("->");
                detail.append(", ");
            }
            cycleStr.append(from);
            LockEdgeObs e = edges.get(idx);
            detail.append("T").append(e.tid);
            if (!e.loc.isEmpty()) {
                detail.append("@").append(e.loc);
            }
            detail.append("(").append(from).append("->").append(to).append(")");
        }
        cycleStr.append("->").append(nodes.get(minIdx));
        detail.append("]");
        String canonical = cycleStr.toString();
        if (reportedLockCycles.add(canonical)) {
            emitEventLocked(step, me.tid, EventKind.STEP, "diag.lock_cycle",
                    loc != null ? loc : "", canonical, detail.toString());
        }
    }

    private void grantLockOwnershipLocked(
            VirtualLock lock,
            ThreadState me,
            int holdCount,
            boolean blockingForCycle,
            String loc
    ) {
        lock.owner = me;
        lock.holdCount = holdCount;
        me.heldResources.add(lock.id);
        if (!lock.internal) {
            onLockAcquiredForCycleLocked(me, lock.id, blockingForCycle, loc);
        }
        if (lock.releaseHb != null) {
            mergeHbClock(me.hbClock, lock.releaseHb);
        }
    }

    private void reacquireLockAfterAwaitLocked(
            VirtualLock lock,
            ThreadState me,
            int savedHold,
            String loc
    ) {
        if (canAcquireLockLocked(lock, me)) {
            grantLockOwnershipLocked(lock, me, savedHold, true, loc);
            return;
        }
        boolean acquired = false;
        lock.waiters.add(me);
        try {
            while (!canAcquireLockLocked(lock, me)) {
                me.status = ThreadStatus.BLOCKED;
                me.waitingForResource = lock.id;
                yieldPointLocked(me, EventKind.SYNC_BLOCK, "cond.reacquire", loc, lock.id, "", ScheduleCodec.KIND_YIELD);
                me.waitingForResource = null;
            }
            grantLockOwnershipLocked(lock, me, savedHold, true, loc);
            acquired = true;
        } finally {
            lock.waiters.remove(me);
            me.waitingForResource = null;
            if (!acquired && lock.owner == null) {
                List<ThreadState> woken = wakeLockWaitersLocked(lock);
                if (!woken.isEmpty()) {
                    recordWakeupTargetsLocked(woken);
                }
            }
        }
    }

    private boolean acquireLockWaitLoopLocked(
            VirtualLock lock,
            ThreadState me,
            boolean interruptible,
            long timeoutNs,
            boolean blockingForCycle,
            String acquireOp,
            String loc
    ) throws InterruptedException {
        if (canAcquireLockLocked(lock, me)) {
            grantLockOwnershipLocked(lock, me, 1, blockingForCycle, loc);
            emitEventLocked(step, me.tid, EventKind.SYNC_ACQUIRE, acquireOp, loc, lock.id,
                    "lock.trylock".equals(acquireOp) ? "acquired=true" : "");
            return true;
        }
        if (!lock.internal && timeoutNs > 0L && shouldInjectTimeoutChaosLocked(me, lock.id, loc)) {
            return false;
        }
        long deadline = timeoutNs > 0L ? satAdd(virtualTimeNs, timeoutNs) : Long.MAX_VALUE;
        long outerDeadline = (timeoutNs > 0L && timeoutNs <= 100_000L) ? Long.MAX_VALUE : deadline;
        boolean acquired = false;
        lock.waiters.add(me);
        try {
            while (!canAcquireLockLocked(lock, me)) {
                if (interruptible && Thread.interrupted()) {
                    throw new InterruptedException();
                }
                if (timeoutNs > 0L && virtualTimeNs >= deadline) {
                    return false;
                }
                me.status = ThreadStatus.BLOCKED;
                me.waitingForResource = lock.id;
                if (timeoutNs > 0L) {
                    me.hasTimeout = true;
                    long rem = Math.max(1L, deadline - virtualTimeNs);
                    me.wakeTimeNs = computeTinyPollWakeTimeLocked(me, rem, outerDeadline);
                } else {
                    me.tinyPollCount = 0;
                }
                yieldPointLocked(me, EventKind.SYNC_BLOCK, "lock.block", loc, lock.id, "", ScheduleCodec.KIND_YIELD);
                me.hasTimeout = false;
                me.waitingForResource = null;
                if (interruptible && Thread.interrupted()) {
                    throw new InterruptedException();
                }
            }
            grantLockOwnershipLocked(lock, me, 1, blockingForCycle, loc);
            emitEventLocked(step, me.tid, EventKind.SYNC_ACQUIRE, acquireOp, loc, lock.id,
                    "lock.trylock".equals(acquireOp) ? "acquired=true" : "");
            acquired = true;
            return true;
        } finally {
            lock.waiters.remove(me);
            me.hasTimeout = false;
            me.waitingForResource = null;
            if (!acquired && lock.owner == null) {
                List<ThreadState> woken = wakeLockWaitersLocked(lock);
                if (!woken.isEmpty()) {
                    recordWakeupTargetsLocked(woken);
                }
            }
        }
    }

    public void lockAcquire(Object lockObj, boolean fair, boolean tryOnly, long timeoutNs, String loc) {
        if (!active) return;
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return;
            checkAbortedLocked();
            VirtualLock lock = getOrCreateVirtualLockLocked(lockObj, fair);
            if (lock.owner == me) {
                lock.holdCount++;
                return;
            }
            yieldPointLocked(me, EventKind.SYNC_TRY, "lock.try", loc, lock.id, "", ScheduleCodec.KIND_YIELD);
            if (tryOnly && timeoutNs <= 0L) {
                if (lock.owner == null) {
                    grantLockOwnershipLocked(lock, me, 1, false, loc);
                    emitEventLocked(step, me.tid, EventKind.SYNC_ACQUIRE, "lock.trylock", loc, lock.id, "acquired=true");
                }
                return;
            }
            boolean blocking = !tryOnly && timeoutNs < 0L;
            try {
                acquireLockWaitLoopLocked(lock, me, false, timeoutNs, blocking, "lock.acquire", loc);
            } catch (InterruptedException impossible) {
                // interruptible=false never throws InterruptedException
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void lockAcquireInterruptibly(Object lockObj, boolean fair, String loc) throws InterruptedException {
        if (!active) return;
        if (Thread.interrupted()) {
            throw new InterruptedException();
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return;
            checkAbortedLocked();
            VirtualLock lock = getOrCreateVirtualLockLocked(lockObj, fair);
            if (lock.owner == me) {
                lock.holdCount++;
                return;
            }
            yieldPointLocked(me, EventKind.SYNC_TRY, "lock.try", loc, lock.id, "", ScheduleCodec.KIND_YIELD);
            if (Thread.interrupted()) {
                throw new InterruptedException();
            }
            if (!lock.internal && shouldInjectInterruptChaosLocked(me, lock.id, loc)) {
                throw new InterruptedException();
            }
            acquireLockWaitLoopLocked(lock, me, true, -1L, true, "lock.acquire", loc);
        } finally {
            schedLock.unlock();
        }
    }

    public boolean tryLock(Object lockObj, boolean fair, long timeoutNs, String loc) {
        if (!active) return false;
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return false;
            checkAbortedLocked();
            VirtualLock lock = getOrCreateVirtualLockLocked(lockObj, fair);
            if (lock.owner == me) {
                lock.holdCount++;
                return true;
            }
            yieldPointLocked(me, EventKind.SYNC_TRY, "lock.try", loc, lock.id, "", ScheduleCodec.KIND_YIELD);
            if (timeoutNs <= 0L) {
                if (lock.owner == null) {
                    grantLockOwnershipLocked(lock, me, 1, false, loc);
                    emitEventLocked(step, me.tid, EventKind.SYNC_ACQUIRE, "lock.trylock", loc, lock.id, "acquired=true");
                    return true;
                }
                return false;
            }
            try {
                return acquireLockWaitLoopLocked(lock, me, false, timeoutNs, false, "lock.trylock", loc);
            } catch (InterruptedException impossible) {
                return false;
            }
        } finally {
            schedLock.unlock();
        }
    }

    public boolean tryLockInterruptibly(Object lockObj, boolean fair, long timeoutNs, String loc)
            throws InterruptedException {
        if (!active) return false;
        if (Thread.interrupted()) {
            throw new InterruptedException();
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return false;
            checkAbortedLocked();
            VirtualLock lock = getOrCreateVirtualLockLocked(lockObj, fair);
            if (lock.owner == me) {
                lock.holdCount++;
                return true;
            }
            yieldPointLocked(me, EventKind.SYNC_TRY, "lock.try", loc, lock.id, "", ScheduleCodec.KIND_YIELD);
            if (Thread.interrupted()) {
                throw new InterruptedException();
            }
            if (!lock.internal && shouldInjectInterruptChaosLocked(me, lock.id, loc)) {
                throw new InterruptedException();
            }
            if (timeoutNs <= 0L) {
                if (lock.owner == null) {
                    grantLockOwnershipLocked(lock, me, 1, false, loc);
                    emitEventLocked(step, me.tid, EventKind.SYNC_ACQUIRE, "lock.trylock", loc, lock.id, "acquired=true");
                    return true;
                }
                return false;
            }
            return acquireLockWaitLoopLocked(lock, me, true, timeoutNs, false, "lock.trylock", loc);
        } finally {
            schedLock.unlock();
        }
    }

    public void lockRelease(Object lockObj, String loc) {
        if (!active) return;
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return;
            VirtualLock lock = locks.get(lockObj);
            if (lock == null || lock.owner != me) {
                if (aborted) return;
                throw new IllegalMonitorStateException("Current thread does not hold ReentrantLock");
            }
            lock.holdCount--;
            boolean released = false;
            if (lock.holdCount == 0) {
                lock.owner = null;
                me.heldResources.remove(lock.id);
                if (!lock.internal) {
                    onLockReleasedForCycleLocked(me, lock.id);
                }
                lock.releaseHb = new HashMap<>(me.hbClock);
                bumpHbClock(me);
                emitEventLocked(step, me.tid, EventKind.SYNC_RELEASE, "lock.unlock", loc, lock.id, "");
                released = true;
                List<ThreadState> woken = wakeLockWaitersLocked(lock);
                if (!woken.isEmpty()) {
                    recordWakeupTargetsLocked(woken);
                    pendingWakeupHandoff = true;
                }
            }
            if (!aborted) {
                yieldPointLocked(me, EventKind.STEP, "lock.yield", loc, lock.id, "", ScheduleCodec.KIND_YIELD, released);
            }
        } finally {
            schedLock.unlock();
        }
    }

    public boolean isLockHeldByCurrentThread(Object lockObj) {
        schedLock.lock();
        try {
            VirtualLock lock = locks.get(lockObj);
            ThreadState me = threadMap.get(Thread.currentThread());
            return lock != null && me != null && lock.owner == me;
        } finally {
            schedLock.unlock();
        }
    }

    public int getLockHoldCount(Object lockObj) {
        schedLock.lock();
        try {
            VirtualLock lock = locks.get(lockObj);
            ThreadState me = threadMap.get(Thread.currentThread());
            return (lock != null && me != null && lock.owner == me) ? lock.holdCount : 0;
        } finally {
            schedLock.unlock();
        }
    }

    public boolean isLocked(Object lockObj) {
        schedLock.lock();
        try {
            VirtualLock lock = locks.get(lockObj);
            return lock != null && lock.owner != null;
        } finally {
            schedLock.unlock();
        }
    }

    public boolean hasQueuedLockThreads(Object lockObj) {
        schedLock.lock();
        try {
            VirtualLock lock = locks.get(lockObj);
            return lock != null && !lock.waiters.isEmpty();
        } finally {
            schedLock.unlock();
        }
    }

    public boolean hasQueuedLockThread(Object lockObj, Thread thread) {
        schedLock.lock();
        try {
            VirtualLock lock = locks.get(lockObj);
            ThreadState ts = threadMap.get(thread);
            return lock != null && ts != null && lock.waiters.contains(ts);
        } finally {
            schedLock.unlock();
        }
    }

    public int getLockQueueLength(Object lockObj) {
        schedLock.lock();
        try {
            VirtualLock lock = locks.get(lockObj);
            return lock != null ? lock.waiters.size() : 0;
        } finally {
            schedLock.unlock();
        }
    }

    public boolean hasConditionWaiters(Object lockObj, Object condObj) {
        schedLock.lock();
        try {
            ThreadState me = threadMap.get(Thread.currentThread());
            VirtualLock lock = locks.get(lockObj);
            if (me == null || lock == null || lock.owner != me) {
                throw new IllegalMonitorStateException();
            }
            VirtualCondition vc = conditions.get(condObj);
            return vc != null && !vc.waiters.isEmpty();
        } finally {
            schedLock.unlock();
        }
    }

    public int getConditionWaitQueueLength(Object lockObj, Object condObj) {
        schedLock.lock();
        try {
            ThreadState me = threadMap.get(Thread.currentThread());
            VirtualLock lock = locks.get(lockObj);
            if (me == null || lock == null || lock.owner != me) {
                throw new IllegalMonitorStateException();
            }
            VirtualCondition vc = conditions.get(condObj);
            return vc != null ? vc.waiters.size() : 0;
        } finally {
            schedLock.unlock();
        }
    }

    public java.util.Collection<Thread> getConditionWaitingThreads(Object lockObj, Object condObj) {
        schedLock.lock();
        try {
            ThreadState me = threadMap.get(Thread.currentThread());
            VirtualLock lock = locks.get(lockObj);
            if (me == null || lock == null || lock.owner != me) {
                throw new IllegalMonitorStateException();
            }
            VirtualCondition vc = conditions.get(condObj);
            if (vc == null || vc.waiters.isEmpty()) {
                return Collections.emptyList();
            }
            List<Thread> result = new ArrayList<>(vc.waiters.size());
            for (ThreadState ts : vc.waiters) {
                if (ts.javaThread != null) {
                    result.add(ts.javaThread);
                }
            }
            return result;
        } finally {
            schedLock.unlock();
        }
    }

    public VirtualCondition createCondition(Object condObj, Object lockObj) {
        schedLock.lock();
        try {
            VirtualLock lock = getOrCreateVirtualLockLocked(lockObj, false);
            return conditions.computeIfAbsent(condObj, k -> new VirtualCondition("cond:" + (nextCondId++), lock));
        } finally {
            schedLock.unlock();
        }
    }

    public boolean conditionAwait(Object condObj, long timeoutNs, String loc) {
        return conditionAwait(condObj, timeoutNs >= 0L, timeoutNs, true, loc);
    }

    public boolean conditionAwait(Object condObj, boolean timed, long timeoutNs, String loc) {
        return conditionAwait(condObj, timed, timeoutNs, true, loc);
    }

    public boolean conditionAwait(
            Object condObj,
            boolean timed,
            long timeoutNs,
            boolean interruptible,
            String loc
    ) {
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return false;
            checkAbortedLocked();
            VirtualCondition vc = conditions.get(condObj);
            if (vc == null || vc.lock.owner != me) {
                throw new IllegalMonitorStateException("Current thread does not hold lock for Condition.await");
            }
            if (timed && timeoutNs <= 0L) {
                me.tinyPollCount = 0;
                yieldPointLocked(me, EventKind.STEP, "cond.await.expired", loc, vc.id, "", ScheduleCodec.KIND_YIELD);
                return false;
            }
            VirtualLock lock = vc.lock;
            int savedHold = lock.holdCount;
            lock.holdCount = 0;
            lock.owner = null;
            me.heldResources.remove(lock.id);
            if (!lock.internal) {
                onLockReleasedForCycleLocked(me, lock.id);
            }
            lock.releaseHb = new HashMap<>(me.hbClock);
            bumpHbClock(me);
            List<ThreadState> wokenOnAwait = wakeLockWaitersLocked(lock);
            if (!wokenOnAwait.isEmpty()) {
                recordWakeupTargetsLocked(wokenOnAwait);
            }

            if (!lock.internal && config.spuriousWakeups && me.consecutiveSpuriousWakeups < 2
                    && spuriousWakeupRng.nextIntBound(100) < 40) {
                me.consecutiveSpuriousWakeups++;
                yieldPointLocked(me, EventKind.STEP, "chaos.spurious_wakeup", loc, vc.id, "", ScheduleCodec.KIND_YIELD);
                reacquireLockAfterAwaitLocked(lock, me, savedHold, loc);
                return true;
            }
            me.consecutiveSpuriousWakeups = 0;

            if (!lock.internal && timed && timeoutNs > 0L
                    && shouldInjectTimeoutChaosLocked(me, vc.id, loc)) {
                reacquireLockAfterAwaitLocked(lock, me, savedHold, loc);
                return false;
            }

            if (!lock.internal && interruptible && shouldInjectInterruptChaosLocked(me, vc.id, loc)) {
                reacquireLockAfterAwaitLocked(lock, me, savedHold, loc);
                Thread.currentThread().interrupt();
                return false;
            }

            long deadline = timed ? satAdd(virtualTimeNs, timeoutNs) : Long.MAX_VALUE;
            me.status = ThreadStatus.BLOCKED;
            me.waitingForResource = vc.id;
            if (timed) {
                me.hasTimeout = true;
                long outerDeadline = timeoutNs <= 100_000L ? Long.MAX_VALUE : deadline;
                me.wakeTimeNs = computeTinyPollWakeTimeLocked(me, timeoutNs, outerDeadline);
            } else {
                me.tinyPollCount = 0;
            }
            vc.waiters.add(me);
            boolean timedOut;
            try {
                yieldPointLocked(me, EventKind.SYNC_BLOCK, "cond.await", loc, vc.id, "", ScheduleCodec.KIND_YIELD);
            } finally {
                timedOut = vc.waiters.remove(me) && timed && virtualTimeNs >= deadline;
                me.hasTimeout = false;
                me.waitingForResource = null;
            }

            reacquireLockAfterAwaitLocked(lock, me, savedHold, loc);
            return !timedOut;
        } finally {
            schedLock.unlock();
        }
    }

    public void conditionSignal(Object condObj, boolean all, String loc) {
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return;
            checkAbortedLocked();
            VirtualCondition vc = conditions.get(condObj);
            if (vc == null || vc.lock.owner != me) {
                throw new IllegalMonitorStateException("Current thread does not hold lock for Condition.signal");
            }
            if (all) {
                List<ThreadState> woken = new ArrayList<>(vc.waiters.size());
                for (ThreadState w : new ArrayList<>(vc.waiters)) {
                    w.status = ThreadStatus.RUNNABLE;
                    w.hasTimeout = false;
                    w.waitingForResource = null;
                    w.tinyPollCount = 0;
                    if (!w.exited) {
                        woken.add(w);
                    }
                }
                vc.waiters.clear();
                if (!woken.isEmpty()) {
                    recordWakeupTargetsLocked(woken);
                    pendingWakeupHandoff = true;
                }
            } else if (!vc.waiters.isEmpty()) {
                ThreadState w = vc.waiters.remove(0);
                w.status = ThreadStatus.RUNNABLE;
                w.hasTimeout = false;
                w.waitingForResource = null;
                w.tinyPollCount = 0;
                if (!w.exited) {
                    recordWakeupTargetLocked(w);
                    pendingWakeupHandoff = true;
                }
            }
            yieldPointLocked(me, EventKind.STEP, all ? "cond.signalAll" : "cond.signal", loc, vc.id, "", ScheduleCodec.KIND_YIELD);
        } finally {
            schedLock.unlock();
        }
    }

    public void startThread(RewindThread child, Runnable actualStart) {
        if (!active) {
            actualStart.run();
            return;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return;
            checkAbortedLocked();

            if (child.getState() != Thread.State.NEW || threadMap.containsKey(child)) {
                throw new IllegalThreadStateException();
            }

            if (isJvmInternalThread(child.getName()) || child.isInternalJvmBypass()) {
                actualStart.run();
                return;
            }

            int tid = nextThreadId++;
            ThreadState childState = new ThreadState(tid, child, schedLock.newCondition());
            childState.pctBand = 0L;
            childState.pctSubprio = schedRng.nextU64();
            threadMap.put(child, childState);
            threadsById.put(tid, childState);
            liveThreadCount++;

            boolean started = false;
            try {
                actualStart.run();
                started = true;
            } finally {
                if (!started) {
                    threadMap.remove(child);
                    threadsById.remove(tid);
                    liveThreadCount--;
                    nextThreadId--;
                }
            }

            recordWakeupTargetLocked(childState);
            pendingWakeupHandoff = true;
            childState.hbClock.putAll(me.hbClock);
            childState.hbClock.put(childState.id, 1L);
            me.hbClock.put(me.id, me.hbClock.getOrDefault(me.id, 1L) + 1L);
            yieldPointLocked(me, EventKind.THREAD_CREATE, "thread.start", "", childState.tid, "", ScheduleCodec.KIND_YIELD);
        } finally {
            schedLock.unlock();
        }
    }

    public void onThreadBodyEnter() {
        if (!active) return;
        schedLock.lock();
        try {
            Thread curr = Thread.currentThread();
            ThreadState me = threadMap.get(curr);
            if (me == null) {
                return;
            }
            if (me.started) {
                return; // Idempotent for Thread subclasses calling super.run()
            }
            boolean wasInterrupted = false;
            while (activeTid != me.id && !aborted && !finished) {
                me.waitingInScheduler = true;
                try {
                    me.turnCond.await();
                } catch (InterruptedException e) {
                    if (aborted || finished) {
                        break;
                    }
                    wasInterrupted = true;
                } finally {
                    me.waitingInScheduler = false;
                }
            }
            if (wasInterrupted && !aborted && !finished) {
                Thread.currentThread().interrupt();
            }
            checkAbortedLocked();
            me.started = true;
            activeJavaThread = curr;
            activeThreadState = me;
            lastStepWallNs = System.nanoTime();
            emitEventLocked(step, me.tid, EventKind.THREAD_START, "thread.enter", "", me.tid, "");
        } finally {
            schedLock.unlock();
        }
    }

    public void onClinitEnter() {
        if (!active) return;
        schedLock.lock();
        try {
            ThreadState me = threadMap.get(Thread.currentThread());
            if (me != null) {
                me.clinitDepth++;
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void onClinitExit() {
        if (!active) return;
        schedLock.lock();
        try {
            ThreadState me = threadMap.get(Thread.currentThread());
            if (me != null && me.clinitDepth > 0) {
                me.clinitDepth--;
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void onThreadBodyExit() {
        if (!active) return;
        schedLock.lock();
        try {
            ThreadState me = threadMap.get(Thread.currentThread());
            if (me == null || me.exited) {
                return;
            }
            if (me.yieldedByWatchdog && !aborted && !finished) {
                me.yieldedByWatchdog = false;
                waitForTurnLocked(me);
            }
            me.exited = true;
            me.status = ThreadStatus.EXITED;
            liveThreadCount--;
            me.waitingForResource = null;
            me.heldResources.clear();
            me.heldLockStack.clear();
            me.exitHb = new HashMap<>(me.hbClock);
            wakeupQueue.remove(me.id);

            if (!aborted && !finished) {
                emitEventLocked(step, me.tid, EventKind.THREAD_END, "thread.exit", "", me.tid, "");
            }

            // Wake any threads joining on me
            for (ThreadState other : threadsById.values()) {
                if (me.tid.equals(other.waitingForResource) && other.status == ThreadStatus.BLOCKED) {
                    other.status = ThreadStatus.RUNNABLE;
                    other.hasTimeout = false;
                    other.waitingForResource = null;
                    recordWakeupTargetLocked(other);
                }
            }

            if (!aborted && !finished) {
                scheduleNextOnExitLocked(me);
            } else {
                wakeAllThreadsLocked();
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void joinThread(Thread target, long timeoutMs, int nanos, String loc) throws InterruptedException {
        if (!active) {
            target.join(timeoutMs, nanos);
            return;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return;
            checkAbortedLocked();
            ThreadState targetState = threadMap.get(target);
            if (targetState == null) {
                if (target.isAlive()) {
                    yieldPointLocked(me, EventKind.STEP, "thread.join.external", loc, "", "", ScheduleCodec.KIND_YIELD);
                    schedLock.unlock();
                    try {
                        target.join(timeoutMs, nanos);
                    } finally {
                        schedLock.lock();
                        lastStepWallNs = System.nanoTime();
                    }
                    return;
                }
                // Unstarted or terminated unknown thread: in Java join() returns immediately
                yieldPointLocked(me, EventKind.STEP, "thread.join.unstarted", loc, "", "", ScheduleCodec.KIND_YIELD);
                return;
            }
            long timeoutNs = (timeoutMs > 0 || nanos > 0)
                    ? satAdd(satMul(timeoutMs, 1_000_000L), nanos)
                    : 0L;
            long deadline = (timeoutMs > 0 || nanos > 0)
                    ? satAdd(virtualTimeNs, timeoutNs)
                    : Long.MAX_VALUE;
            long outerDeadline = (timeoutNs > 0L && timeoutNs <= 100_000L) ? Long.MAX_VALUE : deadline;
            while (!targetState.exited) {
                if ((timeoutMs > 0 || nanos > 0) && virtualTimeNs >= deadline) {
                    break;
                }
                if (Thread.interrupted()) {
                    throw new InterruptedException();
                }
                me.status = ThreadStatus.BLOCKED;
                me.waitingForResource = targetState.tid;
                if (timeoutMs > 0 || nanos > 0) {
                    me.hasTimeout = true;
                    long rem = Math.max(1L, deadline - virtualTimeNs);
                    me.wakeTimeNs = computeTinyPollWakeTimeLocked(me, rem, outerDeadline);
                } else {
                    me.tinyPollCount = 0;
                }
                yieldPointLocked(me, EventKind.SYNC_BLOCK, "thread.join", loc, targetState.tid, "", ScheduleCodec.KIND_YIELD);
                me.hasTimeout = false;
                me.waitingForResource = null;
                if (Thread.interrupted()) {
                    throw new InterruptedException();
                }
            }
            if (targetState.exited && targetState.exitHb != null) {
                for (Map.Entry<Integer, Long> e : targetState.exitHb.entrySet()) {
                    me.hbClock.merge(e.getKey(), e.getValue(), Math::max);
                }
                me.hbClock.put(me.id, me.hbClock.getOrDefault(me.id, 1L) + 1L);
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void sleep(long millis, int nanos, String loc) throws InterruptedException {
        sleepImpl(millis, nanos, loc, true);
    }

    void sleepVirtualInternal(long millis, int nanos, String loc) throws InterruptedException {
        sleepImpl(millis, nanos, loc, false);
    }

    private void sleepImpl(long millis, int nanos, String loc, boolean allowInterruptChaos) throws InterruptedException {
        if (millis < 0 || nanos < 0 || nanos > 999999) {
            throw new IllegalArgumentException("Invalid sleep duration");
        }
        if (!active) {
            Thread.sleep(millis, nanos);
            return;
        }
        if (Thread.interrupted()) {
            throw new InterruptedException();
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return;
            checkAbortedLocked();
            if (allowInterruptChaos && shouldInjectInterruptChaosLocked(me, "sleep", loc)) {
                throw new InterruptedException();
            }
            long requestedNs = satAdd(satMul(millis, 1_000_000L), nanos);
            if (requestedNs == 0L) {
                me.tinyPollCount = 0;
                yieldPointLocked(me, EventKind.SLEEP, "sleep", loc, "delta_ns=0", "", ScheduleCodec.KIND_YIELD);
                if (Thread.interrupted()) {
                    throw new InterruptedException();
                }
                return;
            }
            // Deterministic seeded wakeup jitter (<= 1%, capped at 2ms, 0 under 1ms) so sleeps stay realistic.
            long jitter = 0L;
            if (requestedNs >= 1_000_000L) {
                long maxJitter = Math.min(2_000_000L, requestedNs / 100L);
                if (maxJitter > 0L) {
                    jitter = clockRng.nextBound(maxJitter + 1L);
                }
            }
            long effectiveNs = satAdd(requestedNs, jitter);

            me.status = ThreadStatus.BLOCKED;
            me.hasTimeout = true;
            if (requestedNs <= 100_000L) {
                me.wakeTimeNs = computeTinyPollWakeTimeLocked(me, effectiveNs, Long.MAX_VALUE);
            } else {
                me.tinyPollCount = 0;
                me.wakeTimeNs = satAdd(virtualTimeNs, effectiveNs);
            }
            me.waitingForResource = null;
            yieldPointLocked(me, EventKind.SLEEP, "sleep", loc, "delta_ns=" + requestedNs, "jitter_ns=" + jitter, ScheduleCodec.KIND_YIELD);
            me.hasTimeout = false;
            if (Thread.interrupted()) {
                throw new InterruptedException();
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void onThreadInterrupted(Thread target) {
        if (!active || target == null) return;
        schedLock.lock();
        try {
            if (aborted || finished) return;
            ThreadState ts = threadMap.get(target);
            if (ts != null && !ts.exited && ts.status == ThreadStatus.BLOCKED) {
                ts.status = ThreadStatus.RUNNABLE;
                ts.hasTimeout = false;
                ts.waitingForResource = null;
                ts.tinyPollCount = 0;
                recordWakeupTargetLocked(ts);
                if (activeTid == ts.id) {
                    ts.turnCond.signal();
                }
            }
        } finally {
            schedLock.unlock();
        }
    }

    public long getVirtualTimeNs() {
        schedLock.lock();
        try {
            return virtualTimeNs;
        } finally {
            schedLock.unlock();
        }
    }

    public void yieldForBlockingIo(String op, String loc) {
        if (!active) return;
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0) return;
            checkAbortedLocked();
            List<ThreadState> runnable = collectRunnableLocked();
            if (runnable.size() > 1) {
                me.nonSpinSteps = 0;
                me.spinStepCount++;
                spinSinceProgress++;
                demoteThreadOnSpinLocked(me);
                yieldPointLocked(me, EventKind.STEP, op, loc, "", "", ScheduleCodec.KIND_YIELD);
            } else {
                long stepNs = 1_000_000L;
                if (hasAnyTimedWaitersLocked()) {
                    long untilWake = Math.max(1L, findMinWakeTimeLocked() - virtualTimeNs);
                    stepNs = Math.min(stepNs, untilWake);
                }
                me.status = ThreadStatus.BLOCKED;
                me.hasTimeout = true;
                me.wakeTimeNs = satAdd(virtualTimeNs, stepNs);
                me.waitingForResource = "blocking.io";
                try {
                    yieldPointLocked(me, EventKind.SLEEP, op + ".sleep", loc, "", "", ScheduleCodec.KIND_YIELD);
                } finally {
                    me.hasTimeout = false;
                    me.waitingForResource = null;
                }
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void yieldThread(String loc) {
        if (!active) {
            Thread.yield();
            return;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0) return;
            checkAbortedLocked();
            me.nonSpinSteps = 0;
            me.spinStepCount++;
            spinSinceProgress++;
            if (me.clinitDepth == 0 && collectRunnableLocked().size() > 1) {
                demoteThreadOnSpinLocked(me);
            }
            yieldPointLocked(me, EventKind.STEP, "thread.yield", loc, "", "", ScheduleCodec.KIND_YIELD);
        } finally {
            schedLock.unlock();
        }
    }

    public void onSpinWait(String loc) {
        if (!active) {
            Thread.onSpinWait();
            return;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0) return;
            checkAbortedLocked();
            me.nonSpinSteps = 0;
            me.spinStepCount++;
            spinSinceProgress++;
            if (me.clinitDepth == 0 && collectRunnableLocked().size() > 1) {
                demoteThreadOnSpinLocked(me);
            }
            yieldPointLocked(me, EventKind.STEP, "thread.onSpinWait", loc, "", "", ScheduleCodec.KIND_YIELD);
        } finally {
            schedLock.unlock();
        }
    }

    public void park(long timeoutNs, boolean isDeadlineMs, String loc) {
        if (!active) return;
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return;
            checkAbortedLocked();
            if (Thread.currentThread().isInterrupted()) {
                yieldPointLocked(me, EventKind.STEP, "park.interrupted", loc, "", "", ScheduleCodec.KIND_YIELD);
                return;
            }
            if (!isDeadlineMs && timeoutNs == 0L) {
                yieldPointLocked(me, EventKind.STEP, "park.expired", loc, me.tid, "", ScheduleCodec.KIND_YIELD);
                return;
            }
            if (isDeadlineMs) {
                long relMs = satAdd(timeoutNs, -baseWallEpochMs);
                long relNs = relMs <= 0L ? 0L : satMul(relMs, 1_000_000L);
                if (relNs <= virtualTimeNs) {
                    yieldPointLocked(me, EventKind.STEP, "park.expired", loc, me.tid, "", ScheduleCodec.KIND_YIELD);
                    return;
                }
            }
            if (me.unparkPermit) {
                me.unparkPermit = false;
                if (me.unparkHb != null) {
                    mergeHbClock(me.hbClock, me.unparkHb);
                    me.unparkHb = null;
                }
                yieldPointLocked(me, EventKind.STEP, "park.permit", loc, "", "", ScheduleCodec.KIND_YIELD);
                return;
            }
            if (config.spuriousWakeups && me.consecutiveSpuriousWakeups < 2
                    && spuriousWakeupRng.nextIntBound(100) < 40) {
                me.consecutiveSpuriousWakeups++;
                yieldPointLocked(me, EventKind.STEP, "chaos.spurious_wakeup", loc, "park:" + me.tid, "", ScheduleCodec.KIND_YIELD);
                return;
            }
            me.consecutiveSpuriousWakeups = 0;
            if (shouldInjectInterruptChaosLocked(me, "park:" + me.tid, loc)) {
                Thread.currentThread().interrupt();
                return;
            }
            me.status = ThreadStatus.BLOCKED;
            me.waitingForResource = "park:" + me.tid;
            if (isDeadlineMs || timeoutNs > 0L) {
                me.hasTimeout = true;
                if (isDeadlineMs) {
                    me.tinyPollCount = 0;
                    long relMs = satAdd(timeoutNs, -baseWallEpochMs);
                    long relNs = relMs <= 0L ? 0L : satMul(relMs, 1_000_000L);
                    me.wakeTimeNs = Math.max(virtualTimeNs, relNs);
                } else {
                    me.wakeTimeNs = computeTinyPollWakeTimeLocked(me, timeoutNs, Long.MAX_VALUE);
                }
            } else {
                me.tinyPollCount = 0;
            }
            yieldPointLocked(me, EventKind.SYNC_BLOCK, "park", loc, me.tid, "", ScheduleCodec.KIND_YIELD);
            me.hasTimeout = false;
            me.waitingForResource = null;
            if (me.unparkPermit) {
                if (me.unparkHb != null) {
                    mergeHbClock(me.hbClock, me.unparkHb);
                    me.unparkHb = null;
                }
                me.unparkPermit = false;
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void unpark(Thread target, String loc) {
        if (!active || target == null) return;
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return;
            checkAbortedLocked();
            ThreadState targetState = threadMap.get(target);
            if (targetState != null && !targetState.exited) {
                if (targetState.unparkHb == null) {
                    targetState.unparkHb = new HashMap<>(me.hbClock);
                } else {
                    mergeHbClock(targetState.unparkHb, me.hbClock);
                }
                bumpHbClock(me);
                targetState.unparkPermit = true;
                targetState.tinyPollCount = 0;
                if (targetState.status == ThreadStatus.BLOCKED
                        && ("park:" + targetState.tid).equals(targetState.waitingForResource)) {
                    targetState.status = ThreadStatus.RUNNABLE;
                    targetState.hasTimeout = false;
                    targetState.waitingForResource = null;
                }
                if (targetState != me && targetState.status == ThreadStatus.RUNNABLE) {
                    recordWakeupTargetLocked(targetState);
                    pendingWakeupHandoff = true;
                }
            }
            yieldPointLocked(me, EventKind.STEP, "unpark", loc, targetState != null ? targetState.tid : "", "", ScheduleCodec.KIND_YIELD);
        } finally {
            schedLock.unlock();
        }
    }

    private void maybeAdvanceClockOnPollLocked(ThreadState me) {
        if (me == null || me.clinitDepth > 0 || aborted || finished) {
            return;
        }
        me.nonSpinSteps = 0;
        me.spinStepCount++;
        consecutiveClockPolls++;
        if (consecutiveClockPolls >= 8
                && (consecutiveClockPolls % 8 == 0)
                && collectRunnableLocked().size() > 1) {
            demoteThreadOnSpinLocked(me);
            yieldPointLocked(me, EventKind.STEP, "clock.poll.yield", "", "", "", ScheduleCodec.KIND_YIELD);
            if (aborted || finished) {
                return;
            }
        }
        if (consecutiveClockPolls >= 32) {
            consecutiveClockPolls = 0;
            spinSinceProgress = 0;
            me.spinStepCount = 0;
            long deltaNs = hasAnyTimedWaitersLocked()
                    ? Math.min(Math.max(0L, findMinWakeTimeLocked() - virtualTimeNs), 10_000_000L)
                    : 5_000_000L;
            advanceVirtualClockLocked(deltaNs);
            emitEventLocked(step, me.tid, EventKind.CLOCK_JUMP, "advance", "",
                    "delta_ns=" + deltaNs, "vtime_ns=" + virtualTimeNs);
        }
    }

    public long nanoTime() {
        if (!active) return System.nanoTime();
        schedLock.lock();
        try {
            ThreadState me = threadMap.get(Thread.currentThread());
            if (me != null && me.yieldedByWatchdog && !aborted && !finished) {
                me.yieldedByWatchdog = false;
                waitForTurnLocked(me);
            }
            maybeAdvanceClockOnPollLocked(me);
            long offset = nanoReadOffset;
            nanoReadOffset = satAdd(nanoReadOffset, 1L);
            return satAdd(1_000_000_000L, satAdd(virtualTimeNs, offset));
        } finally {
            schedLock.unlock();
        }
    }

    private void applyWallClockChaosLocked(ThreadState me) {
        if (!config.clockChaos) {
            return;
        }
        if (wallClockReads == 0L) {
            wallClockReads = 1L;
            return;
        }
        if (wallClockReads == 1L || wallChaosRng.nextIntBound(100) < 40) {
            long magMs = 50L + wallChaosRng.nextIntBound(4951); // 50..5000 ms
            boolean backward = wallChaosRng.nextIntBound(100) < 60;
            long deltaNs = (backward ? -magMs : magMs) * 1_000_000L;
            wallClockSkewNs = satAdd(wallClockSkewNs, deltaNs);
            String tid = me != null ? me.tid : "T" + activeTid;
            emitEventLocked(step, tid, EventKind.CLOCK_JUMP, "wall.chaos", "",
                    "delta_ns=" + deltaNs, "skew_ns=" + wallClockSkewNs);
        }
        wallClockReads++;
    }

    public long currentTimeMillis() {
        if (!active) return System.currentTimeMillis();
        schedLock.lock();
        try {
            ThreadState me = threadMap.get(Thread.currentThread());
            if (me != null && me.yieldedByWatchdog && !aborted && !finished) {
                me.yieldedByWatchdog = false;
                waitForTurnLocked(me);
            }
            maybeAdvanceClockOnPollLocked(me);
            applyWallClockChaosLocked(me);
            long effectiveNs = satAdd(virtualTimeNs, wallClockSkewNs);
            return baseWallEpochMs + Math.floorDiv(effectiveNs, 1_000_000L);
        } finally {
            schedLock.unlock();
        }
    }

    public java.time.Instant currentInstant() {
        if (!active) return java.time.Instant.now();
        schedLock.lock();
        try {
            ThreadState me = threadMap.get(Thread.currentThread());
            if (me != null && me.yieldedByWatchdog && !aborted && !finished) {
                me.yieldedByWatchdog = false;
                waitForTurnLocked(me);
            }
            maybeAdvanceClockOnPollLocked(me);
            applyWallClockChaosLocked(me);
            nanoReadOffset = satAdd(nanoReadOffset, 1_000L);
            long baseSec = Math.floorDiv(baseWallEpochMs, 1000L);
            long baseNano = Math.floorMod(baseWallEpochMs, 1000L) * 1_000_000L;
            long adjNs = satAdd(baseNano, satAdd(satAdd(virtualTimeNs, nanoReadOffset), wallClockSkewNs));
            return java.time.Instant.ofEpochSecond(baseSec, adjNs);
        } finally {
            schedLock.unlock();
        }
    }

    public long getThreadId(Thread target) {
        if (target == null) {
            throw new NullPointerException();
        }
        if (!active) {
            return target.getId();
        }
        schedLock.lock();
        try {
            ThreadState st = threadMap.get(target);
            return st != null ? (1000L + st.id) : target.getId();
        } finally {
            schedLock.unlock();
        }
    }

    public Thread.State getThreadState(Thread target) {
        if (target == null) {
            throw new NullPointerException();
        }
        if (!active) return target.getState();
        schedLock.lock();
        try {
            ThreadState st = threadMap.get(target);
            if (st == null) {
                return target.getState();
            }
            if (st.exited || st.status == ThreadStatus.EXITED) {
                return Thread.State.TERMINATED;
            }
            if (st.status == ThreadStatus.RUNNABLE) {
                return Thread.State.RUNNABLE;
            }
            if (st.hasTimeout) {
                return Thread.State.TIMED_WAITING;
            }
            if (st.waitingForResource != null
                    && st.waitingForResource.startsWith("mon:")
                    && !st.waitingForResource.endsWith(".wait")) {
                return Thread.State.BLOCKED;
            }
            return Thread.State.WAITING;
        } finally {
            schedLock.unlock();
        }
    }

    public int cooperativeSelect(
            java.nio.channels.Selector sel,
            java.util.function.Consumer<java.nio.channels.SelectionKey> action,
            long timeoutMs,
            String loc
    ) throws IOException {
        if (timeoutMs < 0L) {
            throw new IllegalArgumentException("Negative timeout");
        }
        if (RewindHooks.consumeSelectorWakeup(sel)) {
            return action != null ? sel.selectNow(action) : sel.selectNow();
        }
        int ready = action != null ? sel.selectNow(action) : sel.selectNow();
        if (ready > 0 || !sel.isOpen()) {
            return ready;
        }
        if (!active) {
            if (timeoutMs == 0L) {
                return action != null ? sel.select(action) : sel.select();
            }
            return action != null ? sel.select(action, timeoutMs) : sel.select(timeoutMs);
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) {
                schedLock.unlock();
                try {
                    if (timeoutMs == 0L) {
                        return action != null ? sel.select(action) : sel.select();
                    }
                    return action != null ? sel.select(action, timeoutMs) : sel.select(timeoutMs);
                } finally {
                    schedLock.lock();
                }
            }
            checkAbortedLocked();
            long virtualDeadlineNs = timeoutMs > 0L
                    ? satAdd(virtualTimeNs, satMul(timeoutMs, 1_000_000L))
                    : Long.MAX_VALUE;
            while (!aborted && !finished && sel.isOpen()) {
                if (Thread.currentThread().isInterrupted()) {
                    return 0;
                }
                if (RewindHooks.consumeSelectorWakeup(sel)) {
                    schedLock.unlock();
                    try {
                        return action != null ? sel.selectNow(action) : sel.selectNow();
                    } finally {
                        schedLock.lock();
                        if (me.yieldedByWatchdog && !aborted && !finished) {
                            me.yieldedByWatchdog = false;
                            waitForTurnLocked(me);
                        }
                        lastStepWallNs = System.nanoTime();
                    }
                }
                ready = action != null ? sel.selectNow(action) : sel.selectNow();
                if (ready > 0 || !sel.isOpen()) {
                    return ready;
                }
                if (timeoutMs > 0L && virtualTimeNs >= virtualDeadlineNs) {
                    return 0;
                }
                List<ThreadState> runnable = collectRunnableLocked();
                if (runnable.size() > 1) {
                    me.nonSpinSteps = 0;
                    me.spinStepCount++;
                    spinSinceProgress++;
                    demoteThreadOnSpinLocked(me);
                    yieldPointLocked(me, EventKind.STEP, "selector.yield", loc, "", "", ScheduleCodec.KIND_YIELD);
                    continue;
                }
                lastStepWallNs = System.nanoTime();
                schedLock.unlock();
                try {
                    ready = action != null ? sel.select(action, 1L) : sel.select(1L);
                } finally {
                    schedLock.lock();
                    lastStepWallNs = System.nanoTime();
                    if (me.yieldedByWatchdog && !aborted && !finished) {
                        me.yieldedByWatchdog = false;
                        waitForTurnLocked(me);
                    }
                }
                checkAbortedLocked();
                if (ready > 0 || !sel.isOpen()) {
                    return ready;
                }
                if (RewindHooks.consumeSelectorWakeup(sel)) {
                    return 0;
                }
                if (timeoutMs > 0L || hasAnyTimedWaitersLocked()) {
                    long stepNs = 1_000_000L;
                    if (timeoutMs > 0L) {
                        long rem = virtualDeadlineNs - virtualTimeNs;
                        if (rem <= 0L) {
                            return 0;
                        }
                        stepNs = Math.min(stepNs, rem);
                    }
                    me.status = ThreadStatus.BLOCKED;
                    me.hasTimeout = true;
                    me.wakeTimeNs = satAdd(virtualTimeNs, stepNs);
                    me.waitingForResource = "selector";
                    try {
                        yieldPointLocked(me, EventKind.SLEEP, "selector.sleep", loc, "", "", ScheduleCodec.KIND_YIELD);
                    } finally {
                        me.hasTimeout = false;
                        me.waitingForResource = null;
                    }
                }
            }
            return 0;
        } finally {
            schedLock.unlock();
        }
    }

    public boolean isThreadAlive(Thread target) {
        if (target == null) {
            throw new NullPointerException();
        }
        if (!active) return target.isAlive();
        schedLock.lock();
        try {
            ThreadState st = threadMap.get(target);
            if (st != null) {
                return !st.exited;
            }
            return target.isAlive();
        } finally {
            schedLock.unlock();
        }
    }

    public boolean holdsMonitor(Object obj) {
        if (obj == null) {
            throw new NullPointerException();
        }
        if (!active) return Thread.holdsLock(obj);
        schedLock.lock();
        try {
            ThreadState me = threadMap.get(Thread.currentThread());
            VirtualMonitor mon = monitors.get(obj);
            if (mon != null && me != null && mon.owner == me) {
                return true;
            }
            return Thread.holdsLock(obj);
        } finally {
            schedLock.unlock();
        }
    }

    public void wakeCfWaiter(Thread waiter) {
        if (!active || waiter == null) return;
        schedLock.lock();
        try {
            if (aborted || finished) return;
            ThreadState ts = threadMap.get(waiter);
            if (ts != null && !ts.exited && ts.status == ThreadStatus.BLOCKED
                    && "cf.wait".equals(ts.waitingForResource)) {
                ts.status = ThreadStatus.RUNNABLE;
                ts.hasTimeout = false;
                ts.waitingForResource = null;
                ts.tinyPollCount = 0;
                recordWakeupTargetLocked(ts);
                if (activeTid == ts.id) {
                    ts.turnCond.signal();
                }
            }
        } finally {
            schedLock.unlock();
        }
    }

    public boolean awaitCompletableFuture(
            java.util.concurrent.CompletableFuture<?> cf,
            boolean timed,
            long timeoutNs,
            boolean interruptible,
            String loc
    ) throws InterruptedException {
        if (!active) return cf.isDone();
        if (interruptible && Thread.interrupted()) {
            throw new InterruptedException();
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return cf.isDone();
            checkAbortedLocked();
            if (cf.isDone()) {
                return true;
            }
            if (timed && timeoutNs <= 0L) {
                me.tinyPollCount = 0;
                yieldPointLocked(me, EventKind.STEP, "cf.await.expired", loc, "", "", ScheduleCodec.KIND_YIELD);
                return cf.isDone();
            }
            if (timed && timeoutNs > 0L && shouldInjectTimeoutChaosLocked(me, "cf", loc)) {
                return false;
            }
            long deadline = timed ? satAdd(virtualTimeNs, timeoutNs) : Long.MAX_VALUE;
            long outerDeadline = (timed && timeoutNs <= 100_000L) ? Long.MAX_VALUE : deadline;
            boolean interruptedWhileWaiting = false;
            while (!cf.isDone()) {
                if (timed && virtualTimeNs >= deadline) {
                    return false;
                }
                if (interruptible && Thread.interrupted()) {
                    throw new InterruptedException();
                }
                me.status = ThreadStatus.BLOCKED;
                me.waitingForResource = "cf.wait";
                if (timed) {
                    me.hasTimeout = true;
                    long rem = Math.max(1L, deadline - virtualTimeNs);
                    me.wakeTimeNs = computeTinyPollWakeTimeLocked(me, rem, outerDeadline);
                } else {
                    me.tinyPollCount = 0;
                }
                try {
                    yieldPointLocked(me, EventKind.SYNC_BLOCK, "cf.await", loc, "", "", ScheduleCodec.KIND_YIELD);
                } finally {
                    me.hasTimeout = false;
                    me.waitingForResource = null;
                }
                if (Thread.interrupted()) {
                    if (interruptible) {
                        throw new InterruptedException();
                    }
                    interruptedWhileWaiting = true;
                }
            }
            if (interruptedWhileWaiting) {
                Thread.currentThread().interrupt();
            }
            return true;
        } finally {
            schedLock.unlock();
        }
    }

    public boolean awaitFuture(
            java.util.concurrent.Future<?> future,
            boolean timed,
            long timeoutNs,
            boolean interruptible,
            String loc
    ) throws InterruptedException {
        if (!active) return future.isDone();
        if (interruptible && Thread.interrupted()) {
            throw new InterruptedException();
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return future.isDone();
            checkAbortedLocked();
            if (future.isDone()) {
                return true;
            }
            if (timed && timeoutNs <= 0L) {
                yieldPointLocked(me, EventKind.STEP, "future.await.expired", loc, "", "", ScheduleCodec.KIND_YIELD);
                return future.isDone();
            }
            if (timed && timeoutNs > 0L && shouldInjectTimeoutChaosLocked(me, "future", loc)) {
                return false;
            }
            long deadline = timed ? satAdd(virtualTimeNs, timeoutNs) : Long.MAX_VALUE;
            boolean interruptedWhileWaiting = false;
            while (!future.isDone()) {
                if (timed && virtualTimeNs >= deadline) {
                    return false;
                }
                if (interruptible && Thread.interrupted()) {
                    throw new InterruptedException();
                }
                List<ThreadState> runnable = collectRunnableLocked();
                if (runnable.size() > 1) {
                    if (timed) {
                        me.nonSpinSteps = 0;
                        me.spinStepCount++;
                        spinSinceProgress++;
                    }
                    demoteThreadOnSpinLocked(me);
                    yieldPointLocked(me, EventKind.STEP, "future.await", loc, "", "", ScheduleCodec.KIND_YIELD);
                } else if (timed || hasAnyTimedWaitersLocked()) {
                    long stepNs = timed ? Math.max(1L, deadline - virtualTimeNs) : Long.MAX_VALUE;
                    if (hasAnyTimedWaitersLocked()) {
                        long untilWake = Math.max(1L, findMinWakeTimeLocked() - virtualTimeNs);
                        stepNs = Math.min(stepNs, untilWake);
                    }
                    me.status = ThreadStatus.BLOCKED;
                    me.waitingForResource = "future.wait";
                    me.hasTimeout = true;
                    if (timed && timeoutNs <= 100_000L) {
                        me.wakeTimeNs = computeTinyPollWakeTimeLocked(me, stepNs, Long.MAX_VALUE);
                    } else if (stepNs < Long.MAX_VALUE) {
                        me.wakeTimeNs = computeTinyPollWakeTimeLocked(me, stepNs, timed ? deadline : Long.MAX_VALUE);
                    } else {
                        me.tinyPollCount = 0;
                        me.wakeTimeNs = Long.MAX_VALUE;
                    }
                    try {
                        yieldPointLocked(me, EventKind.SYNC_BLOCK, "future.await", loc, "", "", ScheduleCodec.KIND_YIELD);
                    } finally {
                        me.hasTimeout = false;
                        me.waitingForResource = null;
                    }
                } else {
                    me.tinyPollCount = 0;
                    me.status = ThreadStatus.BLOCKED;
                    me.waitingForResource = "future.wait";
                    me.hasTimeout = false;
                    try {
                        yieldPointLocked(me, EventKind.SYNC_BLOCK, "future.await", loc, "", "", ScheduleCodec.KIND_YIELD);
                    } finally {
                        me.waitingForResource = null;
                    }
                }
                if (Thread.interrupted()) {
                    if (interruptible) {
                        throw new InterruptedException();
                    }
                    interruptedWhileWaiting = true;
                }
            }
            if (interruptedWhileWaiting) {
                Thread.currentThread().interrupt();
            }
            return true;
        } finally {
            schedLock.unlock();
        }
    }

    public long nextUserSeed() {
        if (!active) return System.nanoTime();
        schedLock.lock();
        try {
            return userRng.nextU64();
        } finally {
            schedLock.unlock();
        }
    }

    public double nextUserDouble() {
        if (!active) return Math.random();
        schedLock.lock();
        try {
            long bits = userRng.nextU64() >>> 11;
            return bits * 0x1.0p-53d;
        } finally {
            schedLock.unlock();
        }
    }

    public int nextUserInt(int bound) {
        schedLock.lock();
        try {
            return userRng.nextIntBound(bound);
        } finally {
            schedLock.unlock();
        }
    }

    public long nextUserLong() {
        schedLock.lock();
        try {
            return userRng.nextU64();
        } finally {
            schedLock.unlock();
        }
    }

    public long nextUserLongBound(long bound) {
        schedLock.lock();
        try {
            return userRng.nextBound(bound);
        } finally {
            schedLock.unlock();
        }
    }

    public long nextEntropyLong() {
        schedLock.lock();
        try {
            return entropyRng.nextU64();
        } finally {
            schedLock.unlock();
        }
    }

    public int nextEntropyInt() {
        schedLock.lock();
        try {
            return (int) entropyRng.nextU64();
        } finally {
            schedLock.unlock();
        }
    }

    public int nextEntropyIntBound(int bound) {
        if (bound <= 0) {
            throw new IllegalArgumentException("bound must be positive");
        }
        schedLock.lock();
        try {
            return entropyRng.nextIntBound(bound);
        } finally {
            schedLock.unlock();
        }
    }

    public void nextEntropyBytes(byte[] bytes) {
        if (bytes == null) {
            throw new NullPointerException();
        }
        schedLock.lock();
        try {
            for (int i = 0; i < bytes.length; ) {
                long rnd = entropyRng.nextU64();
                for (int n = Math.min(bytes.length - i, 8); n > 0; n--) {
                    bytes[i++] = (byte) rnd;
                    rnd >>= 8;
                }
            }
        } finally {
            schedLock.unlock();
        }
    }

    public int identityHashCode(Object obj) {
        if (obj == null) return 0;
        if (!active) return System.identityHashCode(obj);
        schedLock.lock();
        try {
            return identityHashes.computeIfAbsent(obj, k -> nextIdentityHash++);
        } finally {
            schedLock.unlock();
        }
    }

    public <T> void shuffleWithFsRng(List<T> list, String dirPath, String loc) {
        if (!active || !config.listdirShuffle || list == null || list.size() <= 1) {
            return;
        }
        schedLock.lock();
        try {
            if (!active || !config.listdirShuffle) return;
            for (int i = list.size() - 1; i > 0; i--) {
                int j = fsRng.nextIntBound(i + 1);
                Collections.swap(list, i, j);
            }
            ThreadState me = threadMap.get(Thread.currentThread());
            String tid = me != null ? me.tid : "T" + activeTid;
            emitEventLocked(step, tid, EventKind.RANDOM, "fs.listdir_shuffle",
                    loc != null ? loc : "", dirPath != null ? dirPath : "", "count=" + list.size());
        } finally {
            schedLock.unlock();
        }
    }

    private void initHermeticAllowedRoots() {
        hermeticAllowedRoots.clear();
        Path projectRoot = config.projectRoot != null
                ? config.projectRoot
                : Path.of("").toAbsolutePath();
        addAllowedRoot(projectRoot);
        addAllowedRoot(Path.of("").toAbsolutePath());
        if (config.runDir != null) {
            addAllowedRoot(config.runDir);
        }
        String tmpDir = System.getProperty("java.io.tmpdir");
        if (tmpDir != null && !tmpDir.isBlank()) {
            addAllowedRoot(Path.of(tmpDir));
        }
        addAllowedRoot(Path.of("/tmp"));
        addAllowedRoot(Path.of("/private/tmp"));
    }

    private void addAllowedRoot(Path root) {
        Path canonical = canonicalizePath(root);
        if (canonical != null && !hermeticAllowedRoots.contains(canonical)) {
            hermeticAllowedRoots.add(canonical);
        }
    }

    static Path canonicalizePath(Path p) {
        if (p == null) {
            return null;
        }
        Path abs = p.toAbsolutePath().normalize();
        if (Files.exists(abs, LinkOption.NOFOLLOW_LINKS) || Files.exists(abs)) {
            try {
                return abs.toRealPath();
            } catch (IOException ignored) {
                // Fall through to deepest existing ancestor
            }
        }
        Deque<Path> remainder = new ArrayDeque<>();
        Path cur = abs;
        while (cur != null && !Files.exists(cur)) {
            Path name = cur.getFileName();
            if (name != null) {
                remainder.addFirst(name);
            }
            cur = cur.getParent();
        }
        Path resolvedBase;
        if (cur != null) {
            try {
                resolvedBase = cur.toRealPath();
            } catch (IOException ignored) {
                resolvedBase = cur;
            }
        } else {
            resolvedBase = abs.getRoot() != null ? abs.getRoot() : Path.of("/");
        }
        Path out = resolvedBase;
        for (Path part : remainder) {
            out = out.resolve(part);
        }
        return out.normalize();
    }

    private boolean isAllowedHermeticPath(Path canonical) {
        for (Path root : hermeticAllowedRoots) {
            if (canonical.startsWith(root)) {
                return true;
            }
        }
        return false;
    }

    private static String extractUserCallerLoc() {
        StackTraceElement[] stack = Thread.currentThread().getStackTrace();
        for (StackTraceElement el : stack) {
            String cls = el.getClassName();
            if (cls == null
                    || cls.startsWith("java.lang.Thread")
                    || cls.startsWith("dev.rewind.rt.")
                    || cls.startsWith("java.io.")
                    || cls.startsWith("java.nio.")) {
                continue;
            }
            String file = el.getFileName() != null ? el.getFileName() : cls;
            int line = el.getLineNumber();
            return line > 0 ? file + ":" + line : file;
        }
        return "";
    }

    public void auditFsAccess(String op, Path path, String loc) {
        if (!active || !hermeticFsActive || path == null) {
            return;
        }
        Path canonical = canonicalizePath(path);
        if (canonical == null || isAllowedHermeticPath(canonical)) {
            return;
        }
        String effectiveLoc = (loc != null && !loc.isEmpty()) ? loc : extractUserCallerLoc();
        schedLock.lock();
        try {
            if (!active || !hermeticFsActive) {
                return;
            }
            ThreadState me = threadMap.get(Thread.currentThread());
            String tid = me != null ? me.tid : "T" + activeTid;
            emitEventLocked(step, tid, EventKind.EXTERNAL_IO, op, effectiveLoc, "fs", "path=" + canonical);
        } finally {
            schedLock.unlock();
        }
        if (config.failOnUnhermeticFs) {
            throw new SecurityException("rewind: unhermetic filesystem " + op
                    + " outside workspace/temp: " + canonical);
        }
    }

    public void recordTestOrderShuffle(long orderSeed) {
        if (!active) return;
        schedLock.lock();
        try {
            if (!active) return;
            emitEventLocked(step, "T0", EventKind.RANDOM, "test.order_shuffle",
                    "", "", "seed=" + Long.toUnsignedString(orderSeed));
        } finally {
            schedLock.unlock();
        }
    }

    public void recordStateLeak(String res, String diffSummary) {
        if (!active) return;
        schedLock.lock();
        try {
            if (!active) return;
            emitEventLocked(step, "T0", EventKind.STEP, "state.leak",
                    "", res != null ? res : "", diffSummary != null ? diffSummary : "");
        } finally {
            schedLock.unlock();
        }
    }

    boolean isManagedThreadExited(Thread t) {
        if (t == null) return false;
        schedLock.lock();
        try {
            ThreadState ts = threadMap.get(t);
            return ts != null && ts.exited;
        } finally {
            schedLock.unlock();
        }
    }

    void collectLiveNonDaemonManagedThreads(Map<Long, String> out) {
        schedLock.lock();
        try {
            for (ThreadState ts : threadsById.values()) {
                if (!ts.exited && ts.javaThread != null && !ts.javaThread.isDaemon()) {
                    String name = ts.javaThread.getName();
                    if ((name == null || !name.startsWith("rewind-"))
                            && !isJvmInternalThread(name)
                            && !RewindExecutor.isIdleWorker(ts.javaThread)) {
                        out.putIfAbsent(ts.javaThread.getId(), name != null ? name : "");
                    }
                }
            }
        } finally {
            schedLock.unlock();
        }
    }

    public boolean isTcpPartialReadEnabled() {
        return active && faultTcpPartialRead;
    }

    public int choosePartialReadCap(int len, String loc) {
        if (!active || !faultTcpPartialRead || len <= 1) {
            return len;
        }
        schedLock.lock();
        try {
            if (!active || !faultTcpPartialRead) {
                return len;
            }
            int cap;
            if (userRng.nextIntBound(2) == 0) {
                cap = 1;
            } else {
                int maxSpan = Math.min(len - 1, 8);
                cap = 1 + userRng.nextIntBound(maxSpan);
            }
            ThreadState me = threadMap.get(Thread.currentThread());
            String tid = me != null ? me.tid : "T" + activeTid;
            emitEventLocked(step, tid, EventKind.EXTERNAL_IO, "socket.partial_read",
                    loc != null ? loc : "", "net", "requested=" + len + " cap=" + cap);
            return cap;
        } finally {
            schedLock.unlock();
        }
    }

    public void onHardcodedPortBind(String loc, SocketAddress addr, int port) throws IOException {
        if (!active || !externalIoActive) return;
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            String tid = me != null ? me.tid : "T" + activeTid;
            checkAbortedLocked();
            String detail = "addr=" + addr + " hardcoded_port=" + port;
            emitEventLocked(step, tid, EventKind.EXTERNAL_IO, "socket.bind",
                    loc != null ? loc : "", "net", detail);
            if (config.failOnExternalIo) {
                throw new IOException("rewind: unexpected external network I/O hardcoded bind port "
                        + port + " at " + loc + " (" + addr + ")");
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void onNetworkIo(String op, String loc, String detail) throws IOException {
        if (!active || !externalIoActive) return;
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            String tid = me != null ? me.tid : "T" + activeTid;
            checkAbortedLocked();
            emitEventLocked(step, tid, EventKind.EXTERNAL_IO, op, loc, "", detail);

            if (config.failOnExternalIo) {
                throw new IOException("rewind: unexpected external network I/O at " + loc
                        + (detail != null && !detail.isEmpty() ? " (" + detail + ")" : ""));
            }
            if (faultNetLatency) {
                injectLatencyLocked(me, op + ".latency", loc);
            }
            if (faultNetError && userRng.nextIntBound(100) < 40) {
                throw new java.net.SocketTimeoutException("rewind injected network fault");
            }
        } finally {
            schedLock.unlock();
        }
    }

    private static final class PsEntry {
        final long pid;
        final long pgid;
        final String comm;

        PsEntry(long pid, long pgid, String comm) {
            this.pid = pid;
            this.pgid = pgid;
            this.comm = comm;
        }
    }

    private static List<PsEntry> queryPsEntries() {
        List<PsEntry> entries = new ArrayList<>();
        Process proc = null;
        try {
            ProcessBuilder pb = new ProcessBuilder("ps", "-eo", "pid=,ppid=,pgid=,comm=");
            pb.redirectErrorStream(true);
            proc = pb.start();
            try (BufferedReader reader = new BufferedReader(
                    new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {
                String line;
                while ((line = reader.readLine()) != null) {
                    String trimmed = line.trim();
                    if (trimmed.isEmpty()) continue;
                    String[] parts = trimmed.split("\\s+", 4);
                    if (parts.length < 3) continue;
                    try {
                        long pid = Long.parseLong(parts[0]);
                        // parts[1] is ppid
                        long pgid = Long.parseLong(parts[2]);
                        String comm = parts.length >= 4 ? parts[3] : "";
                        entries.add(new PsEntry(pid, pgid, comm));
                    } catch (NumberFormatException ignored) {
                    }
                }
            }
            proc.waitFor(2L, TimeUnit.SECONDS);
        } catch (Throwable ignored) {
            // Best-effort POSIX ps scan; fall back gracefully if unavailable
        } finally {
            if (proc != null && proc.isAlive()) {
                proc.destroyForcibly();
            }
        }
        return entries;
    }

    private void ensurePreSpawnProcessSnapshot() {
        if (preSpawnSnapshotTaken) {
            return;
        }
        synchronized (processSnapshotLock) {
            if (preSpawnSnapshotTaken) {
                return;
            }
            long selfPid = ProcessHandle.current().pid();
            List<PsEntry> entries = queryPsEntries();
            long detectedPgid = -1L;
            for (PsEntry e : entries) {
                if (e.pid == selfPid) {
                    detectedPgid = e.pgid;
                    break;
                }
            }
            this.ourPgid = detectedPgid;
            if (detectedPgid > 0L) {
                for (PsEntry e : entries) {
                    if (e.pgid == detectedPgid) {
                        preSpawnPids.add(e.pid);
                    }
                }
            }
            preSpawnPids.add(selfPid);
            preSpawnSnapshotTaken = true;
        }
    }

    private Map<Long, String> scanNewPgidProcesses() {
        if (!preSpawnSnapshotTaken || ourPgid <= 0L) {
            return Collections.emptyMap();
        }
        long selfPid = ProcessHandle.current().pid();
        List<PsEntry> entries = queryPsEntries();
        Map<Long, String> found = new LinkedHashMap<>();
        for (PsEntry e : entries) {
            if (e.pgid == ourPgid && e.pid != selfPid && !preSpawnPids.contains(e.pid)) {
                found.put(e.pid, e.comm);
            }
        }
        return found;
    }

    public void onSubprocessBefore(String op, String loc, String cmd) throws IOException {
        if (!active || (!externalIoActive && !config.detectSubprocess)) return;
        if (config.detectSubprocess && !preSpawnSnapshotTaken) {
            ensurePreSpawnProcessSnapshot();
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            String tid = me != null ? me.tid : "T" + activeTid;
            checkAbortedLocked();
            emitEventLocked(step, tid, EventKind.EXTERNAL_IO, op, loc, "", cmd);

            if (config.failOnExternalIo) {
                throw new IOException("rewind: unexpected subprocess spawn at " + loc
                        + (cmd != null && !cmd.isEmpty() ? " (" + cmd + ")" : ""));
            }
            if (faultProcLatency) {
                injectLatencyLocked(me, op + ".latency", loc);
            }
            if (faultProcError && userRng.nextIntBound(100) < 40) {
                throw new IOException("rewind injected subprocess fault");
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void trackSubprocess(Process proc, String loc, String cmd) {
        if (proc == null || !active || (!config.detectExternalIo && !config.detectSubprocess)) return;
        schedLock.lock();
        try {
            if (!finished) {
                trackedProcesses.add(new TrackedProcess(proc, loc, cmd));
            }
        } finally {
            schedLock.unlock();
        }
    }

    private void injectLatencyLocked(ThreadState me, String op, String loc) {
        long jitterMs = 10L + userRng.nextIntBound(241); // 10..250 ms
        long jitterNs = jitterMs * 1_000_000L;
        if (me != null) {
            me.status = ThreadStatus.BLOCKED;
            me.hasTimeout = true;
            me.wakeTimeNs = satAdd(virtualTimeNs, jitterNs);
            me.waitingForResource = null;
            yieldPointLocked(me, EventKind.SLEEP, op, loc, "delta_ns=" + jitterNs, "latency_ms=" + jitterMs, ScheduleCodec.KIND_YIELD);
            me.hasTimeout = false;
        } else {
            advanceVirtualClockLocked(jitterNs);
            emitEventLocked(step, "T" + activeTid, EventKind.CLOCK_JUMP, "advance", loc,
                    "delta_ns=" + jitterNs, "vtime_ns=" + virtualTimeNs);
        }
    }

    private void demoteThreadOnSpinLocked(ThreadState me) {
        if ((config.strategy == Strategy.PCT
                || config.strategy == Strategy.PCT_SYNC
                || config.strategy == Strategy.WAKEUP
                || config.strategy == Strategy.CONFLICT
                || config.strategy == Strategy.STARVE)
                && me.clinitDepth == 0) {
            lowestBand -= 1L;
            me.pctBand = lowestBand;
            me.pctSubprio = 0L;
            me.consecutiveSteps = 0;
            me.consecutiveSyncSteps = 0;
            wakeupQueue.remove(me.id);
            wakeupDeferRemaining = 0;
        }
    }

    private boolean isInReplayPrefixLocked() {
        return config.mode == Mode.REPLAY
                || (config.mode == Mode.FORK && config.forkFromStep != null && step <= config.forkFromStep);
    }

    private void recordWakeupTargetLocked(ThreadState target) {
        if (target == null || target.exited || target.status != ThreadStatus.RUNNABLE) {
            return;
        }
        wakeupQueue.remove(target.id);
        wakeupQueue.addFirst(target.id);
    }

    private void recordWakeupTargetsLocked(List<ThreadState> targets) {
        if (targets == null || targets.isEmpty()) {
            return;
        }
        List<ThreadState> eligible = new ArrayList<>(targets.size());
        for (ThreadState ts : targets) {
            if (ts != null && !ts.exited && ts.status == ThreadStatus.RUNNABLE) {
                eligible.add(ts);
            }
        }
        if (eligible.isEmpty()) {
            return;
        }
        if (eligible.size() == 1) {
            recordWakeupTargetLocked(eligible.get(0));
            return;
        }
        if (config.strategy == Strategy.WAKEUP && !isInReplayPrefixLocked() && strategyRng != null) {
            for (int i = eligible.size() - 1; i > 0; i--) {
                int j = strategyRng.nextIntBound(i + 1);
                ThreadState tmp = eligible.get(i);
                eligible.set(i, eligible.get(j));
                eligible.set(j, tmp);
            }
        }
        for (int i = eligible.size() - 1; i >= 0; i--) {
            recordWakeupTargetLocked(eligible.get(i));
        }
    }

    static boolean isSyncOrSharedMemYield(EventKind kind, String op) {
        if (kind == EventKind.SYNC_TRY
                || kind == EventKind.SYNC_BLOCK
                || kind == EventKind.SYNC_ACQUIRE
                || kind == EventKind.SYNC_RELEASE
                || kind == EventKind.MEM_WRITE
                || kind == EventKind.MEM_READ
                || kind == EventKind.THREAD_CREATE) {
            return true;
        }
        if (kind == EventKind.STEP && op != null) {
            return "cond.signal".equals(op)
                    || "cond.signalAll".equals(op)
                    || "object.notify".equals(op)
                    || "object.notifyAll".equals(op)
                    || "unpark".equals(op)
                    || "thread.join.external".equals(op)
                    || "thread.join.unstarted".equals(op)
                    || "park.permit".equals(op)
                    || "park.expired".equals(op)
                    || "park.interrupted".equals(op)
                    || "cond.await.expired".equals(op)
                    || "cf.await.expired".equals(op)
                    || "future.await.expired".equals(op)
                    || "chaos.spurious_wakeup".equals(op)
                    || "chaos.timeout".equals(op)
                    || "chaos.interrupt".equals(op);
        }
        return false;
    }

    private void yieldPointLocked(
            ThreadState me,
            EventKind kind,
            String op,
            String loc,
            String res,
            String detail,
            byte defaultDecisionKind
    ) {
        yieldPointLocked(me, kind, op, loc, res, detail, defaultDecisionKind, false);
    }

    private void yieldPointLocked(
            ThreadState me,
            EventKind kind,
            String op,
            String loc,
            String res,
            String detail,
            byte defaultDecisionKind,
            boolean releasedSyncResource
    ) {
        step++;
        if (step > config.maxSteps) {
            FailureInfo info = new FailureInfo();
            info.kind = "timeout";
            info.message = "max_steps exceeded (" + config.maxSteps + ")";
            info.step = step;
            info.thread = me.tid;
            emitEventLocked(step, me.tid, EventKind.TIMEOUT, "max_steps", loc, "", info.message);
            abortLocked("timeout", info);
            throw new RewindAbortError("timeout", info.message);
        }

        boolean syncStepEvent = isSyncOrSharedMemYield(kind, op);
        boolean isSyncYield = syncStepEvent || releasedSyncResource;
        if (syncStepEvent) {
            syncStep++;
        }

        emitEventLocked(step, me.tid, kind, op, loc, res, detail);

        if ((kind == EventKind.MEM_WRITE && liveThreadCount > 1)
                || kind == EventKind.THREAD_CREATE
                || kind == EventKind.EXTERNAL_IO
                || (kind == EventKind.STEP && ("cond.signal".equals(op)
                || "cond.signalAll".equals(op)
                || "object.notify".equals(op)
                || "object.notifyAll".equals(op)
                || "unpark".equals(op)))) {
            me.tinyPollCount = 0;
        }

        boolean isSpinOp = kind == EventKind.STEP
                && ("thread.yield".equals(op)
                || "thread.onSpinWait".equals(op)
                || "future.await".equals(op)
                || "selector.yield".equals(op)
                || "socket.accept.yield".equals(op)
                || "clock.poll.yield".equals(op));
        boolean isAtomicRead = kind == EventKind.MEM_READ && op != null && op.startsWith("atomic.");
        if (me.status == ThreadStatus.BLOCKED) {
            me.consecutiveSteps = 0;
            me.consecutiveSyncSteps = 0;
            me.spinStepCount = 0;
            me.nonSpinSteps = 0;
            spinSinceProgress = 0;
            consecutiveClockPolls = 0;
            wakeupQueue.remove(me.id);
        } else {
            if (isSpinOp) {
                wakeupQueue.remove(me.id);
            }
            if (kind == EventKind.THREAD_CREATE
                    || kind == EventKind.SYNC_ACQUIRE
                    || kind == EventKind.SYNC_RELEASE
                    || kind == EventKind.SLEEP
                    || kind == EventKind.EXTERNAL_IO) {
                me.spinStepCount = 0;
                me.nonSpinSteps = 0;
                spinSinceProgress = 0;
                consecutiveClockPolls = 0;
            } else if (isSpinOp) {
                me.nonSpinSteps = 0;
            } else if (isAtomicRead) {
                me.nonSpinSteps = 0;
            } else if (kind == EventKind.STEP || kind == EventKind.MEM_READ || kind == EventKind.MEM_WRITE) {
                me.nonSpinSteps++;
                if (me.nonSpinSteps >= 8) {
                    me.spinStepCount = 0;
                    consecutiveClockPolls = 0;
                }
            }
            me.consecutiveSteps++;
            if (isSyncYield) {
                me.consecutiveSyncSteps++;
            }
            if ((config.strategy == Strategy.PCT
                    || config.strategy == Strategy.CONFLICT
                    || config.strategy == Strategy.STARVE)
                    && me.clinitDepth == 0
                    && me.consecutiveSteps >= 64
                    && collectRunnableLocked().size() > 1) {
                me.consecutiveSteps = 0;
                lowestBand -= 1L;
                me.pctBand = lowestBand;
                me.pctSubprio = 0L;
            } else if (config.strategy == Strategy.PCT_SYNC
                    && isSyncYield
                    && me.clinitDepth == 0
                    && me.consecutiveSyncSteps >= 64
                    && collectRunnableLocked().size() > 1) {
                me.consecutiveSyncSteps = 0;
                lowestBand -= 1L;
                me.pctBand = lowestBand;
                me.pctSubprio = 0L;
            } else if (config.strategy == Strategy.WAKEUP
                    && me.clinitDepth == 0
                    && me.consecutiveSteps >= 64
                    && collectRunnableLocked().size() > 1) {
                me.consecutiveSteps = 0;
                wakeupQueue.remove(me.id);
                wakeupDeferRemaining = 0;
                lowestBand -= 1L;
                me.pctBand = lowestBand;
                me.pctSubprio = 0L;
            }
        }

        boolean isHandoff = pendingWakeupHandoff;
        pendingWakeupHandoff = false;
        ThreadState chosen = selectAndRecordDecisionLocked(defaultDecisionKind, isSyncYield, isHandoff, loc, res);
        if (chosen != me) {
            me.consecutiveSteps = 0;
            me.consecutiveSyncSteps = 0;
        }
        activeTid = chosen.id;
        activeJavaThread = chosen.javaThread;
        activeThreadState = chosen;
        lastStepWallNs = System.nanoTime();
        if (chosen != me) {
            chosen.turnCond.signal();
        }

        waitForTurnLocked(me);
    }

    private void waitForTurnLocked(ThreadState me) {
        boolean wasInterrupted = false;
        while ((activeTid != me.id || me.status != ThreadStatus.RUNNABLE) && !aborted && !finished) {
            me.waitingInScheduler = true;
            try {
                me.turnCond.await();
            } catch (InterruptedException e) {
                if (aborted || finished) {
                    break;
                }
                wasInterrupted = true;
            } finally {
                me.waitingInScheduler = false;
            }
        }
        if (wasInterrupted && !aborted && !finished) {
            Thread.currentThread().interrupt();
        }
        checkAbortedLocked();
        activeJavaThread = Thread.currentThread();
        activeThreadState = me;
        lastStepWallNs = System.nanoTime();
    }

    private void scheduleNextOnExitLocked(ThreadState exiting) {
        List<ThreadState> runnable = collectRunnableLocked();
        if (runnable.isEmpty() && !hasAnyTimedWaitersLocked()) {
            // Check if any non-exited threads remain (deadlock!)
            if (hasAnyLiveThreadsLocked()) {
                detectAndAbortDeadlockLocked(exiting.tid);
            }
            return;
        }
        step++;
        boolean isHandoff = pendingWakeupHandoff;
        pendingWakeupHandoff = false;
        ThreadState chosen = selectAndRecordDecisionLocked(ScheduleCodec.KIND_THREAD_EXIT, true, isHandoff);
        activeTid = chosen.id;
        activeJavaThread = chosen.javaThread;
        activeThreadState = chosen;
        lastStepWallNs = System.nanoTime();
        chosen.turnCond.signal();
    }

    private ThreadState selectAndRecordDecisionLocked(byte defaultDecisionKind, boolean isSyncYield, boolean isHandoff) {
        return selectAndRecordDecisionLocked(defaultDecisionKind, isSyncYield, isHandoff, "", "");
    }

    private ThreadState selectAndRecordDecisionLocked(
            byte defaultDecisionKind,
            boolean isSyncYield,
            boolean isHandoff,
            String eventLoc,
            String eventRes
    ) {
        // Handle FORK transition right before step K + 1
        if (config.mode == Mode.FORK && !forkSwitched && config.forkFromStep != null && step > config.forkFromStep) {
            forkSwitched = true;
            schedRng = new SplitMix64(config.seed ^ SplitMix64.SCHED_XOR);
            strategyRng = new SplitMix64(config.seed ^ 0x524557494E445354L);
            userRng = new SplitMix64(config.seed ^ SplitMix64.USER_XOR);
            clockRng = new SplitMix64(config.seed ^ 0x524557494E44434CL);
            wallChaosRng = new SplitMix64(config.seed ^ 0x524557494E445743L);
            fsRng = new SplitMix64(config.seed ^ 0x524557494E444653L);
            gcRng = new SplitMix64(config.seed ^ 0x524557494E444743L);
            entropyRng = new SplitMix64(config.seed ^ 0x524557494E44454EL);
            spuriousWakeupRng = new SplitMix64(config.seed ^ 0x524557494E445357L);
            staleReadRng = new SplitMix64(config.seed ^ 0x524557494E445352L);
            timeoutChaosRng = new SplitMix64(config.seed ^ 0x524557494E44544FL);
            interruptChaosRng = new SplitMix64(config.seed ^ 0x524557494E44494EL);
            starveVictimTid = -1;
            starveStepsRemaining = 0;
            pctInitialized = false;
            conflictInitialized = false;
            forkBaseSyncStep = isSyncYield ? Math.max(0L, syncStep - 1L) : syncStep;
            wakeupQueue.clear();
            wakeupDeferRemaining = 0;
            for (ThreadState ts : threadsById.values()) {
                if (!ts.exited) {
                    ts.pctBand = 0L;
                    ts.pctSubprio = schedRng.nextU64();
                }
            }
        }

        boolean inReplayPrefix = config.mode == Mode.REPLAY
                || (config.mode == Mode.FORK && config.forkFromStep != null && step <= config.forkFromStep);

        if (inReplayPrefix) {
            int idx = (int) (step - 1);
            if (idx >= parentSchedule.records.size()) {
                if (collectRunnableLocked().isEmpty() && !hasAnyTimedWaitersLocked()) {
                    detectAndAbortDeadlockLocked("T" + activeTid);
                    throw new RewindAbortError("deadlock", abortFailure.message);
                }
                FailureInfo info = new FailureInfo();
                info.kind = "divergence";
                info.message = "replay schedule exhausted at step " + step;
                info.step = step;
                info.divStep = step;
                info.divExpected = "end_of_schedule";
                info.divActual = "step=" + step;
                abortLocked("divergence", info);
                throw new RewindAbortError("divergence", info.message);
            }
            StepRecord rec = parentSchedule.records.get(idx);
            long deltaNs = 0L;
            if (rec.decisionKind == ScheduleCodec.KIND_CLOCK_JUMP) {
                deltaNs = rec.clockAdvanceNs;
                advanceVirtualClockLocked(deltaNs);
                emitEventLocked(step, "T" + activeTid, EventKind.CLOCK_JUMP, "advance", "",
                        "delta_ns=" + deltaNs, "vtime_ns=" + virtualTimeNs);
            }
            ThreadState target = threadsById.get(rec.threadId);
            if (target == null || target.status != ThreadStatus.RUNNABLE) {
                FailureInfo info = new FailureInfo();
                info.kind = "divergence";
                info.message = "divergence at step " + step + ": expected T" + rec.threadId + " runnable";
                info.step = step;
                info.divStep = step;
                info.divExpected = "T" + rec.threadId + " runnable";
                info.divActual = target == null ? "missing" : target.status.name();
                abortLocked("divergence", info);
                throw new RewindAbortError("divergence", info.message);
            }
            writeScheduleRecord(target.id, rec.decisionKind, deltaNs);
            return target;
        }

        byte decisionKind = defaultDecisionKind;
        long deltaNs = 0L;

        List<ThreadState> runnable = collectRunnableLocked();
        if (runnable.isEmpty()) {
            if (hasAnyTimedWaitersLocked()) {
                long minWake = findMinWakeTimeLocked();
                deltaNs = Math.max(0L, minWake - virtualTimeNs);
                advanceVirtualClockLocked(deltaNs);
                decisionKind = ScheduleCodec.KIND_CLOCK_JUMP;
                emitEventLocked(step, "T" + activeTid, EventKind.CLOCK_JUMP, "advance", "",
                        "delta_ns=" + deltaNs, "vtime_ns=" + virtualTimeNs);
                runnable = collectRunnableLocked();
            }
        } else if (spinSinceProgress >= 32
                && liveThreadCount > 1
                && hasAnyTimedWaitersLocked()
                && allThreadsSpinningLocked(runnable)) {
            spinSinceProgress = 0;
            consecutiveClockPolls = 0;
            for (ThreadState ts : runnable) {
                ts.spinStepCount = 0;
            }
            long minWake = findMinWakeTimeLocked();
            deltaNs = Math.min(Math.max(0L, minWake - virtualTimeNs), 10_000_000L);
            advanceVirtualClockLocked(deltaNs);
            decisionKind = ScheduleCodec.KIND_CLOCK_JUMP;
            emitEventLocked(step, "T" + activeTid, EventKind.CLOCK_JUMP, "advance", "",
                    "delta_ns=" + deltaNs, "vtime_ns=" + virtualTimeNs);
            runnable = collectRunnableLocked();
        }

        if (runnable.isEmpty()) {
            detectAndAbortDeadlockLocked("T" + activeTid);
            throw new RewindAbortError("deadlock", abortFailure.message);
        }

        ThreadState activeState = threadsById.get(activeTid);
        ThreadState chosen;
        if (activeState != null && activeState.clinitDepth > 0 && activeState.status == ThreadStatus.RUNNABLE) {
            chosen = activeState;
        } else if (config.strategy == Strategy.RANDOM) {
            if (runnable.size() == 1) {
                chosen = runnable.get(0);
            } else {
                chosen = runnable.get(schedRng.nextIntBound(runnable.size()));
            }
        } else if (config.strategy == Strategy.WAKEUP) {
            chosen = selectWakeupLocked(runnable, activeState, isHandoff);
        } else if (config.strategy == Strategy.PCT_SYNC) {
            chosen = selectPctSyncLocked(runnable, isSyncYield);
        } else if (config.strategy == Strategy.CONFLICT) {
            chosen = selectConflictLocked(runnable, eventLoc, eventRes);
        } else if (config.strategy == Strategy.STARVE) {
            chosen = selectStarveLocked(runnable);
        } else {
            chosen = selectPctLocked(runnable);
        }

        writeScheduleRecord(chosen.id, decisionKind, deltaNs);
        return chosen;
    }

    private void initPctIfNeededLocked(boolean syncFocused) {
        if (pctInitialized) {
            return;
        }
        pctInitialized = true;
        long base = syncFocused
                ? ((config.mode == Mode.FORK && config.forkFromStep != null) ? forkBaseSyncStep : 0L)
                : ((config.mode == Mode.FORK && config.forkFromStep != null) ? config.forkFromStep : 0L);
        long h;
        if (config.pctHorizon != null && config.pctHorizon > 0L) {
            h = Math.max(1L, Math.min(config.maxSteps, config.pctHorizon));
        } else {
            long[] horizons = syncFocused
                    ? new long[]{16L, 32L, 64L, 128L, 256L, 512L}
                    : new long[]{64L, 256L, 1024L, 4096L, Math.min(config.maxSteps, 16384L)};
            int hIdx = schedRng.nextIntBound(horizons.length);
            h = Math.min(config.maxSteps, horizons[hIdx]);
            if (h < 4L) h = 4L;
        }
        int numCp = Math.max(0, config.depth - 1);
        changePoints = new long[numCp];
        for (int i = 0; i < numCp; i++) {
            changePoints[i] = base + 1L + schedRng.nextBound(h);
        }
        Arrays.sort(changePoints);
        lowestBand = 0L;
        cpCursor = 0;
    }

    private static String normalizeConflictKey(String s) {
        if (s == null || s.isEmpty()) {
            return "";
        }
        return s.replace('/', '.').replace('#', '.');
    }

    private boolean matchesConflictSiteLocked(String eventLoc, String eventRes) {
        if (config.conflictSites != null && !config.conflictSites.isEmpty()) {
            if (eventRes != null && !eventRes.isEmpty()) {
                if (config.conflictSites.contains(eventRes)
                        || normalizedConflictSites.contains(normalizeConflictKey(eventRes))) {
                    return true;
                }
            }
            if (eventLoc != null && !eventLoc.isEmpty()) {
                if (config.conflictSites.contains(eventLoc)
                        || normalizedConflictSites.contains(normalizeConflictKey(eventLoc))) {
                    return true;
                }
            }
        }
        if (eventRes != null && !eventRes.isEmpty()) {
            return dynamicConflictResources.contains(eventRes)
                    || dynamicConflictResources.contains(normalizeConflictKey(eventRes));
        }
        return false;
    }

    private ThreadState selectConflictLocked(List<ThreadState> runnable, String eventLoc, String eventRes) {
        initPctIfNeededLocked(false);
        if (!conflictInitialized) {
            conflictInitialized = true;
            conflictBudgetRemaining = Math.max(1, config.depth - 1);
            conflictSkipRemaining = (config.seed == 0L ? 0 : strategyRng.nextIntBound(3));
        }

        if (runnable.size() > 1 && conflictBudgetRemaining > 0 && matchesConflictSiteLocked(eventLoc, eventRes)) {
            if (conflictSkipRemaining > 0) {
                conflictSkipRemaining--;
            } else {
                ThreadState top = maxPctThread(runnable);
                lowestBand -= 1L;
                top.pctBand = lowestBand;
                top.pctSubprio = 0L;
                conflictBudgetRemaining--;
                conflictSkipRemaining = strategyRng.nextIntBound(3);
            }
        }

        boolean usePctFallback = (config.conflictSites == null || config.conflictSites.isEmpty())
                || (config.pctHorizon != null && step > config.pctHorizon)
                || (config.pctHorizon == null && step > 4096L);
        if (usePctFallback) {
            while (cpCursor < changePoints.length && changePoints[cpCursor] <= step) {
                ThreadState top = maxPctThread(runnable);
                lowestBand -= 1L;
                top.pctBand = lowestBand;
                top.pctSubprio = 0L;
                cpCursor++;
            }
        }

        return maxPctThread(runnable);
    }

    private ThreadState selectPctLocked(List<ThreadState> runnable) {
        initPctIfNeededLocked(false);

        while (cpCursor < changePoints.length && changePoints[cpCursor] <= step) {
            ThreadState top = maxPctThread(runnable);
            lowestBand -= 1L;
            top.pctBand = lowestBand;
            top.pctSubprio = 0L;
            cpCursor++;
        }
        return maxPctThread(runnable);
    }

    private ThreadState selectStarveLocked(List<ThreadState> runnable) {
        initPctIfNeededLocked(false);
        if (runnable.size() <= 1) {
            starveStepsRemaining = 0;
            while (cpCursor < changePoints.length && changePoints[cpCursor] <= step) {
                ThreadState top = runnable.get(0);
                lowestBand -= 1L;
                top.pctBand = lowestBand;
                top.pctSubprio = 0L;
                cpCursor++;
            }
            return runnable.get(0);
        }
        boolean victimRunnable = false;
        if (starveStepsRemaining > 0 && starveVictimTid >= 0) {
            for (ThreadState ts : runnable) {
                if (ts.id == starveVictimTid) {
                    victimRunnable = true;
                    break;
                }
            }
        }
        if (!victimRunnable) {
            int prevVictimTid = starveVictimTid;
            List<ThreadState> candidates = new ArrayList<>(runnable.size());
            for (ThreadState ts : runnable) {
                if (ts.id != prevVictimTid) {
                    candidates.add(ts);
                }
            }
            List<ThreadState> pool = candidates.isEmpty() ? runnable : candidates;
            ThreadState victim = pool.get(strategyRng.nextIntBound(pool.size()));
            starveVictimTid = victim.id;
            starveStepsRemaining = 16 + strategyRng.nextIntBound(49);
        }
        List<ThreadState> nonVictims = new ArrayList<>(runnable.size() - 1);
        for (ThreadState ts : runnable) {
            if (ts.id != starveVictimTid) {
                nonVictims.add(ts);
            }
        }
        starveStepsRemaining--;
        List<ThreadState> targetPool = nonVictims.isEmpty() ? runnable : nonVictims;
        while (cpCursor < changePoints.length && changePoints[cpCursor] <= step) {
            ThreadState top = maxPctThread(targetPool);
            lowestBand -= 1L;
            top.pctBand = lowestBand;
            top.pctSubprio = 0L;
            cpCursor++;
        }
        return maxPctThread(targetPool);
    }

    private ThreadState selectPctSyncLocked(List<ThreadState> runnable, boolean isSyncYield) {
        initPctIfNeededLocked(true);

        if (isSyncYield) {
            while (cpCursor < changePoints.length && changePoints[cpCursor] <= syncStep) {
                ThreadState top = maxPctThread(runnable);
                lowestBand -= 1L;
                top.pctBand = lowestBand;
                top.pctSubprio = 0L;
                cpCursor++;
            }
        }
        return maxPctThread(runnable);
    }

    private void pruneWakeupQueueLocked() {
        Iterator<Integer> it = wakeupQueue.iterator();
        while (it.hasNext()) {
            ThreadState ts = threadsById.get(it.next());
            if (ts == null || ts.exited || ts.status != ThreadStatus.RUNNABLE) {
                it.remove();
            }
        }
    }

    private ThreadState selectWakeupLocked(List<ThreadState> runnable, ThreadState activeState, boolean isHandoff) {
        initPctIfNeededLocked(false);
        while (cpCursor < changePoints.length && changePoints[cpCursor] <= step) {
            ThreadState top = maxPctThread(runnable);
            lowestBand -= 1L;
            top.pctBand = lowestBand;
            top.pctSubprio = 0L;
            cpCursor++;
        }

        pruneWakeupQueueLocked();

        if (runnable.size() == 1) {
            ThreadState sole = runnable.get(0);
            if (sole != activeState) {
                wakeupDeferRemaining = 0;
            }
            return sole;
        }

        ThreadState preferred = null;
        ThreadState preferredOther = null;
        for (Integer id : wakeupQueue) {
            ThreadState cand = threadsById.get(id);
            if (cand != null && !cand.exited && cand.status == ThreadStatus.RUNNABLE) {
                if (preferred == null) {
                    preferred = cand;
                }
                if (cand != activeState && preferredOther == null) {
                    preferredOther = cand;
                }
                if (preferred != null && preferredOther != null) {
                    break;
                }
            }
        }

        if (isHandoff && preferredOther != null) {
            if (activeState != null && !activeState.exited && activeState.status == ThreadStatus.RUNNABLE) {
                if (config.seed == 0L) {
                    wakeupDeferRemaining = 0;
                    return preferredOther;
                }
                int roll = strategyRng.nextIntBound(100);
                if (roll < 50) {
                    wakeupDeferRemaining = 0;
                    return preferredOther;
                } else if (roll < 90) {
                    wakeupDeferRemaining = 1 + strategyRng.nextIntBound(8);
                    return activeState;
                } else {
                    wakeupDeferRemaining = 0;
                    return runnable.get(strategyRng.nextIntBound(runnable.size()));
                }
            }
            wakeupDeferRemaining = 0;
            return preferredOther;
        }

        if (wakeupDeferRemaining > 0) {
            if (activeState != null && !activeState.exited && activeState.status == ThreadStatus.RUNNABLE) {
                wakeupDeferRemaining--;
                if (wakeupDeferRemaining > 0) {
                    return activeState;
                }
            } else {
                wakeupDeferRemaining = 0;
            }
        }

        if (preferred != null) {
            return preferred;
        }

        if (config.seed != 0L && strategyRng.nextIntBound(16) == 0) {
            return runnable.get(strategyRng.nextIntBound(runnable.size()));
        }
        return maxPctThread(runnable);
    }

    private static ThreadState maxPctThread(List<ThreadState> runnable) {
        ThreadState best = runnable.get(0);
        for (int i = 1; i < runnable.size(); i++) {
            ThreadState cand = runnable.get(i);
            if (comparePct(cand, best) > 0) {
                best = cand;
            }
        }
        return best;
    }

    private static int comparePct(ThreadState a, ThreadState b) {
        int c = Long.compare(a.pctBand, b.pctBand);
        if (c != 0) return c;
        c = Long.compareUnsigned(a.pctSubprio, b.pctSubprio);
        if (c != 0) return c;
        // Smaller numeric ID wins ties (Reverse(T.id))
        return Integer.compare(b.id, a.id);
    }

    private void advanceVirtualClockLocked(long deltaNs) {
        virtualTimeNs = satAdd(virtualTimeNs, deltaNs);
        if (virtualTimeNs > config.timeoutVirtualNs) {
            FailureInfo info = new FailureInfo();
            info.kind = "timeout";
            info.message = "virtual timeout exceeded (" + config.timeoutVirtualNs + "ns)";
            info.step = step;
            info.thread = "T" + activeTid;
            emitEventLocked(step, info.thread, EventKind.TIMEOUT, "virtual_timeout", "", "", info.message);
            abortLocked("timeout", info);
            throw new RewindAbortError("timeout", info.message);
        }
        for (ThreadState ts : threadsById.values()) {
            if (ts.status == ThreadStatus.BLOCKED && ts.hasTimeout && ts.wakeTimeNs <= virtualTimeNs) {
                ts.status = ThreadStatus.RUNNABLE;
                ts.hasTimeout = false;
            }
        }
    }

    private List<ThreadState> collectRunnableLocked() {
        List<ThreadState> list = new ArrayList<>();
        for (ThreadState ts : threadsById.values()) {
            if (ts.status == ThreadStatus.RUNNABLE && !ts.exited) {
                list.add(ts);
            }
        }
        return list;
    }

    private static boolean allThreadsSpinningLocked(List<ThreadState> runnable) {
        if (runnable.isEmpty()) return false;
        for (ThreadState ts : runnable) {
            if (ts.spinStepCount <= 0) {
                return false;
            }
        }
        return true;
    }

    private boolean hasAnyTimedWaitersLocked() {
        for (ThreadState ts : threadsById.values()) {
            if (ts.status == ThreadStatus.BLOCKED && ts.hasTimeout && !ts.exited) {
                return true;
            }
        }
        return false;
    }

    private boolean hasAnyLiveThreadsLocked() {
        for (ThreadState ts : threadsById.values()) {
            if (!ts.exited) {
                return true;
            }
        }
        return false;
    }

    private long findMinWakeTimeLocked() {
        long min = Long.MAX_VALUE;
        for (ThreadState ts : threadsById.values()) {
            if (ts.status == ThreadStatus.BLOCKED && ts.hasTimeout && !ts.exited) {
                if (ts.wakeTimeNs < min) {
                    min = ts.wakeTimeNs;
                }
            }
        }
        return min;
    }

    private long findMinOtherTimedWakeTimeLocked(ThreadState me) {
        long min = Long.MAX_VALUE;
        for (ThreadState ts : threadsById.values()) {
            if (ts != me && ts.status == ThreadStatus.BLOCKED && ts.hasTimeout && !ts.exited
                    && ts.wakeTimeNs > virtualTimeNs) {
                if (ts.wakeTimeNs < min) {
                    min = ts.wakeTimeNs;
                }
            }
        }
        return min;
    }

    private long computeTinyPollWakeTimeLocked(ThreadState me, long waitNs, long outerDeadlineNs) {
        if (waitNs > 0L && waitNs <= 100_000L) {
            me.tinyPollCount++;
            if (me.tinyPollCount >= 8) {
                long nextOther = findMinOtherTimedWakeTimeLocked(me);
                if (nextOther < Long.MAX_VALUE && nextOther > virtualTimeNs) {
                    long targetWake = Math.min(nextOther, outerDeadlineNs);
                    if (targetWake > satAdd(virtualTimeNs, waitNs)) {
                        me.tinyPollCount = 0;
                        return targetWake;
                    }
                }
            }
            return Math.min(satAdd(virtualTimeNs, waitNs), outerDeadlineNs);
        } else {
            me.tinyPollCount = 0;
            return Math.min(satAdd(virtualTimeNs, waitNs), outerDeadlineNs);
        }
    }

    private void detectAndAbortDeadlockLocked(String reporterTid) {
        Map<String, ThreadState> resourceOwners = new LinkedHashMap<>();
        for (VirtualMonitor mon : monitors.values()) {
            if (mon.owner != null) {
                resourceOwners.put(mon.id, mon.owner);
            }
        }
        for (VirtualLock lock : locks.values()) {
            if (lock.owner != null) {
                resourceOwners.put(lock.id, lock.owner);
            }
        }
        for (ThreadState ts : threadsById.values()) {
            if (!ts.exited) {
                resourceOwners.put(ts.tid, ts);
            }
        }

        List<DeadlockEdge> cycle = new ArrayList<>();
        for (ThreadState start : threadsById.values()) {
            if (start.exited || start.waitingForResource == null) continue;
            List<ThreadState> path = new ArrayList<>();
            Set<Integer> seen = new LinkedHashSet<>();
            ThreadState cur = start;
            while (cur != null && !seen.contains(cur.id)) {
                seen.add(cur.id);
                path.add(cur);
                cur = cur.waitingForResource != null ? resourceOwners.get(cur.waitingForResource) : null;
            }
            if (cur != null) {
                int idx = path.indexOf(cur);
                if (idx >= 0) {
                    for (int i = idx; i < path.size(); i++) {
                        ThreadState node = path.get(i);
                        List<String> holds = new ArrayList<>(node.heldResources);
                        Collections.sort(holds);
                        cycle.add(new DeadlockEdge(node.tid, holds, node.waitingForResource));
                    }
                    break;
                }
            }
        }

        if (cycle.isEmpty()) {
            for (ThreadState ts : threadsById.values()) {
                if (!ts.exited) {
                    List<String> holds = new ArrayList<>(ts.heldResources);
                    Collections.sort(holds);
                    String waits = ts.waitingForResource != null ? ts.waitingForResource : "blocked";
                    cycle.add(new DeadlockEdge(ts.tid, holds, waits));
                }
            }
        }

        StringBuilder msg = new StringBuilder("deadlock detected: ");
        for (int i = 0; i < cycle.size(); i++) {
            if (i > 0) msg.append(" -> ");
            DeadlockEdge e = cycle.get(i);
            msg.append(e.thread).append(" (holds ").append(e.holds).append(", waits for ").append(e.waitsFor).append(")");
        }

        FailureInfo info = new FailureInfo();
        info.kind = "deadlock";
        info.message = msg.toString();
        info.step = step;
        info.thread = reporterTid;
        info.deadlockCycle = cycle;

        emitEventLocked(step, reporterTid, EventKind.DEADLOCK, "deadlock", "", "", info.message);
        abortLocked("deadlock", info);
    }

    private void wakeAllThreadsLocked() {
        for (ThreadState ts : threadsById.values()) {
            ts.turnCond.signalAll();
        }
    }

    private void abortLocked(String status, FailureInfo failure) {
        if (!aborted) {
            aborted = true;
            abortStatus = status;
            abortFailure = failure;
            wakeAllThreadsLocked();
        }
    }

    private void checkAbortedLocked() {
        if (aborted) {
            String kind = abortFailure != null ? abortFailure.kind : abortStatus;
            String msg = abortFailure != null ? abortFailure.message : "Run aborted";
            throw new RewindAbortError(kind, msg);
        }
    }

    private void writeScheduleRecord(int threadId, byte decisionKind, long clockAdvanceNs) {
        if (scheduleWriter != null) {
            try {
                scheduleWriter.writeRecord(threadId, decisionKind, clockAdvanceNs);
            } catch (IOException ignored) {
            }
        }
    }

    private static boolean isConflictTrackableEvent(EventKind kind) {
        return kind == EventKind.MEM_READ
                || kind == EventKind.MEM_WRITE
                || kind == EventKind.SYNC_TRY
                || kind == EventKind.SYNC_BLOCK
                || kind == EventKind.SYNC_ACQUIRE
                || kind == EventKind.SYNC_RELEASE;
    }

    private static int parseTidNumber(String tid) {
        if (tid == null || tid.length() < 2 || tid.charAt(0) != 'T') {
            return -1;
        }
        int val = 0;
        for (int i = 1; i < tid.length(); i++) {
            char c = tid.charAt(i);
            if (c < '0' || c > '9') {
                return -1;
            }
            val = val * 10 + (c - '0');
        }
        return val;
    }

    private void recordDynamicConflictResourceLocked(String tid, String res) {
        int tidNum = parseTidNumber(tid);
        if (tidNum < 0) {
            return;
        }
        String norm = normalizeConflictKey(res);
        Integer first = resourceFirstTid.get(norm);
        if (first == null) {
            resourceFirstTid.put(norm, tidNum);
        } else if (first.intValue() != tidNum) {
            dynamicConflictResources.add(res);
            dynamicConflictResources.add(norm);
        }
    }

    private void emitEventLocked(
            long eventStep,
            String tid,
            EventKind kind,
            String op,
            String loc,
            String res,
            String detail
    ) {
        if (kind == EventKind.SYNC_ACQUIRE || kind == EventKind.SYNC_RELEASE) {
            syncStep++;
        }
        if (kind == EventKind.EXTERNAL_IO) {
            ThreadState cur = threadMap.get(Thread.currentThread());
            if (cur != null) {
                cur.tinyPollCount = 0;
            }
        }
        if (config.strategy == Strategy.CONFLICT && res != null && !res.isEmpty() && isConflictTrackableEvent(kind)) {
            recordDynamicConflictResourceLocked(tid, res);
        }
        if (eventLog != null) {
            try {
                eventLog.append(new CanonicalEvent(eventStep, virtualTimeNs, tid, kind, op, loc, res, detail));
            } catch (IOException ignored) {
            }
        }
    }

    private void flushLogsQuietly() {
        try {
            if (scheduleWriter != null) scheduleWriter.flush();
            if (eventLog != null) {
                if (abortFailure != null) {
                    eventLog.materializeIfDeferred();
                }
                eventLog.flush();
            }
        } catch (IOException ignored) {
        }
    }

    public void registerServerSocketForLeakCheck(java.net.ServerSocket sock, String loc) {
        if (sock == null || !active || !config.checkResourceLeaks) {
            return;
        }
        schedLock.lock();
        try {
            if (active && !finished && config.checkResourceLeaks) {
                trackedServerSockets.add(new TrackedServerSocket(sock, loc));
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void recordWorkerThreadLocalLeak(String loc, String detail) {
        if (!active || !config.checkResourceLeaks) {
            return;
        }
        schedLock.lock();
        try {
            if (active && !finished && config.checkResourceLeaks) {
                recordedThreadLocalLeaks.add(new ResourceLeakRecord(
                        loc,
                        "thread_local",
                        "leaked ThreadLocal (" + (detail != null ? detail : "ThreadLocal") + ")"));
            }
        } finally {
            schedLock.unlock();
        }
    }

    public SessionResult endSession(Throwable testFailure) {
        List<Thread> threadsToInterrupt = new ArrayList<>();
        List<Process> processesToDestroy = new ArrayList<>();
        List<ProcessHandle> orphanHandlesToDestroy = new ArrayList<>();
        List<java.net.ServerSocket> serverSocketsToClose = new ArrayList<>();
        RewindExecutor poolToShutdown = null;
        RewindExecutor delayPoolToShutdown = null;

        StateSnapshot endSnapshot = (config.checkStateLeak && sessionStartSnapshot != null)
                ? StateSnapshot.capture(this)
                : null;
        Map<Long, String> pgidNewPids = (config.detectSubprocess && preSpawnSnapshotTaken)
                ? scanNewPgidProcesses()
                : Collections.emptyMap();
        List<String> unclosedExecutorLocs = new ArrayList<>();
        if (config.checkResourceLeaks) {
            RewindExecutor.collectUnclosedForLeakCheck(unclosedExecutorLocs);
            RewindThreadPoolExecutor.collectUnclosedForLeakCheck(unclosedExecutorLocs);
        }

        SessionResult result;
        schedLock.lock();
        try {
            poolToShutdown = this.commonPool;
            this.commonPool = null;
            delayPoolToShutdown = this.delayPool;
            this.delayPool = null;
            if (!finished) {
                finished = true;
                aborted = true;

                // Ensure any leftover threads wake up and exit cleanly
                for (ThreadState ts : threadsById.values()) {
                    if (ts.id != 0 && !ts.exited) {
                        threadsToInterrupt.add(ts.javaThread);
                    }
                }

                if ((config.detectExternalIo || config.detectSubprocess)
                        && (!trackedProcesses.isEmpty() || !pgidNewPids.isEmpty())) {
                    int leakedCount = 0;
                    int orphanCount = 0;
                    String firstLeakedLoc = "";
                    String firstLeakedCmd = "";
                    long selfPid = ProcessHandle.current().pid();
                    Set<Long> directPids = new LinkedHashSet<>();
                    Map<Long, ProcessHandle> orphanMap = new LinkedHashMap<>();
                    Map<Long, String> orphanDetails = new LinkedHashMap<>();

                    for (TrackedProcess tp : trackedProcesses) {
                        long childPid = -1L;
                        try {
                            ProcessHandle handle = tp.process.toHandle();
                            childPid = handle.pid();
                            directPids.add(childPid);
                            if (config.detectSubprocess) {
                                try (Stream<ProcessHandle> desc = handle.descendants()) {
                                    desc.forEach(dh -> {
                                        long dpid = dh.pid();
                                        if (dpid != selfPid && dh.isAlive()) {
                                            orphanMap.putIfAbsent(dpid, dh);
                                            orphanDetails.putIfAbsent(dpid,
                                                    dh.info().commandLine().orElse(tp.cmd != null ? tp.cmd : ""));
                                        }
                                    });
                                }
                            }
                        } catch (Throwable ignored) {
                        }
                        if (tp.process.isAlive()) {
                            leakedCount++;
                            if (firstLeakedLoc.isEmpty()) {
                                firstLeakedLoc = tp.loc;
                                firstLeakedCmd = tp.cmd;
                            }
                            emitEventLocked(step, "T0", EventKind.EXTERNAL_IO, "subprocess.leaked",
                                    tp.loc, "", tp.cmd);
                            processesToDestroy.add(tp.process);
                        }
                    }

                    if (config.detectSubprocess) {
                        for (Map.Entry<Long, String> entry : pgidNewPids.entrySet()) {
                            long pid = entry.getKey();
                            if (pid == selfPid || directPids.contains(pid) || orphanMap.containsKey(pid)) {
                                continue;
                            }
                            Optional<ProcessHandle> ph = ProcessHandle.of(pid);
                            if (ph.isPresent() && ph.get().isAlive()) {
                                orphanMap.put(pid, ph.get());
                                orphanDetails.put(pid, entry.getValue());
                            }
                        }
                        for (Map.Entry<Long, ProcessHandle> entry : orphanMap.entrySet()) {
                            long pid = entry.getKey();
                            if (directPids.contains(pid) || !entry.getValue().isAlive()) {
                                continue;
                            }
                            orphanCount++;
                            String detail = orphanDetails.getOrDefault(pid, "");
                            if (firstLeakedCmd.isEmpty()) {
                                firstLeakedCmd = detail.isEmpty() ? ("pid=" + pid) : detail;
                            }
                            emitEventLocked(step, "T0", EventKind.EXTERNAL_IO, "subprocess.orphan",
                                    "", "pid=" + pid, detail);
                            orphanHandlesToDestroy.add(entry.getValue());
                        }
                    }

                    if ((leakedCount > 0 || orphanCount > 0)
                            && (config.detectSubprocess || config.failOnExternalIo)
                            && abortFailure == null && testFailure == null) {
                        FailureInfo info = new FailureInfo();
                        info.kind = "external_io";
                        if (leakedCount > 0 && orphanCount > 0) {
                            info.message = "leaked " + leakedCount + " subprocess(es) and "
                                    + orphanCount + " orphan descendant(s): " + firstLeakedCmd;
                        } else if (leakedCount > 0) {
                            info.message = "leaked " + leakedCount + " subprocess(es): " + firstLeakedCmd;
                        } else {
                            info.message = "leaked " + orphanCount + " orphan subprocess(es): " + firstLeakedCmd;
                        }
                        info.step = step;
                        info.thread = "T0";
                        if (firstLeakedLoc.contains(":")) {
                            int idx = firstLeakedLoc.lastIndexOf(':');
                            info.locFile = firstLeakedLoc.substring(0, idx);
                            try {
                                info.locLine = Integer.parseInt(firstLeakedLoc.substring(idx + 1));
                            } catch (NumberFormatException ignored) {
                                info.locLine = 0;
                            }
                        }
                        abortStatus = "fail";
                        abortFailure = info;
                    }
                }

                if (config.checkStateLeak && sessionStartSnapshot != null && endSnapshot != null) {
                    String diff = sessionStartSnapshot.diff(endSnapshot);
                    if (diff != null) {
                        emitEventLocked(step, "T0", EventKind.STEP, "state.leak", "", "session", diff);
                        if (abortFailure == null && testFailure == null) {
                            FailureInfo info = new FailureInfo();
                            info.kind = "state_leak";
                            info.message = "state leak detected: " + diff;
                            info.step = step;
                            info.thread = "T0";
                            abortStatus = "fail";
                            abortFailure = info;
                        }
                    }
                }

                if (config.checkResourceLeaks) {
                    List<ResourceLeakRecord> leaks = new ArrayList<>();
                    Set<String> seenLeakKeys = new LinkedHashSet<>();
                    for (String execLoc : unclosedExecutorLocs) {
                        String safeLoc = execLoc != null ? execLoc : "";
                        String detail = "unclosed ExecutorService" + (safeLoc.isEmpty() ? "" : " at " + safeLoc);
                        String key = "executor|" + safeLoc + "|" + detail;
                        if (seenLeakKeys.add(key)) {
                            leaks.add(new ResourceLeakRecord(safeLoc, "executor", detail));
                        }
                    }
                    for (TrackedServerSocket ts : trackedServerSockets) {
                        java.net.ServerSocket sock = ts.ref.get();
                        if (sock != null && !sock.isClosed()) {
                            serverSocketsToClose.add(sock);
                            String detail = "unclosed ServerSocket port=" + sock.getLocalPort();
                            String key = "server_socket|" + ts.createdLoc + "|" + detail;
                            if (seenLeakKeys.add(key)) {
                                leaks.add(new ResourceLeakRecord(ts.createdLoc, "server_socket", detail));
                            }
                        }
                    }
                    for (ResourceLeakRecord tlLeak : recordedThreadLocalLeaks) {
                        String key = tlLeak.resourceKind + "|" + tlLeak.loc + "|" + tlLeak.detail;
                        if (seenLeakKeys.add(key)) {
                            leaks.add(tlLeak);
                        }
                    }
                    for (ResourceLeakRecord leak : leaks) {
                        emitEventLocked(step, "T0", EventKind.STEP, "diag.resource_leak",
                                leak.loc, leak.resourceKind, leak.detail);
                    }
                    if (!leaks.isEmpty() && abortFailure == null && testFailure == null) {
                        ResourceLeakRecord first = leaks.get(0);
                        StringBuilder summary = new StringBuilder();
                        int limit = Math.min(leaks.size(), 3);
                        for (int i = 0; i < limit; i++) {
                            if (i > 0) summary.append("; ");
                            ResourceLeakRecord r = leaks.get(i);
                            summary.append(r.detail);
                        }
                        if (leaks.size() > limit) {
                            summary.append(" (+").append(leaks.size() - limit).append(" more)");
                        }
                        FailureInfo info = new FailureInfo();
                        info.kind = "resource_leak";
                        info.message = "resource leak detected: " + summary;
                        info.step = step;
                        info.thread = "T0";
                        if (first.loc.contains(":")) {
                            int idx = first.loc.lastIndexOf(':');
                            info.locFile = first.loc.substring(0, idx);
                            try {
                                info.locLine = Integer.parseInt(first.loc.substring(idx + 1));
                            } catch (NumberFormatException ignored) {
                                info.locLine = 0;
                            }
                        }
                        abortStatus = "fail";
                        abortFailure = info;
                    }
                }

                String endStatus = (testFailure != null && abortFailure == null)
                        ? classifyThrowableStatus(testFailure)
                        : (abortFailure != null ? abortStatus : "pass");

                emitEventLocked(step, "T0", EventKind.RUN_END, "session.end", "", "", "status=" + endStatus);
                result = buildResultLocked(testFailure);
                if (!"pass".equals(result.status) && eventLog != null) {
                    try {
                        eventLog.materializeIfDeferred();
                    } catch (IOException ignored) {
                    }
                }
                flushLogsQuietly();
                closeLogsQuietly();
                active = false;
                externalBoundaryActive = false;
                subprocessBoundaryActive = false;
                hermeticFsBoundaryActive = false;
                listdirShuffleBoundaryActive = false;
                checkResourceLeaksBoundaryActive = false;
                seedEntropyBoundaryActive = false;
                detectRacesBoundaryActive = false;
                staleReadsBoundaryActive = false;
                RewindHooks.STALE_READS_ACTIVE = false;
                currentInstance = null;
                wakeAllThreadsLocked();
            } else {
                result = buildResultLocked(testFailure);
                active = false;
                externalBoundaryActive = false;
                subprocessBoundaryActive = false;
                hermeticFsBoundaryActive = false;
                listdirShuffleBoundaryActive = false;
                checkResourceLeaksBoundaryActive = false;
                seedEntropyBoundaryActive = false;
                detectRacesBoundaryActive = false;
                staleReadsBoundaryActive = false;
                RewindHooks.STALE_READS_ACTIVE = false;
                currentInstance = null;
            }
        } finally {
            schedLock.unlock();
        }

        try {
            if (config.workerResultPath != null) {
                writeWorkerResultQuietly(config.workerResultPath, result);
            }

            if (poolToShutdown != null) {
                try {
                    poolToShutdown.shutdownNow();
                } catch (Throwable ignored) {
                }
            }
            if (delayPoolToShutdown != null) {
                try {
                    delayPoolToShutdown.shutdownNow();
                } catch (Throwable ignored) {
                }
            }
            RewindExecutor.shutdownAllForSession();
            RewindThreadPoolExecutor.shutdownAllForSession();

            for (java.net.ServerSocket sock : serverSocketsToClose) {
                try {
                    sock.close();
                } catch (Throwable ignored) {
                }
            }

            for (Process p : processesToDestroy) {
                try {
                    p.destroy();
                    if (!p.waitFor(200L, java.util.concurrent.TimeUnit.MILLISECONDS)) {
                        p.destroyForcibly();
                        p.waitFor(200L, java.util.concurrent.TimeUnit.MILLISECONDS);
                    }
                } catch (InterruptedException ignored) {
                    p.destroyForcibly();
                } catch (Throwable ignored) {
                }
            }

            for (ProcessHandle ph : orphanHandlesToDestroy) {
                try {
                    if (ph.isAlive()) {
                        ph.destroy();
                        try {
                            ph.onExit().get(200L, java.util.concurrent.TimeUnit.MILLISECONDS);
                        } catch (Throwable ignored) {
                            if (ph.isAlive()) {
                                ph.destroyForcibly();
                            }
                        }
                    }
                } catch (Throwable ignored) {
                }
            }

            if (watchdogThread != null) {
                watchdogThread.interrupt();
            }
            for (Thread t : threadsToInterrupt) {
                t.interrupt();
            }
            for (Thread t : threadsToInterrupt) {
                try {
                    t.join(200L);
                } catch (InterruptedException ignored) {
                }
            }
        } finally {
            sessionEnded = true;
            sessionEndedLatch.countDown();
        }
        return result;
    }

    private static String classifyThrowableStatus(Throwable t) {
        if (t instanceof RewindAbortError) {
            String k = ((RewindAbortError) t).getFailureKind();
            if ("deadlock".equals(k)) return "deadlock";
            if ("timeout".equals(k)) return "timeout";
            if ("divergence".equals(k)) return "divergence";
            if ("unmanaged_thread".equals(k) || "unmanaged_blocking".equals(k)) return "unmanaged_error";
            return "error";
        }
        return "fail";
    }

    private SessionResult buildResultLocked(Throwable testFailure) {
        SessionResult r = new SessionResult();
        r.runDir = config.runDir;
        r.steps = step;
        r.virtualTimeNs = virtualTimeNs;
        r.eventCount = eventLog != null ? eventLog.getEventCount() : 0L;
        r.eventHash = eventLog != null ? eventLog.getEventHash() : "";
        r.durationMs = Math.max(0L, (System.nanoTime() - wallStartNs) / 1_000_000L);

        if (abortFailure != null) {
            r.status = abortStatus;
            r.exitCode = "divergence".equals(abortStatus) ? 2 : 1;
            r.failure = abortFailure;
        } else if (testFailure != null) {
            r.status = classifyThrowableStatus(testFailure);
            r.exitCode = "divergence".equals(r.status) ? 2 : 1;
            r.failure = failureFromThrowable(testFailure);
        } else {
            r.status = "pass";
            r.exitCode = 0;
        }
        return r;
    }

    private FailureInfo failureFromThrowable(Throwable t) {
        FailureInfo info = new FailureInfo();
        info.kind = (t instanceof AssertionError) ? "assertion" : "exception";
        info.message = t.getClass().getName() + (t.getMessage() != null ? ": " + t.getMessage() : "");
        info.step = step;
        info.thread = "T0";
        StackTraceElement[] stack = t.getStackTrace();
        for (StackTraceElement el : stack) {
            String cls = el.getClassName();
            if (!cls.startsWith("dev.rewind.rt.")
                    && !cls.startsWith("dev.rewind.agent.")
                    && !cls.startsWith("dev.rewind.junit.")
                    && !cls.startsWith("dev.rewind.junit4.")
                    && !cls.startsWith("dev.rewind.testng.")
                    && !cls.startsWith("java.")
                    && !cls.startsWith("jdk.")) {
                info.locFile = el.getFileName() != null ? el.getFileName() : cls;
                int lineNum = el.getLineNumber();
                info.locLine = lineNum > 0 ? lineNum : 0;
                info.locFunction = cls + "." + el.getMethodName();
                break;
            }
        }
        return info;
    }

    private void closeLogsQuietly() {
        try {
            if (scheduleWriter != null) scheduleWriter.close();
        } catch (IOException ignored) {
        }
        try {
            if (eventLog != null) eventLog.close();
        } catch (IOException ignored) {
        }
    }

    public static void writeWorkerResultQuietly(Path path, SessionResult result) {
        try {
            String json = formatWorkerResultJson(result);
            Path parent = path.getParent();
            if (parent != null) Files.createDirectories(parent);
            Files.writeString(path, json, StandardCharsets.UTF_8);
        } catch (IOException ignored) {
        }
    }

    public static String formatWorkerResultJson(SessionResult r) {
        StringBuilder sb = new StringBuilder(256);
        sb.append("{");
        sb.append("\"status\":");
        EventLog.appendJsonString(sb, r.status);
        sb.append(",\"exitCode\":").append(r.exitCode);
        sb.append(",\"steps\":").append(Long.toUnsignedString(r.steps));
        sb.append(",\"virtualTimeNs\":").append(Long.toUnsignedString(r.virtualTimeNs));
        sb.append(",\"eventCount\":").append(Long.toUnsignedString(r.eventCount));
        sb.append(",\"eventHash\":");
        EventLog.appendJsonString(sb, r.eventHash);
        sb.append(",\"durationMs\":").append(r.durationMs);
        sb.append(",\"failure\":");
        if (r.failure == null) {
            sb.append("null");
        } else {
            FailureInfo f = r.failure;
            sb.append("{");
            sb.append("\"kind\":");
            EventLog.appendJsonString(sb, f.kind);
            sb.append(",\"message\":");
            EventLog.appendJsonString(sb, f.message);
            sb.append(",\"step\":").append(f.step == null ? "null" : Long.toUnsignedString(f.step));
            sb.append(",\"thread\":");
            if (f.thread == null) sb.append("null"); else EventLog.appendJsonString(sb, f.thread);
            sb.append(",\"location\":");
            if (f.locFile == null && f.locFunction == null) {
                sb.append("null");
            } else {
                sb.append("{");
                sb.append("\"file\":");
                EventLog.appendJsonString(sb, f.locFile == null ? "" : f.locFile);
                sb.append(",\"line\":").append(f.locLine == null ? 0 : f.locLine);
                sb.append(",\"function\":");
                EventLog.appendJsonString(sb, f.locFunction == null ? "" : f.locFunction);
                sb.append("}");
            }
            sb.append(",\"deadlock\":");
            if (f.deadlockCycle == null) {
                sb.append("null");
            } else {
                sb.append("{\"cycle\":[");
                for (int i = 0; i < f.deadlockCycle.size(); i++) {
                    if (i > 0) sb.append(",");
                    DeadlockEdge e = f.deadlockCycle.get(i);
                    sb.append("{\"thread\":");
                    EventLog.appendJsonString(sb, e.thread);
                    sb.append(",\"holds\":[");
                    for (int j = 0; j < e.holds.size(); j++) {
                        if (j > 0) sb.append(",");
                        EventLog.appendJsonString(sb, e.holds.get(j));
                    }
                    sb.append("],\"waitsFor\":");
                    EventLog.appendJsonString(sb, e.waitsFor);
                    sb.append("}");
                }
                sb.append("]}");
            }
            sb.append(",\"divergence\":");
            if (f.divStep == null) {
                sb.append("null");
            } else {
                sb.append("{\"step\":").append(f.divStep);
                sb.append(",\"expected\":");
                EventLog.appendJsonString(sb, f.divExpected == null ? "" : f.divExpected);
                sb.append(",\"actual\":");
                EventLog.appendJsonString(sb, f.divActual == null ? "" : f.divActual);
                sb.append("}");
            }
            sb.append("}");
        }
        sb.append("}\n");
        return sb.toString();
    }
}
