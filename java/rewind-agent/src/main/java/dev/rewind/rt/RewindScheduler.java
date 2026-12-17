package dev.rewind.rt;

import dev.rewind.rt.EventLog.EventKind;
import dev.rewind.rt.ScheduleCodec.ScheduleData;
import dev.rewind.rt.ScheduleCodec.StepRecord;

import java.io.BufferedReader;
import java.io.Closeable;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStreamReader;
import java.io.InterruptedIOException;
import java.io.OutputStream;
import java.lang.ref.ReferenceQueue;
import java.lang.ref.WeakReference;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.SocketAddress;
import java.nio.ByteOrder;
import java.nio.channels.SelectionKey;
import java.nio.channels.Selector;
import java.nio.channels.ServerSocketChannel;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.LinkOption;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.time.Instant;
import java.time.ZoneId;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collection;
import java.util.Collections;
import java.util.Comparator;
import java.util.ConcurrentModificationException;
import java.util.Deque;
import java.util.HashMap;
import java.util.HashSet;
import java.util.IdentityHashMap;
import java.util.Iterator;
import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Objects;
import java.util.Set;
import java.util.TreeMap;
import java.util.WeakHashMap;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicIntegerArray;
import java.util.concurrent.atomic.AtomicIntegerFieldUpdater;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.atomic.AtomicLongArray;
import java.util.concurrent.atomic.AtomicLongFieldUpdater;
import java.util.concurrent.atomic.AtomicReferenceArray;
import java.util.concurrent.atomic.AtomicReferenceFieldUpdater;
import java.util.concurrent.locks.Condition;
import java.util.concurrent.locks.ReentrantLock;
import java.util.function.BiFunction;
import java.util.function.BooleanSupplier;
import java.util.function.Consumer;
import java.util.function.Function;

/**
 * Single-token cooperative deterministic scheduler for JVM concurrency testing.
 * Zero external dependencies (java.base only).
 */
public final class RewindScheduler {

    public enum Mode {
        RUN, REPLAY, FORK
    }

    public enum Strategy {
        PCT, RANDOM, WAKEUP, PCT_SYNC, CONFLICT, STARVE, EXHAUSTIVE, GUIDED, SURGICAL;

        public static Strategy parse(String raw) {
            if (RewindCompat.isBlank(raw)) {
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
            if ("exhaustive".equals(norm)) {
                return EXHAUSTIVE;
            }
            if ("guided".equals(norm)) {
                return GUIDED;
            }
            if ("surgical".equals(norm)) {
                return SURGICAL;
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

    public enum UnmanagedThreadPolicy {
        ADOPT, IGNORE, FAIL;

        public static UnmanagedThreadPolicy parse(String raw) {
            if (RewindCompat.isBlank(raw)) {
                return ADOPT;
            }
            String norm = raw.trim().toLowerCase(Locale.ROOT);
            if ("ignore".equals(norm)) {
                return IGNORE;
            }
            if ("fail".equals(norm)) {
                return FAIL;
            }
            return ADOPT;
        }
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
        public Long replayReseedAfterStep = null;
        public Path parentSchedulePath = null;
        public Path parentEventsPath = null;
        public long unmanagedBlockMs = 2000L;
        public boolean haltOnUnwindTimeout = false;
        /** Wall-clock bound for an abort to unwind before the session is finalized for it; <= 0 disables. */
        public long abortUnwindMs = defaultAbortUnwindMs();
        public Path workerResultPath = null;
        public boolean debug = false;
        public boolean detectExternalIo = false;
        public boolean failOnExternalIo = false;
        public List<String> faultInject = new ArrayList<>();
        public int virtualCpus = 4;
        public String timezone = "UTC";
        public String locale = "ROOT";
        public boolean clockChaos = false;
        public Long clockEpochMs = null;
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
        public boolean collectionShuffle = false;
        public boolean checkStaticMutation = false;
        public boolean detectPortLeaks = false;
        public boolean detectCheckThenAct = false;
        public boolean detectFragileAsserts = false;
        public boolean passFast = false;
        public boolean recordManifest = true;
        public Long firstConcurrentStep = null;
        public Long lastConcurrentStep = null;
        public String currentTestId = null;
        public long stepCostNs = 0L;
        public int sleepJitterPct = 0;
        public boolean failOnUnmanaged = false;
        public String sleepScaleSite = null;
        public String sleepScaleFactor = null;
        public Long forcedStep = null;
        public Integer forcedTid = null;
        public boolean recordBranchPoints = false;
        public String targetName = null;
        public UnmanagedThreadPolicy unmanagedPolicy = UnmanagedThreadPolicy.ADOPT;
        public String executorDescriptors = null;
        public long queueDelayMs = 0L;
        public long queueDelayMaxMs = 0L;
        public Long queueDelaySeed = null;
        public boolean portIsolation = false;
        public Integer portRangeStart = null;
        public Integer portRangeEnd = null;
        public long netIdleTimeoutNs = RewindNetworkBoundary.DEFAULT_IDLE_TIMEOUT_NS;
        public final List<RewindNetworkBoundary.FaultRule> faultSpecs = new ArrayList<>();
        public long turboPrefixUntilStep = 0L;
        public int forcedHoldSteps = 1;
        public boolean sharedFieldsOnly = false;
        public String targetBciSet = null;
        public String snapshotControlPipe = null;
        public long snapshotKeypointStep = -1L;
        public String snapshotRestorePipe = null;
    }

    private static String propOrEnv(String prop, String env) {
        String p = System.getProperty(prop);
        if (!RewindCompat.isBlank(p)) {
            return p.trim();
        }
        String e = System.getenv(env);
        if (!RewindCompat.isBlank(e)) {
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

    static final long DEFAULT_ABORT_UNWIND_MS = 5_000L;

    static long defaultAbortUnwindMs() {
        String v = propOrEnv("rewind.abortUnwindMs", "REWIND_ABORT_UNWIND_MS");
        if (v != null) {
            try {
                return Long.parseLong(v);
            } catch (NumberFormatException ignored) {
            }
        }
        return DEFAULT_ABORT_UNWIND_MS;
    }

    private static int parseTidInt(String raw) {
        String s = raw.trim();
        if ((s.startsWith("T") || s.startsWith("t")) && s.length() > 1) {
            s = s.substring(1).trim();
        }
        return Integer.parseInt(s);
    }

    private static List<String> splitCsvTokens(String raw) {
        List<String> out = new ArrayList<>();
        if (RewindCompat.isBlank(raw)) {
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

        String abortUnwindMs = propOrEnv("rewind.abortUnwindMs", "REWIND_ABORT_UNWIND_MS");
        if (abortUnwindMs != null) cfg.abortUnwindMs = Long.parseLong(abortUnwindMs);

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

        String clockEpochMs = propOrEnv("rewind.clockEpochMs", "REWIND_CLOCK_EPOCH_MS");
        if (clockEpochMs == null) {
            clockEpochMs = propOrEnv("rewind.virtualEpochMs", "REWIND_VIRTUAL_EPOCH_MS");
        }
        if (clockEpochMs != null) {
            cfg.clockEpochMs = Long.parseLong(clockEpochMs);
        } else {
            String clockEpochNs = propOrEnv("rewind.clockEpochNs", "REWIND_CLOCK_EPOCH_NS");
            if (clockEpochNs != null) {
                cfg.clockEpochMs = Math.floorDiv(Long.parseLong(clockEpochNs), 1_000_000L);
            }
        }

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
        if (projectRoot != null) cfg.projectRoot = Paths.get(projectRoot);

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

        Boolean collectionShuffle = propOrEnvBool("rewind.collectionShuffle", "REWIND_COLLECTION_SHUFFLE");
        if (collectionShuffle != null) cfg.collectionShuffle = collectionShuffle;

        Boolean checkStaticMutation = propOrEnvBool("rewind.checkStaticMutation", "REWIND_CHECK_STATIC_MUTATION");
        if (checkStaticMutation != null) cfg.checkStaticMutation = checkStaticMutation;

        Boolean detectPortLeaks = propOrEnvBool("rewind.detectPortLeaks", "REWIND_DETECT_PORT_LEAKS");
        if (detectPortLeaks != null) cfg.detectPortLeaks = detectPortLeaks;

        Boolean detectCheckThenAct = propOrEnvBool("rewind.detectCheckThenAct", "REWIND_DETECT_CHECK_THEN_ACT");
        if (detectCheckThenAct != null) cfg.detectCheckThenAct = detectCheckThenAct;

        Boolean detectFragileAsserts = propOrEnvBool("rewind.detectFragileAsserts", "REWIND_DETECT_FRAGILE_ASSERTS");
        if (detectFragileAsserts != null) cfg.detectFragileAsserts = detectFragileAsserts;

        Boolean passFast = propOrEnvBool("rewind.passFast", "REWIND_PASS_FAST");
        if (passFast != null) cfg.passFast = passFast;

        Boolean recordManifest = propOrEnvBool("rewind.manifest", "REWIND_MANIFEST");
        if (recordManifest != null) cfg.recordManifest = recordManifest;

        String firstConc = propOrEnv("rewind.firstConcurrentStep", "REWIND_FIRST_CONCURRENT_STEP");
        if (firstConc != null) cfg.firstConcurrentStep = Long.parseLong(firstConc);

        String lastConc = propOrEnv("rewind.lastConcurrentStep", "REWIND_LAST_CONCURRENT_STEP");
        if (lastConc != null) cfg.lastConcurrentStep = Long.parseLong(lastConc);

        String stepCostNs = propOrEnv("rewind.stepCostNs", "REWIND_STEP_COST_NS");
        if (stepCostNs != null) cfg.stepCostNs = Long.parseLong(stepCostNs);

        String sleepJitterPct = propOrEnv("rewind.sleepJitterPct", "REWIND_SLEEP_JITTER_PCT");
        if (sleepJitterPct != null) cfg.sleepJitterPct = Integer.parseInt(sleepJitterPct);

        Boolean failOnUnmanaged = propOrEnvBool("rewind.failOnUnmanaged", "REWIND_FAIL_ON_UNMANAGED");
        if (failOnUnmanaged != null) {
            cfg.failOnUnmanaged = failOnUnmanaged;
            if (failOnUnmanaged) {
                cfg.unmanagedPolicy = UnmanagedThreadPolicy.FAIL;
            }
        }

        String unmanaged = propOrEnv("rewind.unmanaged", "REWIND_UNMANAGED");
        if (unmanaged == null) {
            String unmanagedAlias = System.getenv("REWIND_UNMANAGED_POLICY");
            if (!RewindCompat.isBlank(unmanagedAlias)) {
                unmanaged = unmanagedAlias.trim();
            }
        }
        if (unmanaged != null) {
            cfg.unmanagedPolicy = UnmanagedThreadPolicy.parse(unmanaged);
            if (cfg.unmanagedPolicy == UnmanagedThreadPolicy.FAIL) {
                cfg.failOnUnmanaged = true;
            }
        }

        String executors = propOrEnv("rewind.executors", "REWIND_EXECUTORS");
        if (executors == null) {
            String executorsAlias = System.getenv("REWIND_EXECUTOR_DESCRIPTORS");
            if (!RewindCompat.isBlank(executorsAlias)) {
                executors = executorsAlias.trim();
            }
        }
        if (executors != null) cfg.executorDescriptors = executors;

        String queueDelayMaxMs = propOrEnv("rewind.queueDelayMaxMs", "REWIND_QUEUE_DELAY_MAX_MS");
        if (queueDelayMaxMs != null) cfg.queueDelayMaxMs = Long.parseLong(queueDelayMaxMs);

        String queueDelayMs = propOrEnv("rewind.queueDelayMs", "REWIND_QUEUE_DELAY_MS");
        if (queueDelayMs != null) cfg.queueDelayMs = Long.parseLong(queueDelayMs);

        String queueDelaySeed = propOrEnv("rewind.queueDelaySeed", "REWIND_QUEUE_DELAY_SEED");
        if (queueDelaySeed != null) {
            cfg.queueDelaySeed = queueDelaySeed.startsWith("-")
                    ? Long.parseLong(queueDelaySeed)
                    : Long.parseUnsignedLong(queueDelaySeed);
        }

        String sleepScaleSite = propOrEnv("rewind.sleepScaleSite", "REWIND_SLEEP_SCALE_SITE");
        if (sleepScaleSite == null) {
            sleepScaleSite = propOrEnv("rewind.sleepSite", "REWIND_SLEEP_SITE");
        }
        if (sleepScaleSite != null) cfg.sleepScaleSite = sleepScaleSite;

        String sleepScaleFactor = propOrEnv("rewind.sleepScaleFactor", "REWIND_SLEEP_SCALE_FACTOR");
        if (sleepScaleFactor == null) {
            sleepScaleFactor = propOrEnv("rewind.sleepScale", "REWIND_SLEEP_SCALE");
        }
        if (sleepScaleFactor != null) cfg.sleepScaleFactor = sleepScaleFactor;

        String forcedStep = propOrEnv("rewind.forcedStep", "REWIND_FORCED_STEP");
        if (forcedStep != null) cfg.forcedStep = Long.parseLong(forcedStep);

        String forcedTid = propOrEnv("rewind.forcedTid", "REWIND_FORCED_TID");
        if (forcedTid != null) cfg.forcedTid = parseTidInt(forcedTid);

        String forcedHoldSteps = propOrEnv("rewind.forcedHoldSteps", "REWIND_FORCED_HOLD_STEPS");
        if (forcedHoldSteps != null) cfg.forcedHoldSteps = Math.max(1, Integer.parseInt(forcedHoldSteps));

        Boolean sharedFieldsOnly = propOrEnvBool("rewind.sharedFieldsOnly", "REWIND_SHARED_FIELDS_ONLY");
        if (sharedFieldsOnly != null) cfg.sharedFieldsOnly = sharedFieldsOnly;

        Boolean recordBranchPoints = propOrEnvBool("rewind.recordBranchPoints", "REWIND_RECORD_BRANCH_POINTS");
        if (recordBranchPoints != null) cfg.recordBranchPoints = recordBranchPoints;

        Boolean portIsolation = propOrEnvBool("rewind.portIsolation", "REWIND_PORT_ISOLATION");
        if (portIsolation != null) cfg.portIsolation = portIsolation;

        String portRangeStart = propOrEnv("rewind.portRangeStart", "REWIND_PORT_RANGE_START");
        if (portRangeStart != null) cfg.portRangeStart = Integer.parseInt(portRangeStart);

        String portRangeEnd = propOrEnv("rewind.portRangeEnd", "REWIND_PORT_RANGE_END");
        if (portRangeEnd != null) cfg.portRangeEnd = Integer.parseInt(portRangeEnd);

        String netIdleTimeoutMs = propOrEnv("rewind.netIdleTimeoutMs", "REWIND_NET_IDLE_TIMEOUT_MS");
        if (netIdleTimeoutMs != null) {
            long ms = Long.parseLong(netIdleTimeoutMs);
            if (ms >= 0L) {
                cfg.netIdleTimeoutNs = satMul(ms, 1_000_000L);
            }
        }

        String faultSpec = propOrEnv("rewind.faultSpec", "REWIND_FAULT_SPEC");
        if (faultSpec == null) {
            faultSpec = propOrEnv("rewind.faultSpecs", "REWIND_FAULT_SPECS");
        }
        if (!RewindCompat.isBlank(faultSpec)) {
            cfg.faultSpecs.clear();
            cfg.faultSpecs.addAll(RewindNetworkBoundary.parseFaultSpecString(faultSpec));
        }

        String turboPrefixUntilStep = propOrEnv("rewind.turboPrefixUntilStep", "REWIND_TURBO_PREFIX_UNTIL_STEP");
        if (turboPrefixUntilStep != null) {
            long steps = Long.parseLong(turboPrefixUntilStep);
            if (steps >= 0L) {
                cfg.turboPrefixUntilStep = steps;
            }
        }

        String targetBciSet = propOrEnv("rewind.targetBciSet", "REWIND_TARGET_BCI_SET");
        if (targetBciSet != null) {
            cfg.targetBciSet = targetBciSet;
        }

        String snapshotControlPipe = propOrEnv("rewind.snapshotControlPipe", "REWIND_SNAPSHOT_CONTROL_PIPE");
        if (snapshotControlPipe != null) {
            cfg.snapshotControlPipe = snapshotControlPipe;
        }

        String snapshotKeypointStep = propOrEnv("rewind.snapshotKeypointStep", "REWIND_SNAPSHOT_KEYPOINT_STEP");
        if (snapshotKeypointStep != null) {
            cfg.snapshotKeypointStep = Long.parseLong(snapshotKeypointStep);
        }

        String snapshotRestorePipe = propOrEnv("rewind.snapshotRestorePipe", "REWIND_SNAPSHOT_RESTORE_PIPE");
        if (snapshotRestorePipe != null) {
            cfg.snapshotRestorePipe = snapshotRestorePipe;
        }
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
        public String detail = null;
    }

    public static final class FirstBlockerInfo {
        public String phase;
        public String className;
        public String exceptionType;
        public String message;
        public String stackTop;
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
        public Long firstConcurrentStep = null;
        public Long lastConcurrentStep = null;
        public boolean hadUnmanaged = false;
        public boolean hadExternalIo = false;
        public boolean replayable = true;
        public String artifactError = null; // A2:REP-08: first schedule.bin/events.jsonl write failure
        public int unmanagedThreadsObserved = 0;
        public List<String> unmanagedThreadNames = Collections.emptyList();
        public int agentProtocolVersion = 1;
        public boolean targetReached = false;
        public String targetName = null;
        public String conflictCause = null;
        public boolean partiallyControlled = false;
        public int adoptedThreadsCount = 0;
        public int ignoredThreadsCount = 0;
        public long queueDelayMaxMs = 0L;
        public boolean targetEntry = false;
        public boolean assertionEntry = false;
        public boolean causalBoundaryReached = false;
        public boolean validCompletion = false;
        public String failureClass = null;
        public String failureMessage = null;
        public String stackTrace = null;
        public FirstBlockerInfo firstBlocker = null;
        /** Instrumentation coverage gaps (empty when every loaded class was instrumented). */
        public List<RewindInstrumentationCoverage.Gap> instrumentationGaps = Collections.emptyList();
        public long instrumentationGapCount = 0L;
        /**
         * Session threads still alive after the bounded teardown join (names; adopted executor threads still
         * inside a task of this session are suffixed {@code " (adopted, in task)"}). A lifecycle fact, not a verdict.
         */
        public List<String> survivingThreads = Collections.emptyList();
        /** Why this JVM must not run another session (null = fit as far as the scheduler can tell). */
        public String retireReason = null;
        /**
         * A2:WARM-05: tasks/callbacks created by an EARLIER session that ran while this session was active. They ran
         * unmanaged (no adoption, no events, no clock merge); a lifecycle fact about the JVM, not this run's verdict.
         */
        public int lateForeignAsyncTasks = 0;
        /** Source location of the first such late task (null when none). */
        public String lateForeignAsyncFirstLoc = null;
        /** A2:WARM-05: tasks of THIS session handed to an unmanaged executor and not started at session end. */
        public int pendingAsyncTasksAtEnd = 0;
    }

    static final class ThreadState {
        final int id;
        final String tid;
        Thread javaThread;
        ThreadStatus status = ThreadStatus.RUNNABLE;
        boolean started = false;
        boolean exited = false;
        boolean joinCounted = false;
        boolean hasTimeout = false;
        long wakeTimeNs = 0L;
        boolean unparkPermit = false;
        String waitingForResource = null;
        final Set<String> heldResources = new LinkedHashSet<>();
        final List<String> heldLockStack = new ArrayList<>();
        long[] hbClock = new long[8];
        final List<long[]> hbOverlayStack = new ArrayList<>(4);
        long[] exitHb = null;
        long[] unparkHb = null;
        long[] interruptHb = null;
        long lockReleaseEpoch = 0L;
        long[] joinedThreadEpochs = null;
        long lastNanoRead = 0L;
        boolean hasNanoRead = false;
        long lastMillisRead = 0L;
        boolean hasMillisRead = false;
        final long[] recentClockDeltas = new long[8];
        int recentClockDeltaCursor = 0;
        int consecutiveSpuriousWakeups = 0;
        long spuriousWakeupDeadlineNs = 0L;
        int tinyPollCount = 0;
        long tinyPollStartNs = 0L; int clockReadsSinceTinyPoll = 0; // A2:TIME-07
        long pctBand = 0L;
        long pctSubprio = 0L;
        int clinitDepth = 0;
        /** Nested thread-body frames (subclass run() -> super.run()); only the 1 -> 0 exit finishes the thread. */
        int bodyDepth = 0;
        int jdkMonitorCallbackDepth = 0;
        int shadowLockDepth = 0;
        int consecutiveSteps = 0;
        int consecutiveSyncSteps = 0;
        int spinStepCount = 0;
        int nonSpinSteps = 0;
        final RewindNonProgress nonProgress = new RewindNonProgress();
        int nonProgressDemoteMark = 0;
        volatile boolean waitingInScheduler = false;
        volatile boolean yieldedByWatchdog = false;
        volatile boolean schedulerClearedInterrupt = false;
        volatile Object parkBlocker = null;
        volatile Object waitingCf = null;
        /** Reactor wait key (RewindIoReactor Dir/Listener/SELECTORS_KEY) while virtually blocked in {@link #awaitIoReady}. */
        Object ioWaitKey;
        BooleanSupplier ioReadyPredicate = null;
        SelectorWaitState selectorWaitState = null;
        /** Socket to close on abort while this thread performs a real blocking socket call (F-NET-02). */
        volatile Closeable ioCancel;
        boolean notifiedFromWait;
        boolean interruptibleWait;
        List<ThreadState> waitQueue;
        boolean adopted = false;
        boolean idleInExternalPool = false;
        int externalTaskDepth = 0;
        int stepLease = 0;
        int leasedCount = 0;
        final EventKind[] leaseKinds = new EventKind[64];
        final int[] leaseOpCodes = new int[64];
        final String[] leaseOps = new String[64];
        final String[] leaseLocs = new String[64];
        final String[] leaseRes = new String[64];
        final Object[] leaseReadTargets = new Object[64];
        Object pendingReadTarget = null;
        final Condition turnCond;

        ThreadState(int id, Thread javaThread, Condition turnCond) {
            this.id = id;
            this.tid = "T" + id;
            this.javaThread = javaThread;
            this.turnCond = turnCond;
        }
    }

    private static final class SelectorWaitState {
        final Selector selector;
        volatile boolean probeRequested = false;
        volatile long probedAtEpoch = 0L;

        SelectorWaitState(Selector selector) {
            this.selector = selector;
        }
    }

    static final class VirtualMonitor {
        final String id;
        ThreadState owner = null;
        int recursion = 0;
        long[] releaseHb = null;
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
        final boolean transferHb;
        final WeakReference<RewindReentrantLock> realLockRef;
        volatile ThreadState owner = null;
        int holdCount = 0;
        long[] releaseHb = null;
        final List<ThreadState> waiters = new ArrayList<>();
        // F-RTSOUND-03: holds of threads whose Condition.await was cut short by an abort while another thread
        // owned the lock. Only populated after abort; never consulted by live scheduling.
        java.util.IdentityHashMap<Thread, Integer> unwindHolds = null;

        VirtualLock(String id, boolean fair) {
            this(id, fair, false, true, null);
        }

        VirtualLock(String id, boolean fair, boolean internal, boolean transferHb, RewindReentrantLock realLock) {
            this.transferHb = transferHb;
            this.id = id;
            this.fair = fair;
            this.internal = internal;
            this.realLockRef = realLock != null ? new WeakReference<>(realLock) : null;
        }

        boolean isRealLockHeldByOther() {
            if (realLockRef == null) {
                return false;
            }
            RewindReentrantLock rl = realLockRef.get();
            return rl != null && rl.isRealHeldByOther();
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

    private static final Set<String> INTERNAL_THREAD_NAMES = Collections.unmodifiableSet(new HashSet<>(Arrays.asList(
            "Finalizer",
            "Reference Handler",
            "Signal Dispatcher",
            "Notification Thread",
            "Common-Cleaner",
            "Attach Listener",
            "DestroyJavaVM",
            "Coroutines Debugger Cleaner",
            "junit-jupiter-timeout-watcher"
    )));

    private static final Set<String> REWIND_RUNTIME_INTERNAL_THREAD_NAMES = Collections.unmodifiableSet(new HashSet<>(Arrays.asList(
            "rewind-watchdog",
            "rewind-parent-guard",
            "rewind-stdin-sentinel",
            "rewind-wall-timeout-halt",
            "rewind-shutdown-flush",
            "rewind-exit-guard",
            "rewind-abort-supervisor",
            "rewind-abort-finalizer",
            "rewind-fault-telemetry-shutdown",
            "rewind-profile-sampler",
            "rewind-profile-shutdown",
            "rewind-tier1",
            "rewind-session-report",
            "rewind-sync-sketch-shutdown",
            "rewind-httpserver-stop",
            "rewind-io-helper",
            "rewind-timer-noop"
    )));

    private static final ReferenceQueue<Thread> RUNTIME_INTERNAL_THREAD_QUEUE = new ReferenceQueue<>();
    private static final Map<WeakThreadKey, Boolean> REGISTERED_RUNTIME_INTERNAL_THREADS = new HashMap<>();

    private static final class WeakThreadKey extends WeakReference<Thread> {
        private final int hash;

        WeakThreadKey(Thread thread, ReferenceQueue<Thread> queue) {
            super(thread, queue);
            this.hash = System.identityHashCode(thread);
        }

        WeakThreadKey(Thread thread) {
            super(thread);
            this.hash = System.identityHashCode(thread);
        }

        @Override
        public int hashCode() {
            return hash;
        }

        @Override
        public boolean equals(Object obj) {
            if (this == obj) return true;
            if (!(obj instanceof WeakThreadKey)) return false;
            Thread mine = get();
            Thread other = ((WeakThreadKey) obj).get();
            return mine != null && mine == other;
        }
    }

    private static void expungeRuntimeInternalThreadsLocked() {
        WeakThreadKey ref;
        while ((ref = (WeakThreadKey) RUNTIME_INTERNAL_THREAD_QUEUE.poll()) != null) {
            REGISTERED_RUNTIME_INTERNAL_THREADS.remove(ref);
        }
    }

    public static void registerRuntimeInternalThread(Thread thread) {
        if (thread == null) {
            return;
        }
        synchronized (REGISTERED_RUNTIME_INTERNAL_THREADS) {
            expungeRuntimeInternalThreadsLocked();
            REGISTERED_RUNTIME_INTERNAL_THREADS.put(
                    new WeakThreadKey(thread, RUNTIME_INTERNAL_THREAD_QUEUE), Boolean.TRUE);
        }
    }

    static boolean isRegisteredRuntimeInternalThread(Thread thread) {
        if (thread == null) {
            return false;
        }
        synchronized (REGISTERED_RUNTIME_INTERNAL_THREADS) {
            expungeRuntimeInternalThreadsLocked();
            return REGISTERED_RUNTIME_INTERNAL_THREADS.containsKey(new WeakThreadKey(thread));
        }
    }

    static boolean isRewindInternalBypassThread(Thread thread) {
        return (thread instanceof RewindThread && ((RewindThread) thread).isInternalJvmBypass())
                || isRegisteredRuntimeInternalThread(thread);
    }

    static boolean isRewindRuntimeInternalThread(String name) {
        return name != null && REWIND_RUNTIME_INTERNAL_THREAD_NAMES.contains(name);
    }

    static boolean isJvmInternalThread(String name) {
        if (name == null) {
            return false;
        }
        return INTERNAL_THREAD_NAMES.contains(name)
                || "process reaper".equals(name)
                || name.startsWith("process reaper")
                || name.startsWith("ByteBuddy")
                || name.startsWith("byte-buddy")
                || name.contains("ByteBuddyAgent")
                || name.startsWith("junit-jupiter-timeout-watcher")
                || isJvmSignalHandlerThread(name)
                || name.startsWith("Cleaner-")
                || "com.google.common.base.internal.Finalizer".equals(name)
                || "Native reference cleanup thread".equals(name)
                || "com.amazon.corretto.crypto.provider.Janitor".equals(name)
                || name.startsWith("com.amazon.corretto.crypto.provider.Janitor$")
                || "kotlinx.coroutines.debug.internal.DebugProbesImpl".equals(name)
                || name.startsWith("kotlinx.coroutines.debug.internal.DebugProbesImpl$");
    }

    private static boolean isJvmSignalHandlerThread(String name) {
        if (name == null || !name.startsWith("SIG") || !name.endsWith(" handler")) {
            return false;
        }
        int end = name.length() - " handler".length();
        if (end <= 3) {
            return false;
        }
        for (int i = 3; i < end; i++) {
            char c = name.charAt(i);
            if (!((c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9'))) {
                return false;
            }
        }
        return true;
    }

    private static boolean isLoggingHousekeepingThreadName(String name) {
        if (name == null) {
            return false;
        }
        if (name.startsWith("logback-")) {
            int prefixLen = "logback-".length();
            if (name.length() <= prefixLen) {
                return false;
            }
            for (int i = prefixLen; i < name.length(); i++) {
                char c = name.charAt(i);
                if (c < '0' || c > '9') {
                    return false;
                }
            }
            return true;
        }
        return name.startsWith("Log4j2-TF-") || name.startsWith("Log4j2-AsyncLoggerConfig-");
    }

    private static final String[] JVM_TRUSTED_STACK_PREFIXES = {
            "java.", "javax.", "jdk.", "sun.", "com.sun.", "apple."
    };
    private static final String[] CLEANER_REQUIRED_STACK_PREFIXES = {
            "jdk.internal.ref.CleanerImpl", "sun.misc.Cleaner"
    };
    private static final String[] PROCESS_REAPER_REQUIRED_STACK_PREFIXES = {
            "java.lang.ProcessHandleImpl",
            "java.lang.ProcessImpl",
            "java.lang.UNIXProcess",
            "java.util.concurrent.ThreadPoolExecutor$Worker"
    };
    private static final String[] SIGNAL_REQUIRED_STACK_PREFIXES = {
            "jdk.internal.misc.Signal", "sun.misc.Signal"
    };
    private static final String[] LOG4J_TRUSTED_STACK_PREFIXES = {
            "java.", "javax.", "jdk.", "sun.", "org.apache.logging.log4j.", "com.lmax.disruptor."
    };
    private static final String[] LOG4J_REQUIRED_STACK_PREFIXES = {
            "org.apache.logging.log4j.", "com.lmax.disruptor."
    };
    private static final String[] LOGBACK_TRUSTED_STACK_PREFIXES = {
            "java.", "javax.", "jdk.", "sun.", "ch.qos.logback."
    };
    private static final String[] LOGBACK_REQUIRED_STACK_PREFIXES = {
            "ch.qos.logback."
    };
    private static final String[] JUNIT_TIMEOUT_TRUSTED_STACK_PREFIXES = {
            "java.", "javax.", "jdk.", "sun.", "org.junit."
    };
    private static final String[] JUNIT_TIMEOUT_REQUIRED_STACK_PREFIXES = {
            "org.junit.jupiter."
    };
    private static final String[] EXECUTOR_WORKER_STACK_PREFIXES = {
            "java.util.concurrent.ThreadPoolExecutor$Worker"
    };
    private static final String[] BYTEBUDDY_TRUSTED_STACK_PREFIXES = {
            "java.", "javax.", "jdk.", "sun.", "net.bytebuddy.", "java.lang.instrument."
    };
    private static final String[] BYTEBUDDY_REQUIRED_STACK_PREFIXES = {
            "net.bytebuddy."
    };
    private static final String[] GUAVA_TRUSTED_STACK_PREFIXES = {
            "java.", "javax.", "jdk.", "sun.", "com.google.common."
    };
    private static final String[] GUAVA_REQUIRED_STACK_PREFIXES = {
            "com.google.common.base.internal.Finalizer"
    };
    private static final String[] CORRETTO_TRUSTED_STACK_PREFIXES = {
            "java.", "javax.", "jdk.", "sun.", "com.amazon.corretto."
    };
    private static final String[] CORRETTO_REQUIRED_STACK_PREFIXES = {
            "com.amazon.corretto.crypto.provider.Janitor"
    };
    private static final String[] COROUTINES_TRUSTED_STACK_PREFIXES = {
            "java.", "javax.", "jdk.", "sun.", "kotlinx.coroutines.", "kotlin."
    };
    private static final String[] COROUTINES_REQUIRED_STACK_PREFIXES = {
            "kotlinx.coroutines."
    };
    private static final String[] NATIVE_REF_CLEANUP_TRUSTED_PREFIXES = {
            "java.", "javax.", "jdk.", "sun.", "io.netty.", "org.rocksdb.", "org.bytedeco."
    };
    private static final String[] NATIVE_REF_CLEANUP_REQUIRED_PREFIXES = {
            "io.netty.", "org.rocksdb.", "org.bytedeco."
    };
    private static final String[] REWIND_SELF_INSPECT_CLASSES = {
            "dev.rewind.rt.RewindScheduler",
            "dev.rewind.rt.RewindHooks",
            "dev.rewind.rt.RewindVarHandles",
            "dev.rewind.rt.RewindAsyncBoundary",
            "dev.rewind.rt.RewindExecutor",
            "dev.rewind.rt.RewindFutureTask",
            "dev.rewind.rt.RewindThreadPoolExecutor",
            "dev.rewind.rt.RewindIoReactor",
            "dev.rewind.rt.StateSnapshot"
    };

    private static boolean isRootSystemThreadGroup(ThreadGroup tg) {
        return tg != null && tg.getParent() == null && "system".equals(tg.getName());
    }

    private static boolean isBootstrapInnocuousThread(Class<?> cls) {
        if (cls == null || cls.getClassLoader() != null) {
            return false;
        }
        String clsName = cls.getName();
        return "jdk.internal.misc.InnocuousThread".equals(clsName)
                || "sun.misc.InnocuousThread".equals(clsName);
    }

    private static boolean isJdkInnocuousOrSystemThreadGroup(ThreadGroup tg) {
        if (isRootSystemThreadGroup(tg)) {
            return true;
        }
        return tg != null
                && "InnocuousThreadGroup".equals(tg.getName())
                && isRootSystemThreadGroup(tg.getParent());
    }

    private static boolean isRewindInspectFrame(String clsName) {
        if (clsName == null) {
            return false;
        }
        for (int i = 0; i < REWIND_SELF_INSPECT_CLASSES.length; i++) {
            String base = REWIND_SELF_INSPECT_CLASSES[i];
            if (clsName.equals(base) || clsName.startsWith(base + "$")) {
                return true;
            }
        }
        return false;
    }

    private static StackTraceElement[] resolveStackForInternalCheck(Thread t, StackTraceElement[] provided) {
        if (provided != null) {
            return provided;
        }
        if (t == null || !t.isAlive()) {
            return new StackTraceElement[0];
        }
        try {
            StackTraceElement[] st = t.getStackTrace();
            return st != null ? st : new StackTraceElement[0];
        } catch (SecurityException ignored) {
            return new StackTraceElement[0];
        }
    }

    private static int firstAppFrameOffset(Thread t, StackTraceElement[] stack) {
        int i = 0;
        if (t == Thread.currentThread()) {
            while (i < stack.length) {
                String cls = stack[i].getClassName();
                String method = stack[i].getMethodName();
                if (("java.lang.Thread".equals(cls) && ("getStackTrace".equals(method) || "dumpThreads".equals(method)))
                        || isRewindInspectFrame(cls)) {
                    i++;
                } else {
                    break;
                }
            }
        }
        return i;
    }

    private static boolean hasPrefixInList(String clsName, String[] prefixes) {
        if (clsName == null) {
            return false;
        }
        for (int i = 0; i < prefixes.length; i++) {
            if (clsName.startsWith(prefixes[i])) {
                return true;
            }
        }
        return false;
    }

    private static boolean isEmptyAppStack(Thread t, StackTraceElement[] stack) {
        return firstAppFrameOffset(t, stack) >= stack.length;
    }

    private static boolean hasTrustedStack(
            Thread t,
            StackTraceElement[] stack,
            String[] allowedPrefixes,
            String[] requiredAnyPrefixes
    ) {
        int start = firstAppFrameOffset(t, stack);
        if (start >= stack.length) {
            return false;
        }
        boolean matchedRequired = (requiredAnyPrefixes == null || requiredAnyPrefixes.length == 0);
        for (int i = start; i < stack.length; i++) {
            String cls = stack[i].getClassName();
            if (!hasPrefixInList(cls, allowedPrefixes)) {
                return false;
            }
            if (!matchedRequired && hasPrefixInList(cls, requiredAnyPrefixes)) {
                matchedRequired = true;
            }
        }
        return matchedRequired;
    }

    private static boolean isClassPresent(String binaryName, ClassLoader tccl) {
        if (tccl != null) {
            try {
                Class.forName(binaryName, false, tccl);
                return true;
            } catch (Throwable ignored) {
            }
        }
        try {
            Class.forName(binaryName, false, RewindScheduler.class.getClassLoader());
            return true;
        } catch (Throwable ignored) {
            return false;
        }
    }

    static boolean isJvmInternalThreadObj(Thread t) {
        return isJvmInternalThreadObj(t, null);
    }

    static boolean isJvmInternalThreadObj(Thread t, StackTraceElement[] providedStack) {
        if (t == null) {
            return false;
        }
        if (isRewindInternalBypassThread(t)) {
            return true;
        }
        if (t instanceof RewindThread) {
            return false;
        }
        String name = t.getName();
        Class<?> cls = t.getClass();
        String clsName = cls.getName();
        ThreadGroup tg = t.getThreadGroup();

        if ("Finalizer".equals(name)) {
            return t.isDaemon()
                    && cls.getClassLoader() == null
                    && "java.lang.ref.Finalizer$FinalizerThread".equals(clsName)
                    && isRootSystemThreadGroup(tg);
        }
        if ("Reference Handler".equals(name)) {
            return t.isDaemon()
                    && cls.getClassLoader() == null
                    && "java.lang.ref.Reference$ReferenceHandler".equals(clsName)
                    && isRootSystemThreadGroup(tg);
        }
        if ("Common-Cleaner".equals(name) || (name != null && name.startsWith("Cleaner-"))) {
            if (!t.isDaemon()) {
                return false;
            }
            if (isBootstrapInnocuousThread(cls) && isJdkInnocuousOrSystemThreadGroup(tg)) {
                return true;
            }
            if (!t.isAlive()) {
                return false;
            }
            StackTraceElement[] stack = resolveStackForInternalCheck(t, providedStack);
            return hasTrustedStack(t, stack, JVM_TRUSTED_STACK_PREFIXES, CLEANER_REQUIRED_STACK_PREFIXES);
        }
        if ("Signal Dispatcher".equals(name)
                || "Notification Thread".equals(name)
                || "Attach Listener".equals(name)) {
            if (!t.isDaemon() || cls != Thread.class || !isRootSystemThreadGroup(tg) || !t.isAlive()) {
                return false;
            }
            StackTraceElement[] stack = resolveStackForInternalCheck(t, providedStack);
            return isEmptyAppStack(t, stack);
        }
        if ("DestroyJavaVM".equals(name)) {
            if (cls != Thread.class || !t.isAlive()) {
                return false;
            }
            StackTraceElement[] stack = resolveStackForInternalCheck(t, providedStack);
            return isEmptyAppStack(t, stack);
        }
        if (name != null && ("process reaper".equals(name) || name.startsWith("process reaper"))) {
            if (!t.isDaemon()
                    || !(cls == Thread.class || isBootstrapInnocuousThread(cls))
                    || !isJdkInnocuousOrSystemThreadGroup(tg)
                    || !t.isAlive()) {
                return false;
            }
            StackTraceElement[] stack = resolveStackForInternalCheck(t, providedStack);
            return hasTrustedStack(t, stack, JVM_TRUSTED_STACK_PREFIXES, PROCESS_REAPER_REQUIRED_STACK_PREFIXES);
        }
        if (isJvmSignalHandlerThread(name)) {
            if (cls != Thread.class || !t.isAlive()) {
                return false;
            }
            StackTraceElement[] stack = resolveStackForInternalCheck(t, providedStack);
            return hasTrustedStack(t, stack, JVM_TRUSTED_STACK_PREFIXES, SIGNAL_REQUIRED_STACK_PREFIXES);
        }
        if (name != null && (name.startsWith("Log4j2-TF-")
                || name.startsWith("Log4j2-AsyncLoggerConfig-")
                || (name.startsWith("Log4j2-") && clsName.startsWith("org.apache.logging.log4j.")))) {
            if (!t.isDaemon()) {
                return false;
            }
            boolean isLog4jClass = clsName.startsWith("org.apache.logging.log4j.");
            if (!t.isAlive()) {
                return isLog4jClass;
            }
            StackTraceElement[] stack = resolveStackForInternalCheck(t, providedStack);
            if (isLog4jClass) {
                return hasTrustedStack(t, stack, LOG4J_TRUSTED_STACK_PREFIXES, null);
            }
            return hasTrustedStack(t, stack, LOG4J_TRUSTED_STACK_PREFIXES, LOG4J_REQUIRED_STACK_PREFIXES);
        }
        if (isLoggingHousekeepingThreadName(name)) {
            // Only logback-<digits> reaches here (Log4j2-* handled above).
            if (!t.isDaemon() || !t.isAlive()) {
                return false;
            }
            StackTraceElement[] stack = resolveStackForInternalCheck(t, providedStack);
            if (hasTrustedStack(t, stack, LOGBACK_TRUSTED_STACK_PREFIXES, LOGBACK_REQUIRED_STACK_PREFIXES)) {
                return true;
            }
            return isClassPresent("ch.qos.logback.core.Context", t.getContextClassLoader())
                    && hasTrustedStack(t, stack, LOGBACK_TRUSTED_STACK_PREFIXES, EXECUTOR_WORKER_STACK_PREFIXES);
        }
        if (name != null && name.startsWith("junit-jupiter-timeout-watcher")) {
            if (cls != Thread.class || !t.isAlive() || t.getPriority() != Thread.MAX_PRIORITY) {
                return false;
            }
            StackTraceElement[] stack = resolveStackForInternalCheck(t, providedStack);
            if (hasTrustedStack(t, stack, JUNIT_TIMEOUT_TRUSTED_STACK_PREFIXES, JUNIT_TIMEOUT_REQUIRED_STACK_PREFIXES)) {
                return true;
            }
            return isClassPresent("org.junit.jupiter.engine.extension.TimeoutExtension", t.getContextClassLoader())
                    && hasTrustedStack(t, stack, JUNIT_TIMEOUT_TRUSTED_STACK_PREFIXES, EXECUTOR_WORKER_STACK_PREFIXES);
        }
        if (name != null && (name.startsWith("ByteBuddy")
                || name.startsWith("byte-buddy")
                || name.contains("ByteBuddyAgent"))) {
            if (!t.isAlive()) {
                return false;
            }
            StackTraceElement[] stack = resolveStackForInternalCheck(t, providedStack);
            return hasTrustedStack(t, stack, BYTEBUDDY_TRUSTED_STACK_PREFIXES, BYTEBUDDY_REQUIRED_STACK_PREFIXES);
        }
        if ("com.google.common.base.internal.Finalizer".equals(name)) {
            if (!t.isDaemon()) {
                return false;
            }
            boolean isGuavaFinalizerClass = "com.google.common.base.internal.Finalizer".equals(clsName);
            if (!t.isAlive()) {
                return isGuavaFinalizerClass;
            }
            StackTraceElement[] stack = resolveStackForInternalCheck(t, providedStack);
            if (isGuavaFinalizerClass) {
                return hasTrustedStack(t, stack, GUAVA_TRUSTED_STACK_PREFIXES, null);
            }
            return hasTrustedStack(t, stack, GUAVA_TRUSTED_STACK_PREFIXES, GUAVA_REQUIRED_STACK_PREFIXES);
        }
        if (name != null && ("com.amazon.corretto.crypto.provider.Janitor".equals(name)
                || name.startsWith("com.amazon.corretto.crypto.provider.Janitor$"))) {
            if (!t.isDaemon() || !t.isAlive()) {
                return false;
            }
            StackTraceElement[] stack = resolveStackForInternalCheck(t, providedStack);
            return hasTrustedStack(t, stack, CORRETTO_TRUSTED_STACK_PREFIXES, CORRETTO_REQUIRED_STACK_PREFIXES);
        }
        if (name != null && ("Coroutines Debugger Cleaner".equals(name)
                || "kotlinx.coroutines.debug.internal.DebugProbesImpl".equals(name)
                || name.startsWith("kotlinx.coroutines.debug.internal.DebugProbesImpl$"))) {
            if (!t.isDaemon() || !t.isAlive()) {
                return false;
            }
            StackTraceElement[] stack = resolveStackForInternalCheck(t, providedStack);
            return hasTrustedStack(t, stack, COROUTINES_TRUSTED_STACK_PREFIXES, COROUTINES_REQUIRED_STACK_PREFIXES);
        }
        if ("Native reference cleanup thread".equals(name)) {
            if (!t.isDaemon() || !t.isAlive()) {
                return false;
            }
            StackTraceElement[] stack = resolveStackForInternalCheck(t, providedStack);
            return hasTrustedStack(t, stack, NATIVE_REF_CLEANUP_TRUSTED_PREFIXES, NATIVE_REF_CLEANUP_REQUIRED_PREFIXES);
        }
        if (t.isDaemon() && isRootSystemThreadGroup(tg)) {
            if (cls.getClassLoader() == null && cls != Thread.class) {
                return true;
            }
            if (!t.isAlive()) {
                return false;
            }
            StackTraceElement[] stack = resolveStackForInternalCheck(t, providedStack);
            return isEmptyAppStack(t, stack) || hasTrustedStack(t, stack, JVM_TRUSTED_STACK_PREFIXES, null);
        }
        return false;
    }

    static boolean isBridgedHttpThread(String name) {
        if (name == null) {
            return false;
        }
        return "HTTP-Dispatcher".equals(name)
                || name.startsWith("HTTP-Dispatcher")
                || "idle-timeout-task".equals(name)
                || "req-rsp-timeout-task".equals(name)
                || "Keep-Alive-Timer".equals(name)
                || "Keep-Alive-SocketCleaner".equals(name)
                || (name.startsWith("HttpClient-") && name.endsWith("-SelectorManager"));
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

    public static volatile Thread FAST_SINGLE_THREAD = null;
    public static final Object UNKNOWN_OLD_VALUE = new Object();
    private static volatile boolean active = false;
    private static volatile boolean externalBoundaryActive = false;
    private static volatile boolean subprocessBoundaryActive = false;
    private static volatile boolean hermeticFsBoundaryActive = false;
    private static volatile boolean listdirShuffleBoundaryActive = false;
    private static volatile boolean checkResourceLeaksBoundaryActive = false;
    private static volatile boolean seedEntropyBoundaryActive = false;
    private static volatile boolean detectRacesBoundaryActive = false;
    private static volatile boolean staleReadsBoundaryActive = false;
    public static volatile boolean COLLECTION_SHUFFLE_ACTIVE = false;
    public static volatile boolean CHECK_STATIC_MUTATION_ACTIVE = false;
    public static volatile boolean DETECT_PORT_LEAKS_ACTIVE = false;
    public static volatile boolean DETECT_CHECK_THEN_ACT_ACTIVE = false;
    public static volatile boolean DETECT_FRAGILE_ASSERTS_ACTIVE = false;
    public static volatile boolean MANIFEST_ACTIVE = false;
    private static RewindScheduler currentInstance = null;

    public static boolean isActive() {
        if (!active) {
            return false;
        }
        if (isInSchedulerInternal()) {
            return false;
        }
        return FOREIGN_ASYNC_THREADS.get() == 0 || !inForeignAsyncWork();
    }

    // ---- A2:WARM-05: async work created by an earlier session runs as unmanaged foreign work ----

    private static final java.util.concurrent.atomic.AtomicLong SESSION_GENERATION_SEQ =
            new java.util.concurrent.atomic.AtomicLong();
    /** Threads currently inside {@link #enterForeignAsyncWork}; 0 keeps {@link #isActive} a single extra read. */
    private static final AtomicInteger FOREIGN_ASYNC_THREADS = new AtomicInteger();
    private static final ThreadLocal<int[]> FOREIGN_ASYNC_DEPTH = new ThreadLocal<>();

    /** Non-RewindThread subclasses currently inside scheduler-internal Condition.await() waits. */
    private static final AtomicInteger SCHED_INTERNAL_THREADS = new AtomicInteger();
    private static final ThreadLocal<int[]> SCHED_INTERNAL_DEPTH = new ThreadLocal<>();

    private static boolean inSchedulerInternalTls() {
        int[] d = SCHED_INTERNAL_DEPTH.get();
        return d != null && d[0] > 0;
    }

    static boolean isInSchedulerInternal() {
        Thread curr = Thread.currentThread();
        if (curr instanceof RewindThread && ((RewindThread) curr).isInSchedulerInternal()) {
            return true;
        }
        return SCHED_INTERNAL_THREADS.get() != 0 && inSchedulerInternalTls();
    }

    static void enterSchedulerInternal() {
        Thread curr = Thread.currentThread();
        if (curr instanceof RewindThread) {
            ((RewindThread) curr).enterSchedulerInternal();
            return;
        }
        if (curr.getClass() == Thread.class) {
            return;
        }
        int[] d = SCHED_INTERNAL_DEPTH.get();
        if (d == null) {
            d = new int[1];
            SCHED_INTERNAL_DEPTH.set(d);
        }
        if (d[0]++ == 0) {
            SCHED_INTERNAL_THREADS.incrementAndGet();
        }
    }

    static void exitSchedulerInternal() {
        Thread curr = Thread.currentThread();
        if (curr instanceof RewindThread) {
            ((RewindThread) curr).exitSchedulerInternal();
            return;
        }
        if (curr.getClass() == Thread.class) {
            return;
        }
        int[] d = SCHED_INTERNAL_DEPTH.get();
        if (d != null && d[0] > 0 && --d[0] == 0) {
            SCHED_INTERNAL_DEPTH.remove();
            SCHED_INTERNAL_THREADS.decrementAndGet();
        }
    }

    private static void awaitSchedulerCondition(Condition cond) throws InterruptedException {
        enterSchedulerInternal();
        try {
            cond.await();
        } finally {
            exitSchedulerInternal();
        }
    }

    private static boolean awaitSchedulerCondition(Condition cond, long time, TimeUnit unit)
            throws InterruptedException {
        enterSchedulerInternal();
        try {
            return cond.await(time, unit);
        } finally {
            exitSchedulerInternal();
        }
    }

    private static long awaitSchedulerConditionNanos(Condition cond, long nanos)
            throws InterruptedException {
        enterSchedulerInternal();
        try {
            return cond.awaitNanos(nanos);
        } finally {
            exitSchedulerInternal();
        }
    }

    private static boolean rawIsInterrupted(Thread t) {
        if (t == null) {
            return false;
        }
        if (t instanceof RewindThread) {
            return ((RewindThread) t).rewindRawIsInterrupted();
        }
        if (t.getClass() == Thread.class) {
            return t.isInterrupted();
        }
        enterSchedulerInternal();
        try {
            return t.isInterrupted();
        } finally {
            exitSchedulerInternal();
        }
    }

    /** True while the current thread runs a task/callback created by a session other than the active one. */
    public static boolean inForeignAsyncWork() {
        int[] d = FOREIGN_ASYNC_DEPTH.get();
        return d != null && d[0] > 0;
    }

    /**
     * Marks the current thread as running foreign async work: {@link #isActive()} is false and {@link #current()}
     * is null on this thread until the matching {@link #exitForeignAsyncWork()}, so every hook inside is inert.
     */
    public static void enterForeignAsyncWork() {
        int[] d = FOREIGN_ASYNC_DEPTH.get();
        if (d == null) {
            d = new int[1];
            FOREIGN_ASYNC_DEPTH.set(d);
        }
        if (d[0]++ == 0) {
            FOREIGN_ASYNC_THREADS.incrementAndGet();
        }
    }

    public static void exitForeignAsyncWork() {
        int[] d = FOREIGN_ASYNC_DEPTH.get();
        if (d != null && d[0] > 0 && --d[0] == 0) {
            FOREIGN_ASYNC_DEPTH.remove();
            FOREIGN_ASYNC_THREADS.decrementAndGet();
        }
    }

    /** Generation of the session active now, as seen by this thread (0 = none). */
    public static long currentSessionGeneration() {
        RewindScheduler s = current();
        return s != null ? s.sessionGeneration : 0L;
    }

    public static boolean isExternalBoundaryActive() {
        return isActive() && externalBoundaryActive;
    }

    public static boolean isSubprocessBoundaryActive() {
        return isActive() && subprocessBoundaryActive;
    }

    public static boolean isHermeticFsActive() {
        return isActive() && hermeticFsBoundaryActive;
    }

    public static boolean isListdirShuffleActive() {
        return isActive() && listdirShuffleBoundaryActive;
    }

    public static boolean isCheckResourceLeaksActive() {
        return isActive() && checkResourceLeaksBoundaryActive;
    }

    public static boolean isSeedEntropyActive() {
        return isActive() && seedEntropyBoundaryActive;
    }

    public static boolean isDetectRacesActive() {
        return isActive() && detectRacesBoundaryActive;
    }

    public static boolean isStaleReadsActive() {
        return isActive() && staleReadsBoundaryActive;
    }

    public static boolean isCollectionShuffleActive() {
        return isActive() && COLLECTION_SHUFFLE_ACTIVE;
    }

    public static boolean isCheckStaticMutationActive() {
        return isActive() && CHECK_STATIC_MUTATION_ACTIVE;
    }

    public static boolean isDetectPortLeaksActive() {
        return isActive() && DETECT_PORT_LEAKS_ACTIVE;
    }

    public static boolean isDetectCheckThenActActive() {
        return isActive() && DETECT_CHECK_THEN_ACT_ACTIVE;
    }

    public static boolean isDetectFragileAssertsActive() {
        return isActive() && DETECT_FRAGILE_ASSERTS_ACTIVE;
    }

    public static boolean isManifestActive() {
        return isActive() && MANIFEST_ACTIVE;
    }

    public static boolean isFragileAssertsEnabled() {
        return isActive() && DETECT_FRAGILE_ASSERTS_ACTIVE;
    }

    public static boolean isDetectCheckThenActEnabled() {
        return isActive() && DETECT_CHECK_THEN_ACT_ACTIVE;
    }

    public static boolean isDetectPortLeaksEnabled() {
        return isActive() && DETECT_PORT_LEAKS_ACTIVE;
    }

    public static void touchHeartbeat() {
        if (isInSchedulerInternal() || (FOREIGN_ASYNC_THREADS.get() != 0 && inForeignAsyncWork())) {
            return;
        }
        RewindScheduler sched = currentInstance;
        if (sched != null) {
            sched.heartbeatSeq++;
        }
    }

    public static RewindScheduler current() {
        RewindScheduler s = currentInstance;
        if (s != null && (isInSchedulerInternal()
                || (FOREIGN_ASYNC_THREADS.get() != 0 && inForeignAsyncWork()))) {
            return null;
        }
        return s;
    }

    /** Unique per scheduler instance in this JVM; captured by async tokens and callback wrappers (A2:WARM-05). */
    private final long sessionGeneration = SESSION_GENERATION_SEQ.incrementAndGet();
    /** Guarded by schedLock. Tasks/callbacks of earlier sessions that ran while this session was active. */
    private int lateForeignAsyncTasks = 0;
    private String lateForeignAsyncFirstLoc = null;

    public long sessionGeneration() {
        return sessionGeneration;
    }

    /**
     * Records, without emitting an event (the run's eventHash must not depend on what an earlier session left
     * behind), that work created by an earlier session ran while this session was active.
     */
    public void recordLateForeignAsyncTask(String loc) {
        schedLock.lock();
        try {
            if (finished) {
                return;
            }
            lateForeignAsyncTasks++;
            if (lateForeignAsyncFirstLoc == null) {
                lateForeignAsyncFirstLoc = loc != null ? loc : "";
            }
        } finally {
            schedLock.unlock();
        }
    }

    private final SessionConfig config;
    private final ZoneId virtualZoneId;
    private final Locale virtualLocale;
    private final long baseWallEpochMs;
    /** F-PREEMPT-15: the active clock-epoch preset's boundary instant (epoch ms), or {@link Long#MIN_VALUE}. */
    private final long wallEdgeMs;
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
        static final class WeakIdentityKey<K> extends WeakReference<K> {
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

        void remove(K key) {
            if (key == null) return;
            expungeStale();
            map.remove(new WeakIdentityKey<>(key, null));
        }

        Collection<V> values() {
            expungeStale();
            return map.values();
        }

        void clear() {
            map.clear();
            while (queue.poll() != null) {
                // drain stale keys
            }
        }

        void removeIfValue(java.util.function.Predicate<V> filter) {
            expungeStale();
            map.values().removeIf(filter);
        }
    }

    /**
     * Concurrent identity-keyed set backed by weak identity keys so Thread/Object
     * membership never invokes user hashCode()/equals() or retains dead instances.
     */
    static final class ConcurrentWeakIdentitySet<T> {
        private final ReferenceQueue<T> queue = new ReferenceQueue<>();
        private final ConcurrentHashMap<WeakIdentityMap.WeakIdentityKey<T>, Boolean> map =
                new ConcurrentHashMap<>();

        @SuppressWarnings("unchecked")
        void expungeStale() {
            WeakIdentityMap.WeakIdentityKey<T> ref;
            while ((ref = (WeakIdentityMap.WeakIdentityKey<T>) queue.poll()) != null) {
                map.remove(ref);
            }
        }

        boolean add(T item) {
            if (item == null) {
                return false;
            }
            expungeStale();
            return map.putIfAbsent(new WeakIdentityMap.WeakIdentityKey<>(item, queue), Boolean.TRUE) == null;
        }

        boolean contains(T item) {
            if (item == null) {
                return false;
            }
            return map.containsKey(new WeakIdentityMap.WeakIdentityKey<>(item, null));
        }

        boolean remove(T item) {
            if (item == null) {
                return false;
            }
            expungeStale();
            return map.remove(new WeakIdentityMap.WeakIdentityKey<>(item, null)) != null;
        }

        boolean isEmpty() {
            return map.isEmpty();
        }

        void removeIf(java.util.function.Predicate<? super T> filter) {
            expungeStale();
            map.keySet().removeIf(k -> {
                T item = k.get();
                return item == null || filter.test(item);
            });
        }

        void clear() {
            map.clear();
            while (queue.poll() != null) {
                // drain stale keys
            }
        }
    }

    private final IdentityHashMap<Thread, ThreadState> threadMap = new IdentityHashMap<>();
    private final WeakIdentityMap<Thread, ThreadState> exitedThreadMap = new WeakIdentityMap<>();
    private volatile int pendingSchedulerInterruptCount = 0;
    private final ConcurrentWeakIdentitySet<Thread> pendingSchedulerInterruptThreads =
            new ConcurrentWeakIdentitySet<>();
    private final TreeMap<Integer, ThreadState> threadsById = new TreeMap<>();
    private final TreeMap<Integer, ThreadState> liveThreadsById = new TreeMap<>();
    private final WeakIdentityMap<Object, VirtualMonitor> monitors = new WeakIdentityMap<>();
    private final WeakIdentityMap<Object, VirtualMonitor> shadowMonitors = new WeakIdentityMap<>();
    private final WeakIdentityMap<Object, VirtualLock> locks = new WeakIdentityMap<>();
    private final WeakIdentityMap<Object, VirtualCondition> conditions = new WeakIdentityMap<>();
    private final WeakIdentityMap<Object, Integer> identityHashes = new WeakIdentityMap<>();
    private final WeakIdentityMap<Object, UnsafeMutationLock> activeUnsafeMutations = new WeakIdentityMap<>();
    private final WeakIdentityMap<Object, UnsafeMutationRecord> parallelUnsafeMutations = new WeakIdentityMap<>();

    private static final class UnsafeMutationLock {
        final ThreadState owner;
        int depth;
        UnsafeMutationLock(ThreadState owner) {
            this.owner = owner;
            this.depth = 1;
        }
    }

    private static final class UnsafeMutationRecord {
        final int tid;
        final long epoch;
        final long[] hbClock;
        UnsafeMutationRecord(int tid, long epoch, long[] hbClock) {
            this.tid = tid;
            this.epoch = epoch;
            this.hbClock = hbClock;
        }
    }
    private final ReferenceQueue<Object> atomicHbQueue = new ReferenceQueue<>();
    private final Map<FieldKey, HbClocks> atomicHb =
            new LinkedHashMap<FieldKey, HbClocks>(512, 0.75f, false) {
                @Override
                protected boolean removeEldestEntry(Map.Entry<FieldKey, HbClocks> eldest) {
                    return size() > MAX_RACE_FIELD_ENTRIES;
                }
            };

    private final AtomicInteger nextDefaultThreadSerial = new AtomicInteger(0);
    private final AtomicInteger nextDefaultTimerSerial = new AtomicInteger(0);

    int nextDefaultThreadSerial() {
        return nextDefaultThreadSerial.getAndIncrement();
    }

    int nextDefaultTimerSerial() {
        return nextDefaultTimerSerial.getAndIncrement();
    }

    private static final AtomicLong NEXT_SESSION_EPOCH = new AtomicLong(1L);
    private final long sessionEpoch = NEXT_SESSION_EPOCH.getAndIncrement();
    private volatile int nextThreadId = 0;
    private int nextMonitorId = 1;
    private int nextShadowMonitorId = 1;
    private int nextLockId = 1;
    private int nextCondId = 1;
    private int nextIdentityHash = 1;
    private int nextChainId = 1;
    private int nextAsyncTaskId = 1;
    private volatile int pendingExternalAsyncTasks = 0;
    private boolean partiallyControlled = false;
    private volatile boolean spontaneousThreadAdopted = false;
    private volatile int adoptedThreadsCount = 0;
    private int ignoredThreadsCount = 0;
    private boolean cleanSessionEnd = false;
    private final IdentityHashMap<Thread, Boolean> ignoredThreads = new IdentityHashMap<>();
    private final List<ThreadState> adoptedThreads = new ArrayList<>();

    private final Set<Long> baselineThreadIds = new HashSet<>();
    private final Set<String> observedUnmanagedThreadNames = new LinkedHashSet<>();
    private volatile boolean httpBridgeUsed = false;
    private final Condition externalIoCond = schedLock.newCondition();
    private final Set<Object> activeHttpServers = Collections.newSetFromMap(new IdentityHashMap<>());
    private volatile boolean hasActiveHttpServersFlag = false;
    private volatile int inFlightHttpExchanges = 0;
    private volatile int pendingExternalIoCount = 0;
    private String deferredExternalIoLoc = "";
    private String deferredExternalIoOp = "";
    private boolean deferredExternalIoSyncYield = false;
    private boolean deferredExternalIoIsHandoff = false;
    private long ioRescueEpoch = 1L;
    private final List<ThreadState> httpBridgeWorkers = new ArrayList<>();
    private final List<Runnable> pendingExternalIoTasks = new ArrayList<>();
    private final List<ExternalIoWaiter> deferredHttpClientWaiters = new ArrayList<>();

    static final class ExternalIoWaiter {
        final ThreadState threadState;
        boolean ioCompleted = false;
        boolean woken = false;

        ExternalIoWaiter(ThreadState threadState) {
            this.threadState = threadState;
        }
    }

    private int activeTid = 0;
    volatile int liveThreadCount = 1;
    private volatile int unjoinedExitedThreads = 0;
    private final AtomicInteger pendingVirtualTimers = new AtomicInteger(0);
    private volatile long step = 0L;
    private volatile long syncStep = 0L;
    private Long firstConcurrentStep = null;
    private Long lastConcurrentStep = null;
    private boolean hadUnmanaged = false;
    private boolean hadExternalIo = false;
    private boolean replayable = true;
    private boolean stepCostExpiredWhileRunnable = false;
    private String stepCostExpiredTid = "T0";
    private String stepCostExpiredLoc = "";
    private String stepCostExpiredDetail = "";
    private String resolvedSleepScaleSite = null;
    private String resolvedSleepScaleFactor = null;
    /** F-PREEMPT-14: sleep sites already starved in this run (sleep scale {@code starve}: at most once per site). */
    private final Set<String> starvedSleepSites = new HashSet<>();
    private static final long SCALE_NEVER = -1L;
    private long virtualTimeNs = 0L;
    private long nanoReadOffset = 0L;
    private boolean virtualClockJumped = false;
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
    private SplitMix64 collectionRng;
    private SplitMix64 completionRng;
    private SplitMix64 cleanerRng;
    private SplitMix64 queueDelayRng;
    private volatile long effectiveSeed = 0L;
    private boolean forkSwitched = false;
    private boolean replayReseeded = false;
    private int starveVictimTid = -1;
    private int starveStepsRemaining = 0;
    private long wallClockSkewNs = 0L;
    private long wallClockReads = 0L;
    /** F-PREEMPT-15: wall-clock reads so far, counted for the forced clock-epoch edge crossing. */
    private long wallEdgeReads = 0L;
    private int gcChaosCount = 0;
    private static final int MAX_GC_TRIGGERS = 16;
    private static final ThreadLocal<Boolean> IN_GC_CHAOS = new ThreadLocal<>();

    private boolean pctInitialized = false;
    private int forcedBoostTid = -1;
    private int forcedHoldTid = -1;
    private int forcedHoldRemaining = 0;
    private long[] changePoints = new long[0];
    private int cpCursor = 0;
    private long lowestBand = 0L;
    private static final int PCT_NON_PROGRESS_DEMOTE_STEPS = 64;
    private static final int PCT_FALLBACK_DEMOTE_MIN = 2048;
    private static final int PCT_FALLBACK_DEMOTE_MAX = 8192;
    private int pctFallbackDemoteBound = 4096;
    private long forkBaseSyncStep = 0L;
    private boolean conflictInitialized = false;
    private int conflictBudgetRemaining = 0;
    private int conflictSkipRemaining = 0;
    private final Set<String> normalizedConflictSites = new LinkedHashSet<>();
    private final Map<String, Integer> resourceFirstTid = new HashMap<>();
    private final Set<String> dynamicConflictResources = new LinkedHashSet<>();
    private RewindSurgicalStrategy surgicalStrategy = null;
    private boolean snapshotTargetStartEmitted = false;
    private boolean snapshotKeypointEmitted = false;
    private boolean committingLease = false;
    private long totalLeasedSteps = 0L;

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
    private static final Object BOOTSTRAP_LOADER_SENTINEL = new Object();

    private static final class LegacyStaticTarget {
        final WeakReference<ClassLoader> loaderRef;
        final boolean bootstrapLoader;
        final int loaderIdentityHash;
        final String owner;

        LegacyStaticTarget(ClassLoader loader, String owner) {
            this.bootstrapLoader = (loader == null);
            this.loaderRef = this.bootstrapLoader ? null : new WeakReference<>(loader);
            this.loaderIdentityHash = System.identityHashCode(loader != null ? loader : BOOTSTRAP_LOADER_SENTINEL);
            this.owner = owner != null ? owner : "";
        }

        Object weakKeyReferent() {
            return bootstrapLoader ? BOOTSTRAP_LOADER_SENTINEL : loaderRef.get();
        }
    }

    private final Map<ClassLoader, ConcurrentHashMap<String, LegacyStaticTarget>> legacyTargetsByLoader =
            new WeakHashMap<>();
    private final ConcurrentHashMap<String, LegacyStaticTarget> bootstrapLegacyTargets =
            new ConcurrentHashMap<>();

    private LegacyStaticTarget canonicalLegacyStaticTarget(ClassLoader loader, String owner) {
        String safeOwner = owner != null ? owner : "";
        ConcurrentHashMap<String, LegacyStaticTarget> byOwner;
        if (loader == null) {
            byOwner = bootstrapLegacyTargets;
        } else {
            synchronized (legacyTargetsByLoader) {
                byOwner = legacyTargetsByLoader.get(loader);
                if (byOwner == null) {
                    byOwner = new ConcurrentHashMap<>();
                    legacyTargetsByLoader.put(loader, byOwner);
                }
            }
        }
        LegacyStaticTarget existing = byOwner.get(safeOwner);
        if (existing != null) {
            return existing;
        }
        LegacyStaticTarget created = new LegacyStaticTarget(loader, safeOwner);
        LegacyStaticTarget prev = byOwner.putIfAbsent(safeOwner, created);
        return prev != null ? prev : created;
    }

    private static final class FieldKey extends WeakReference<Object> {
        final boolean hasWeakRef;
        final String stringTarget;
        final int targetHash;
        final String fieldId;
        final String descriptor;
        final int hash;

        FieldKey(Object target, String fieldId, ReferenceQueue<Object> queue) {
            this(target, fieldId, "", queue);
        }

        FieldKey(Object target, String fieldId, String descriptor, ReferenceQueue<Object> queue) {
            super(weakReferentFor(target), queue);
            if (target instanceof String) {
                this.hasWeakRef = false;
                this.stringTarget = (String) target;
                this.targetHash = this.stringTarget.hashCode();
            } else if (target instanceof LegacyStaticTarget) {
                LegacyStaticTarget legacy = (LegacyStaticTarget) target;
                this.hasWeakRef = true;
                this.stringTarget = legacy.owner;
                this.targetHash = 31 * legacy.loaderIdentityHash + this.stringTarget.hashCode();
            } else {
                this.hasWeakRef = true;
                this.stringTarget = null;
                this.targetHash = System.identityHashCode(target);
            }
            this.fieldId = fieldId;
            this.descriptor = descriptor != null ? descriptor : "";
            int h = 31 * targetHash + fieldId.hashCode();
            this.hash = 31 * h + this.descriptor.hashCode();
        }

        private static Object weakReferentFor(Object target) {
            if (target instanceof String) {
                return null;
            }
            if (target instanceof LegacyStaticTarget) {
                return ((LegacyStaticTarget) target).weakKeyReferent();
            }
            return target;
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
            if (this.targetHash != o.targetHash
                    || this.hasWeakRef != o.hasWeakRef
                    || !this.fieldId.equals(o.fieldId)
                    || !this.descriptor.equals(o.descriptor)) return false;
            if (!Objects.equals(this.stringTarget, o.stringTarget)) {
                return false;
            }
            if (!this.hasWeakRef) {
                return true;
            }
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
        long ftWriteEpoch = 0L;
        Set<String> ftWriteLocks = Collections.emptySet();
        String ftWriteLoc = "";
        long ftReadEpoch = 0L;
        Set<String> ftReadLocks = Collections.emptySet();
        String ftReadLoc = "";
        boolean ftLastWasWrite = false;
        Set<String> ftLastLocks = Collections.emptySet();
        boolean promoted = false;
        Map<Integer, ThreadFieldAccess> byThread = null;
        Set<String> concurrentLockset = null;
        boolean concurrentHasWrite = false;
    }

    private final ReferenceQueue<Object> raceFieldQueue = new ReferenceQueue<>();
    private final Map<FieldKey, FieldAccessEntry> raceFieldAccesses =
            new LinkedHashMap<FieldKey, FieldAccessEntry>(1024, 0.75f, false) {
                @Override
                protected boolean removeEldestEntry(Map.Entry<FieldKey, FieldAccessEntry> eldest) {
                    return size() > MAX_RACE_FIELD_ENTRIES;
                }
            };
    private final Set<String> reportedRaceSites = new LinkedHashSet<>();

    private static final class HbClocks {
        long[] volatileClock;
        long[] releaseClock;
    }

    private final ReferenceQueue<Object> volatileHbQueue = new ReferenceQueue<>();
    private final Map<FieldKey, HbClocks> volatileHb =
            new LinkedHashMap<FieldKey, HbClocks>(1024, 0.75f, false) {
                @Override
                protected boolean removeEldestEntry(Map.Entry<FieldKey, HbClocks> eldest) {
                    return size() > MAX_RACE_FIELD_ENTRIES;
                }
            };
    private final ReferenceQueue<Object> aqsHbQueue = new ReferenceQueue<>();
    private final Map<FieldKey, HbClocks> aqsHb =
            new LinkedHashMap<FieldKey, HbClocks>(256, 0.75f, false) {
                @Override
                protected boolean removeEldestEntry(Map.Entry<FieldKey, HbClocks> eldest) {
                    return size() > MAX_RACE_FIELD_ENTRIES;
                }
            };

    private static final int MAX_CTA_ENTRIES = 16_384;
    private static final class MapKey extends WeakReference<Object> {
        final int mapHash;
        final Object key;
        final int hash;

        MapKey(Object map, Object key, ReferenceQueue<Object> queue) {
            super(map, queue);
            this.mapHash = System.identityHashCode(map);
            this.key = key;
            this.hash = 31 * mapHash + Objects.hashCode(key);
        }

        @Override
        public int hashCode() {
            return hash;
        }

        @Override
        public boolean equals(Object other) {
            if (this == other) return true;
            if (!(other instanceof MapKey)) return false;
            MapKey o = (MapKey) other;
            if (this.mapHash != o.mapHash || !Objects.equals(this.key, o.key)) return false;
            Object a = this.get();
            Object b = o.get();
            return a != null && a == b;
        }
    }

    private static final class CtaCheckState {
        String loc;
        Set<String> locks;
        long lockReleaseEpoch;
        long[] joinedEpochs;
        long[] hbAtCheck;
    }

    private static final class CtaWriteState {
        long epoch;
        Set<String> locks;
        String loc;
    }

    private static final class CtaCompletedState {
        String checkLoc;
        String actLoc;
        long actEpoch;
        long[] hbAtCheck;
        Set<String> continuousLocks;
        long[] joinedEpochsAtAct;
    }

    private static final class CheckThenActEntry {
        final Map<Integer, CtaCheckState> checks = new HashMap<>();
        final Map<Integer, CtaWriteState> writes = new HashMap<>();
        final Map<Integer, CtaCompletedState> completed = new HashMap<>();
    }

    private final ReferenceQueue<Object> ctaFieldQueue = new ReferenceQueue<>();
    private final Map<FieldKey, CheckThenActEntry> ctaFieldAccesses =
            new LinkedHashMap<FieldKey, CheckThenActEntry>(512, 0.75f, false) {
                @Override
                protected boolean removeEldestEntry(Map.Entry<FieldKey, CheckThenActEntry> eldest) {
                    return size() > MAX_CTA_ENTRIES;
                }
            };
    private final ReferenceQueue<Object> ctaMapQueue = new ReferenceQueue<>();
    private final Map<MapKey, CheckThenActEntry> ctaMapAccesses =
            new LinkedHashMap<MapKey, CheckThenActEntry>(512, 0.75f, false) {
                @Override
                protected boolean removeEldestEntry(Map.Entry<MapKey, CheckThenActEntry> eldest) {
                    return size() > MAX_CTA_ENTRIES;
                }
            };
    private final Set<String> reportedCheckThenActSites = new LinkedHashSet<>();

    private static final int MAX_STALE_FIELD_ENTRIES = 16_384;
    private static final int MAX_WRITE_HISTORY = 8;
    private static final class WriteRecord {
        final int writerTid;
        final long writerEpoch;
        final Object previousValue;
        final Object writtenValue;

        final long[] writerHb;
        final boolean hasPreviousValue;
        final boolean hasWrittenValue;
        final ByteOrder previousByteOrder;
        final ByteOrder writtenByteOrder;

        WriteRecord(int writerTid, long writerEpoch, Object previousValue, Object writtenValue,
                    long[] writerHb, boolean hasPreviousValue,
                    ByteOrder previousByteOrder, ByteOrder writtenByteOrder) {
            this.writerHb = vcClone(writerHb);
            this.hasPreviousValue = hasPreviousValue;
            this.hasWrittenValue = writtenValue != UNKNOWN_OLD_VALUE;
            this.writerTid = writerTid;
            this.writerEpoch = writerEpoch;
            this.previousValue = previousValue;
            this.writtenValue = writtenValue;
            this.previousByteOrder = previousByteOrder;
            this.writtenByteOrder = writtenByteOrder;
        }

        boolean happensBefore(ThreadState reader) {
            return writerTid == reader.id || vcGetEffective(reader, writerTid) >= writerEpoch;
        }

        boolean happensBefore(WriteRecord other) {
            return writerTid == other.writerTid ? writerEpoch < other.writerEpoch
                    : vcGet(other.writerHb, writerTid) >= writerEpoch;
        }
    }
    private final ReferenceQueue<Object> staleFieldQueue = new ReferenceQueue<>();
    private final Map<FieldKey, ArrayDeque<WriteRecord>> staleFieldWrites =
            new LinkedHashMap<FieldKey, ArrayDeque<WriteRecord>>(1024, 0.75f, false) {
                @Override
                protected boolean removeEldestEntry(Map.Entry<FieldKey, ArrayDeque<WriteRecord>> eldest) {
                    return size() > MAX_STALE_FIELD_ENTRIES;
                }
            };

    private static final class TrackedServerSocket {
        final WeakReference<ServerSocket> ref;
        final String createdLoc;

        TrackedServerSocket(ServerSocket sock, String createdLoc) {
            this.ref = new WeakReference<>(sock);
            this.createdLoc = createdLoc != null ? createdLoc : "";
        }
    }

    private static final class TrackedServerSocketChannel {
        final WeakReference<ServerSocketChannel> ref;
        final String createdLoc;

        TrackedServerSocketChannel(ServerSocketChannel channel, String createdLoc) {
            this.ref = new WeakReference<>(channel);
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

    private static final class ManifestSubprocessLink {
        final Process process;
        final RewindManifestRecorder.SubprocessEntry entry;

        ManifestSubprocessLink(Process process, RewindManifestRecorder.SubprocessEntry entry) {
            this.process = process;
            this.entry = entry;
        }
    }

    private final List<TrackedServerSocket> trackedServerSockets = new ArrayList<>();
    private final List<TrackedServerSocketChannel> trackedServerSocketChannels = new ArrayList<>();
    private final Set<Integer> boundPorts = new LinkedHashSet<>();
    private final Map<Integer, Boolean> ownedPortCache = new HashMap<>();
    private final List<ResourceLeakRecord> recordedPortLeakIssues = new ArrayList<>();
    private final List<ResourceLeakRecord> recordedThreadLocalLeaks = new ArrayList<>();
    private final Map<String, String> fragileAsserts = new LinkedHashMap<>();
    private final Set<String> reportedMtimeDriftLocs = new LinkedHashSet<>();
    private final RewindManifestRecorder.TempPathTracker sessionTempTracker =
            new RewindManifestRecorder.TempPathTracker();
    private final Set<String> reportedUndeclaredInputs = new LinkedHashSet<>();
    private final Set<String> reportedTempCollisions = new LinkedHashSet<>();
    private final List<ManifestSubprocessLink> manifestSubprocesses = new ArrayList<>();
    private RewindManifestRecorder manifest = null;
    private RewindStaticMutationTracker.Snapshot sessionStaticSnapshot = null;
    private final Deque<Integer> wakeupQueue = new ArrayDeque<>();
    private int wakeupDeferRemaining = 0;
    private boolean pendingWakeupHandoff = false;

    private ScheduleData parentSchedule = null;
    private long replayRecordsConsumed = 0L; // A2:REP-02: parent records consumed by the replay prefix
    private ReplayPrefixValidator prefixValidator = null; // A2:REP-01: parent events vs emitted prefix events
    private ScheduleCodec.Writer scheduleWriter = null;
    private EventLog eventLog = null;

    private static final int MAX_BRANCH_POINTS = 5000;

    public static final class BranchPointEntry {
        public final long step;
        public final int chosenTid;
        public final int[] alternatives;
        public final String loc;
        public final String op;

        public BranchPointEntry(long step, int chosenTid, int[] alternatives, String loc, String op) {
            this.step = step;
            this.chosenTid = chosenTid;
            this.alternatives = alternatives;
            this.loc = loc != null ? loc : "";
            this.op = op != null ? op : "";
        }
    }

    private ArrayDeque<BranchPointEntry> branchPoints = null;
    private long totalBranchPoints = 0L;

    private volatile boolean aborted = false;
    private volatile boolean finished = false;
    private volatile boolean sessionEnded = false;
    private final java.util.concurrent.CountDownLatch sessionEndedLatch = new java.util.concurrent.CountDownLatch(1);
    private String abortStatus = "error";
    private FailureInfo abortFailure = null;
    private boolean targetReached = false;
    private boolean targetStartEmitted = false;
    private boolean targetEndEmitted = false;
    private boolean targetEntry = false;
    private boolean assertionEntry = false;
    private boolean causalBoundaryReached = false;
    private FirstBlockerInfo firstBlocker = null;
    private volatile boolean workerResultWritten = false;
    private final Object workerResultLock = new Object();
    private String targetName;
    private String conflictCause = null;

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
    private volatile long heartbeatSeq = 0L;
    private volatile long lastStepWallNs = System.nanoTime();
    private volatile Thread activeJavaThread = null;
    private volatile ThreadState activeThreadState = null;
    private Thread watchdogThread = null;
    private RewindExecutor commonPool = null;
    private RewindExecutor delayPool = null;
    private RewindNetworkBoundary networkBoundary;

    private RewindScheduler(SessionConfig config) {
        this.config = config;
        this.targetName = config != null ? config.targetName : null;
        this.virtualZoneId = parseZoneId(config.timezone);
        this.virtualLocale = parseLocale(config.locale);
        this.baseWallEpochMs = resolveBaseEpochMs(config);
        this.wallEdgeMs = resolveWallEdgeMs(config);
    }

    private static long resolveBaseEpochMs(SessionConfig config) {
        if (config != null) {
            if (config.clockEpochMs != null) {
                return config.clockEpochMs;
            }
            if (!RewindCompat.isBlank(config.clockEpochPreset)) {
                return resolveBaseEpochMs(config.clockEpochPreset);
            }
        }
        String clockEpochMs = propOrEnv("rewind.clockEpochMs", "REWIND_CLOCK_EPOCH_MS");
        if (clockEpochMs != null) {
            return Long.parseLong(clockEpochMs);
        }
        String virtualEpochMs = propOrEnv("rewind.virtualEpochMs", "REWIND_VIRTUAL_EPOCH_MS");
        if (virtualEpochMs != null) {
            return Long.parseLong(virtualEpochMs);
        }
        String clockEpochNs = propOrEnv("rewind.clockEpochNs", "REWIND_CLOCK_EPOCH_NS");
        if (clockEpochNs != null) {
            return Math.floorDiv(Long.parseLong(clockEpochNs), 1_000_000L);
        }
        String preset = propOrEnv("rewind.clockEpochPreset", "REWIND_CLOCK_EPOCH_PRESET");
        if (!RewindCompat.isBlank(preset)) {
            return resolveBaseEpochMs(preset);
        }
        return BASE_EPOCH_MS;
    }

    private static long resolveBaseEpochMs(String preset) {
        if (RewindCompat.isBlank(preset)) {
            return BASE_EPOCH_MS;
        }
        return clockEpochPresetBaseAndEdgeMs(preset)[0];
    }

    /**
     * A clock-epoch preset as {@code {base, edge}} epoch ms: the session wall clock starts at {@code base}, shortly
     * before the boundary instant {@code edge} the preset exists to test.
     */
    private static long[] clockEpochPresetBaseAndEdgeMs(String preset) {
        String norm = preset.trim().toLowerCase(Locale.ROOT);
        switch (norm) {
            case "midnight":
                return new long[]{Instant.parse("2026-06-15T23:59:59.500Z").toEpochMilli(),
                        Instant.parse("2026-06-16T00:00:00Z").toEpochMilli()};
            case "leap_day":
            case "leap-day":
                return new long[]{Instant.parse("2024-02-29T23:59:59.500Z").toEpochMilli(),
                        Instant.parse("2024-03-01T00:00:00Z").toEpochMilli()};
            case "y2038":
                // Edge: the first second that no longer fits a signed 32-bit time_t (2^31 s).
                return new long[]{Instant.parse("2038-01-19T03:14:06.500Z").toEpochMilli(),
                        Instant.parse("2038-01-19T03:14:08Z").toEpochMilli()};
            case "dst":
                // Edge: US fall-back, 2025-11-02 02:00 EDT -> 01:00 EST.
                return new long[]{Instant.parse("2025-11-02T05:59:59.500Z").toEpochMilli(),
                        Instant.parse("2025-11-02T06:00:00Z").toEpochMilli()};
            default:
                throw new IllegalArgumentException(
                        "Invalid clockEpochPreset '" + preset + "' (expected midnight, leap_day, y2038, or dst)");
        }
    }

    /** The edge of the preset that {@link #resolveBaseEpochMs(SessionConfig)} uses, else {@link Long#MIN_VALUE}. */
    private static long resolveWallEdgeMs(SessionConfig config) {
        String preset = null;
        if (config != null && config.clockEpochMs != null) {
            return Long.MIN_VALUE;
        }
        if (config != null && !RewindCompat.isBlank(config.clockEpochPreset)) {
            preset = config.clockEpochPreset;
        } else if (propOrEnv("rewind.clockEpochMs", "REWIND_CLOCK_EPOCH_MS") == null
                && propOrEnv("rewind.virtualEpochMs", "REWIND_VIRTUAL_EPOCH_MS") == null
                && propOrEnv("rewind.clockEpochNs", "REWIND_CLOCK_EPOCH_NS") == null) {
            preset = propOrEnv("rewind.clockEpochPreset", "REWIND_CLOCK_EPOCH_PRESET");
        }
        return RewindCompat.isBlank(preset) ? Long.MIN_VALUE : clockEpochPresetBaseAndEdgeMs(preset)[1];
    }

    public SessionConfig getConfig() {
        return config;
    }

    public RewindNetworkBoundary getNetworkBoundary() {
        return networkBoundary;
    }

    public boolean isInTurboPrefix() {
        if (config.turboPrefixUntilStep <= 0L) {
            return false;
        }
        schedLock.lock();
        try {
            return isInTurboPrefixLocked();
        } finally {
            schedLock.unlock();
        }
    }

    private boolean isInTurboPrefixLocked() {
        return config.turboPrefixUntilStep > 0L
                && step < config.turboPrefixUntilStep
                && (config.mode == Mode.REPLAY
                    || (config.mode == Mode.FORK
                        && config.forkFromStep != null
                        && step <= config.forkFromStep.longValue()));
    }

    public long getStep() {
        ThreadState ts = activeThreadState;
        return step + (ts != null ? ts.leasedCount : 0);
    }

    public long getTotalLeasedSteps() {
        schedLock.lock();
        try {
            commitPendingLeaseLocked(activeThreadState);
            return totalLeasedSteps;
        } finally {
            schedLock.unlock();
        }
    }

    public long getSyncStep() {
        return syncStep;
    }

    private static ZoneId parseZoneId(String tz) {
        if (RewindCompat.isBlank(tz) || "UTC".equalsIgnoreCase(tz.trim())) {
            return ZoneId.of("UTC");
        }
        return ZoneId.of(tz.trim());
    }

    private static Locale parseLocale(String loc) {
        if (RewindCompat.isBlank(loc)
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
        // Set by RewindAgent.premain when installation failed and no transformer was registered; a
        // session here would claim schedule control over uninstrumented code.
        String agentDisabled = System.getProperty(AGENT_DISABLED_PROPERTY);
        if (agentDisabled != null && !agentDisabled.isEmpty()) {
            throw new IllegalStateException("[rewind-agent] disabled: " + agentDisabled
                    + "; refusing to start a Rewind session in a JVM the agent could not instrument");
        }
        RewindJniObserver.resetForSession();
        RewindScheduler sched = new RewindScheduler(config);
        boolean started = false;
        try {
            sched.init();
            RewindAutoSession.onSessionStarted();
            started = true;
            return sched;
        } finally {
            if (!started) {
                sched.rollbackFailedInit();
            }
        }
    }

    private void init() throws IOException {
        boolean initialized = false;
        try {
            // Preload RewindAbortError before any worker threads or dynamic agents attach to avoid ClassCircularityError on abort/endSession.
            try {
                Class.forName("dev.rewind.rt.RewindAbortError", true, RewindScheduler.class.getClassLoader());
            } catch (ClassNotFoundException ignored) {
            }
            if (config.mode == Mode.REPLAY || config.mode == Mode.FORK) {
                if (config.parentSchedulePath == null) {
                    throw new IOException("parentSchedulePath is required for replay/fork");
                }
                parentSchedule = ScheduleCodec.read(config.parentSchedulePath);
                prefixValidator = ReplayPrefixValidator.open(config);
            }

            long initialSeed = ((config.mode == Mode.FORK || config.mode == Mode.REPLAY) && parentSchedule != null)
                    ? parentSchedule.seed
                    : config.seed;
            this.effectiveSeed = initialSeed;

            if (config.runDir != null) {
                Files.createDirectories(config.runDir);
                // Record initialSeed in schedule.bin so replaying a forked run reproduces
                // its RUN_START seed and prefix PRNG sequence bit-for-bit.
                scheduleWriter = new ScheduleCodec.Writer(config.runDir.resolve("schedule.bin"), initialSeed);
                testSeam("init_after_schedule_open");
                String recordEvents = System.getProperty("rewind.recordEvents", "always").trim();
                if ("never".equalsIgnoreCase(recordEvents)) {
                    eventLog = null;
                } else {
                    boolean defer = (config.passFast && config.mode == Mode.RUN && !config.debug)
                            || "onFailure".equalsIgnoreCase(recordEvents)
                            || "on_failure".equalsIgnoreCase(recordEvents);
                    eventLog = new EventLog(config.runDir.resolve("events.jsonl"), defer);
                }
                if (config.recordManifest) {
                    manifest = new RewindManifestRecorder(config.runId, config.projectRoot, config.runDir);
                }
            }
            reseedSessionRngsLocked(initialSeed);
            if (config.strategy == Strategy.SURGICAL) {
                RewindSurgicalStrategy.TargetSpec spec = !RewindCompat.isBlank(config.targetBciSet)
                        ? RewindSurgicalStrategy.parse(config.targetBciSet)
                        : RewindSurgicalStrategy.currentFromSystemProperty();
                this.surgicalStrategy = new RewindSurgicalStrategy(spec, initialSeed);
            }

            Thread mainThread = Thread.currentThread();
            for (Thread t : Thread.getAllStackTraces().keySet()) {
                baselineThreadIds.add(RewindHooks.realThreadId(t));
            }
            ThreadState t0 = new ThreadState(nextThreadId++, mainThread, schedLock.newCondition());
            t0.started = true;
            t0.hbClock[t0.id] = 1L;
            t0.pctBand = 0L;
            t0.pctSubprio = schedRng.nextU64();
            threadMap.put(mainThread, t0);
            threadsById.put(t0.id, t0);
            liveThreadsById.put(t0.id, t0);
            activeTid = t0.id;
            activeJavaThread = mainThread;
            activeThreadState = t0;
            lastStepWallNs = System.nanoTime();

            emitEventLocked(0L, t0.tid, EventKind.RUN_START, "session.start", "", "",
                    "seed=" + initialSeed);

            Set<String> faults = new LinkedHashSet<>();
            if (config.faultInject != null) {
                for (String f : config.faultInject) {
                    if (!RewindCompat.isBlank(f)) {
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
            if (config.checkStaticMutation) {
                this.sessionStaticSnapshot = RewindStaticMutationTracker.captureSnapshot();
            }

            if (config.conflictSites != null) {
                for (String site : config.conflictSites) {
                    if (!RewindCompat.isBlank(site)) {
                        normalizedConflictSites.add(normalizeConflictKey(site.trim()));
                    }
                }
            }

            this.resolvedSleepScaleSite = !RewindCompat.isBlank(config.sleepScaleSite)
                    ? config.sleepScaleSite.trim()
                    : propOrEnv("rewind.sleepScaleSite", "REWIND_SLEEP_SCALE_SITE");
            if (RewindCompat.isBlank(this.resolvedSleepScaleSite)) {
                this.resolvedSleepScaleSite = propOrEnv("rewind.sleepSite", "REWIND_SLEEP_SITE");
            }
            this.resolvedSleepScaleFactor = !RewindCompat.isBlank(config.sleepScaleFactor)
                    ? config.sleepScaleFactor.trim()
                    : propOrEnv("rewind.sleepScaleFactor", "REWIND_SLEEP_SCALE_FACTOR");
            if (RewindCompat.isBlank(this.resolvedSleepScaleFactor)) {
                this.resolvedSleepScaleFactor = propOrEnv("rewind.sleepScale", "REWIND_SLEEP_SCALE");
            }

            this.networkBoundary = new RewindNetworkBoundary(
                    config.portIsolation,
                    config.portRangeStart,
                    config.portRangeEnd,
                    config.netIdleTimeoutNs,
                    config.faultSpecs,
                    new RewindNetworkBoundary.RuntimeBridge() {
                        @Override
                        public long virtualTimeNs() {
                            return getVirtualTimeNs();
                        }

                        @Override
                        public long seed() {
                            return effectiveSeed;
                        }

                        @Override
                        public String currentTid() {
                            schedLock.lock();
                            try {
                                ThreadState st = threadMap.get(Thread.currentThread());
                                return st != null ? st.tid : ("T" + activeTid);
                            } finally {
                                schedLock.unlock();
                            }
                        }

                        @Override
                        public void emitStep(String tid, String op, String loc, String res, String detail) {
                            schedLock.lock();
                            try {
                                if (!active || finished) {
                                    return;
                                }
                                emitEventLocked(step, tid, EventKind.STEP, op, loc, res, detail);
                            } finally {
                                schedLock.unlock();
                            }
                        }

                        @Override
                        public void emitStepLocked(String tid, String op, String loc, String res, String detail) {
                            if (active && !finished) {
                                RewindScheduler.this.emitEventLocked(step, tid, EventKind.STEP, op, loc, res, detail);
                            }
                        }

                        @Override
                        public void sleepVirtualMs(long delayMs, String loc) throws IOException {
                            sleepForNetworkFaultMs(delayMs, loc);
                        }
                    });

            externalBoundaryActive = this.externalIoActive;
            subprocessBoundaryActive = this.externalIoActive || config.detectSubprocess;
            hermeticFsBoundaryActive = this.hermeticFsActive;
            listdirShuffleBoundaryActive = config.listdirShuffle;
            checkResourceLeaksBoundaryActive = config.checkResourceLeaks;
            seedEntropyBoundaryActive = config.seedEntropy;
            detectRacesBoundaryActive = config.detectRaces;
            staleReadsBoundaryActive = config.staleReads;
            RewindHooks.STALE_READS_ACTIVE = config.staleReads;
            COLLECTION_SHUFFLE_ACTIVE = config.collectionShuffle;
            CHECK_STATIC_MUTATION_ACTIVE = config.checkStaticMutation;
            DETECT_PORT_LEAKS_ACTIVE = config.detectPortLeaks;
            DETECT_CHECK_THEN_ACT_ACTIVE = config.detectCheckThenAct;
            DETECT_FRAGILE_ASSERTS_ACTIVE = config.detectFragileAsserts;
            MANIFEST_ACTIVE = (this.manifest != null);

            RewindNetworkBoundary.setCurrentForSession(this.networkBoundary);

            currentInstance = this;
            active = true;
            schedLock.lock();
            try {
                updateFastSingleThreadLocked();
            } finally {
                schedLock.unlock();
            }

            if (config.unmanagedBlockMs > 0) {
                startWatchdog();
            }
            initialized = true;
        } finally {
            if (!initialized) {
                rollbackFailedInit();
            }
        }
    }

    private void rollbackFailedInit() {
        finished = true;
        Thread wt = watchdogThread;
        watchdogThread = null;
        if (wt != null) {
            wt.interrupt();
            try {
                wt.join(200L);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
        }
        resetBoundaryFlagsLocked();
        RewindNetworkBoundary.setCurrentForSession(null);
        RewindHooks.clearSession();
        RewindCollectionHooks.clearSession();
        pendingSchedulerInterruptThreads.clear();
        pendingSchedulerInterruptCount = 0;
        if (prefixValidator != null) {
            try {
                prefixValidator.close();
            } catch (Throwable ignored) {
            }
            prefixValidator = null;
        }
        if (scheduleWriter != null) {
            try {
                scheduleWriter.close();
            } catch (Throwable ignored) {
            }
            scheduleWriter = null;
        }
        if (eventLog != null) {
            try {
                eventLog.close();
            } catch (Throwable ignored) {
            }
            eventLog = null;
        }
    }

    private void startWatchdog() {
        watchdogThread = new Thread(this::watchdogLoop, "rewind-watchdog");
        watchdogThread.setDaemon(true);
        registerRuntimeInternalThread(watchdogThread);
        testSeam("init_before_watchdog_start");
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
    private static volatile java.lang.reflect.Method getThreadInfoWithMonitorsMethod;
    private static volatile java.lang.reflect.Method getLockOwnerIdMethod;
    private static volatile java.lang.reflect.Method getLockedMonitorsMethod;
    private static volatile java.lang.reflect.Method getLockedStackFrameMethod;
    private static volatile boolean threadMxBeanInitAttempted = false;

    private static void ensureThreadMxBeanMethods() {
        if (threadMxBeanInitAttempted) {
            return;
        }
        threadMxBeanInitAttempted = true;
        try {
            Class<?> mfClass = Class.forName("java.lang.management.ManagementFactory");
            getThreadMXBeanMethod = mfClass.getMethod("getThreadMXBean");
            Class<?> tmxClass = Class.forName("java.lang.management.ThreadMXBean");
            getThreadInfoMethod = tmxClass.getMethod("getThreadInfo", long.class);
            getThreadInfoWithMonitorsMethod = tmxClass.getMethod(
                    "getThreadInfo", long[].class, boolean.class, boolean.class);
            Class<?> tiClass = Class.forName("java.lang.management.ThreadInfo");
            getLockOwnerIdMethod = tiClass.getMethod("getLockOwnerId");
            getLockedMonitorsMethod = tiClass.getMethod("getLockedMonitors");
            Class<?> miClass = Class.forName("java.lang.management.MonitorInfo");
            getLockedStackFrameMethod = miClass.getMethod("getLockedStackFrame");
        } catch (Throwable ignored) {
        }
    }

    private static long getMonitorLockOwnerId(long javaThreadId) {
        try {
            ensureThreadMxBeanMethods();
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

    private static boolean isJdkClassName(String cls) {
        return cls != null && (cls.startsWith("java.")
                || cls.startsWith("javax.")
                || cls.startsWith("jdk.")
                || cls.startsWith("sun."));
    }

    private static boolean hasRawJdkMonitorLocked(Thread t) {
        if (t == null) {
            return false;
        }
        try {
            ensureThreadMxBeanMethods();
            if (getThreadMXBeanMethod == null
                    || getThreadInfoWithMonitorsMethod == null
                    || getLockedMonitorsMethod == null
                    || getLockedStackFrameMethod == null) {
                return false;
            }
            Object mxBean = getThreadMXBeanMethod.invoke(null);
            if (mxBean == null) {
                return false;
            }
            Object infosObj = getThreadInfoWithMonitorsMethod.invoke(
                    mxBean, new long[]{RewindHooks.realThreadId(t)}, Boolean.TRUE, Boolean.FALSE);
            if (!(infosObj instanceof Object[])) {
                return false;
            }
            Object[] infos = (Object[]) infosObj;
            if (infos.length == 0 || infos[0] == null) {
                return false;
            }
            Object monitorsObj = getLockedMonitorsMethod.invoke(infos[0]);
            if (!(monitorsObj instanceof Object[])) {
                return false;
            }
            for (Object monInfo : (Object[]) monitorsObj) {
                if (monInfo == null) {
                    continue;
                }
                Object frame = getLockedStackFrameMethod.invoke(monInfo);
                if (frame instanceof StackTraceElement) {
                    if (isJdkClassName(((StackTraceElement) frame).getClassName())) {
                        return true;
                    }
                }
            }
            return false;
        } catch (Throwable ignored) {
            return false;
        }
    }

    private static boolean hasAnyRawMonitorLocked(Thread t) {
        if (t == null) {
            return false;
        }
        try {
            ensureThreadMxBeanMethods();
            if (getThreadMXBeanMethod == null
                    || getThreadInfoWithMonitorsMethod == null
                    || getLockedMonitorsMethod == null) {
                return false;
            }
            Object mxBean = getThreadMXBeanMethod.invoke(null);
            if (mxBean == null) {
                return false;
            }
            Object infosObj = getThreadInfoWithMonitorsMethod.invoke(
                    mxBean, new long[]{RewindHooks.realThreadId(t)}, Boolean.TRUE, Boolean.FALSE);
            if (!(infosObj instanceof Object[])) {
                return false;
            }
            Object[] infos = (Object[]) infosObj;
            if (infos.length == 0 || infos[0] == null) {
                return false;
            }
            Object monitorsObj = getLockedMonitorsMethod.invoke(infos[0]);
            return (monitorsObj instanceof Object[]) && ((Object[]) monitorsObj).length > 0;
        } catch (Throwable ignored) {
            return false;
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
        long ownerJavaTid = getMonitorLockOwnerId(RewindHooks.realThreadId(blockedTarget));
        if (ownerJavaTid <= 0L) {
            return false;
        }
        schedLock.lock();
        try {
            commitPendingLeaseLocked(activeThreadState);
            if (!active || finished || aborted || activeJavaThread != blockedTarget || activeSt.waitingInScheduler) {
                return false;
            }
            ThreadState ownerSt = null;
            for (ThreadState cand : threadsById.values()) {
                if (!cand.exited && RewindHooks.realThreadId(cand.javaThread) == ownerJavaTid) {
                    ownerSt = cand;
                    break;
                }
            }
            if (ownerSt == null || ownerSt.id == activeTid || !ownerSt.waitingInScheduler) {
                return false;
            }
            if (!(ownerSt.status == ThreadStatus.RUNNABLE
                    || (ownerSt.status == ThreadStatus.BLOCKED && ownerSt.hasTimeout))) {
                return false;
            }
            StackTraceElement[] stack = blockedTarget.getStackTrace();
            String loc = "";
            String fn = "";
            String locFile = null;
            int locLine = 0;
            if (stack != null) {
                for (StackTraceElement el : stack) {
                    String cls = el.getClassName();
                    if (cls != null && !cls.startsWith("dev.rewind.rt.")) {
                        loc = cls.replace('.', '/') + ":" + el.getLineNumber();
                        fn = cls + "." + el.getMethodName();
                        locFile = cls.replace('.', '/');
                        locLine = el.getLineNumber() > 0 ? el.getLineNumber() : 0;
                        break;
                    }
                }
            }
            String detail = "watchdog yielded blocked thread " + activeSt.tid
                    + " to monitor owner " + ownerSt.tid
                    + (fn.isEmpty() ? "" : (" at " + fn));
            if (getEffectiveUnmanagedPolicy() == UnmanagedThreadPolicy.FAIL) {
                hadUnmanaged = true;
                replayable = false;
                emitEventLocked(step, activeSt.tid, EventKind.UNMANAGED, "monitor_handoff", loc, ownerSt.tid, detail);
                FailureInfo info = new FailureInfo();
                info.kind = "unmanaged_blocking";
                info.message = "unmanaged blocking (monitor handoff) disallowed by failOnUnmanaged"
                        + (fn.isEmpty() ? "" : (" at " + fn));
                info.step = step;
                info.thread = activeSt.tid;
                info.locFile = locFile;
                info.locLine = locLine;
                info.locFunction = fn.isEmpty() ? null : fn;
                abortLocked("unmanaged_error", info);
                flushLogsQuietly();
                if (config.workerResultPath != null) {
                    SessionResult partial = buildResultLocked(null);
                    writeWorkerResultQuietly(config.workerResultPath, partial);
                }
                return true;
            }
            if (ownerSt.status == ThreadStatus.BLOCKED && ownerSt.hasTimeout) {
                long deltaNs = Math.max(0L, ownerSt.wakeTimeNs - virtualTimeNs);
                try {
                    advanceVirtualClockLocked(deltaNs);
                } catch (RewindAbortError timeoutAbort) {
                    hadUnmanaged = true;
                    replayable = false;
                    emitEventLocked(step, activeSt.tid, EventKind.UNMANAGED, "monitor_handoff", loc, ownerSt.tid, detail);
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
            hadUnmanaged = true;
            replayable = false;
            emitEventLocked(step, activeSt.tid, EventKind.UNMANAGED, "monitor_handoff", loc, ownerSt.tid, detail);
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

    private static boolean isJdkPoolOrConcurrentPark(StackTraceElement[] stack) {
        if (stack == null || stack.length == 0) {
            return false;
        }
        boolean sawPark = false;
        boolean sawJdkPool = false;
        for (StackTraceElement el : stack) {
            String cls = el.getClassName();
            if (cls == null) continue;
            String m = el.getMethodName();
            if ((cls.endsWith("Unsafe") && "park".equals(m))
                    || ("java.util.concurrent.locks.LockSupport".equals(cls) && m != null && m.startsWith("park"))
                    || ("java.lang.Object".equals(cls) && "wait".equals(m))) {
                sawPark = true;
            }
            if (cls.startsWith("java.util.concurrent.ForkJoin")
                    || cls.startsWith("java.util.concurrent.ThreadPoolExecutor")
                    || cls.startsWith("java.util.concurrent.ScheduledThreadPoolExecutor")
                    || cls.startsWith("java.util.concurrent.CompletableFuture")
                    || cls.startsWith("org.junit.platform.engine.support.hierarchical.ForkJoinPool")) {
                sawJdkPool = true;
            }
        }
        return sawPark && sawJdkPool;
    }

    private boolean tryHandTurnFromUnmanagedPark(
            ThreadState activeSt, Thread parkedTarget, StackTraceElement[] stack) {
        if (getEffectiveUnmanagedPolicy() == UnmanagedThreadPolicy.FAIL) {
            return false;
        }
        boolean jdkPoolPark = isJdkPoolOrConcurrentPark(stack);
        if (!jdkPoolPark && !activeSt.adopted) {
            return false;
        }
        schedLock.lock();
        try {
            commitPendingLeaseLocked(activeThreadState);
            if (!active || finished || aborted || activeJavaThread != parkedTarget || activeSt.waitingInScheduler) {
                return false;
            }
            ThreadState next = null;
            for (ThreadState cand : threadsById.values()) {
                if (!cand.exited && cand.id != activeTid && cand.waitingInScheduler
                        && cand.status == ThreadStatus.RUNNABLE) {
                    next = cand;
                    break;
                }
            }
            if (next == null) {
                return false;
            }
            String loc = "";
            String fn = "";
            if (stack != null) {
                for (StackTraceElement el : stack) {
                    String cls = el.getClassName();
                    if (cls != null && !cls.startsWith("dev.rewind.rt.")) {
                        loc = cls.replace('.', '/') + ":" + el.getLineNumber();
                        fn = cls + "." + el.getMethodName();
                        break;
                    }
                }
            }
            partiallyControlled = true;
            hadUnmanaged = true;
            replayable = false;
            String detail = "watchdog yielded parked thread " + activeSt.tid
                    + " to runnable " + next.tid
                    + (fn.isEmpty() ? "" : (" at " + fn));
            emitEventLocked(step, activeSt.tid, EventKind.UNMANAGED, "park_handoff", loc, next.tid, detail);
            activeSt.yieldedByWatchdog = true;
            activeTid = next.id;
            activeJavaThread = next.javaThread;
            activeThreadState = next;
            lastStepWallNs = System.nanoTime();
            next.turnCond.signal();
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
        long lastObservedHeartbeatSeq = heartbeatSeq;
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
            if (adoptedThreadsCount > 0 && schedLock.tryLock()) {
                try {
                    if (!finished && !aborted) reapDeadAdoptedThreadsLocked();
                } finally {
                    schedLock.unlock();
                }
            }
            ThreadState activeSt = activeThreadState;
            if (activeSt == null || activeSt.waitingInScheduler) {
                prevRunnableStack = null;
                if (activeSt == null && pendingExternalIoCount > 0
                        && (System.nanoTime() - lastStepWallNs) > thresholdNs) {
                    Thread stuckThread = null;
                    schedLock.lock();
                    try {
                        if (!finished && !aborted && activeTid == -1 && pendingExternalIoCount > 0) {
                            for (ThreadState cand : threadsById.values()) {
                                if (!cand.exited && "external.io".equals(cand.waitingForResource)) {
                                    stuckThread = cand.javaThread;
                                    break;
                                }
                            }
                        }
                    } finally {
                        schedLock.unlock();
                    }
                    if (stuckThread != null) {
                        handleUnmanagedBlocking(stuckThread, null);
                        return;
                    }
                }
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
            long heartbeat = heartbeatSeq;
            Thread.State state = (target instanceof RewindThread)
                    ? ((RewindThread) target).rewindRawThreadState()
                    : target.getState();
            if (state != Thread.State.TERMINATED && heartbeat != lastObservedHeartbeatSeq) {
                lastObservedHeartbeatSeq = heartbeat;
                lastStepWallNs = now;
                prevRunnableStack = null;
            }
            long elapsed = now - lastStepWallNs;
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
                long fastParkThresholdNs = Math.min(thresholdNs, 100_000_000L);
                if ((state == Thread.State.WAITING || state == Thread.State.TIMED_WAITING)
                        && elapsed > fastParkThresholdNs) {
                    StackTraceElement[] fastStack = target.getStackTrace();
                    if (active && !finished && !aborted && activeJavaThread == target && !activeSt.waitingInScheduler
                            && isJdkPoolOrConcurrentPark(fastStack)
                            && tryHandTurnFromUnmanagedPark(activeSt, target, fastStack)) {
                        continue;
                    }
                }
                if (elapsed > thresholdNs) {
                    StackTraceElement[] stack = target.getStackTrace();
                    if (!active || finished || aborted || activeJavaThread != target || activeSt.waitingInScheduler) {
                        continue;
                    }
                    if (state == Thread.State.BLOCKED && tryHandTurnToMonitorOwner(activeSt, target)) {
                        continue;
                    }
                    if ((state == Thread.State.WAITING || state == Thread.State.TIMED_WAITING)
                            && tryHandTurnFromUnmanagedPark(activeSt, target, stack)) {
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
                if (state == Thread.State.TERMINATED && activeSt.adopted) {
                    schedLock.lock();
                    try {
                        if (!finished && !aborted) onAdoptedThreadExitedLocked(activeSt);
                    } finally {
                        schedLock.unlock();
                    }
                }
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
            commitPendingLeaseLocked(activeThreadState);
            if (finished || aborted) {
                return;
            }
            info.step = step;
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

        RewindIoReactor.closeAllForAbort(this);
        blockedThread.interrupt();

        if (config.haltOnUnwindTimeout) {
            try {
                sessionEndedLatch.await(250L, java.util.concurrent.TimeUnit.MILLISECONDS);
            } catch (InterruptedException ignored) {
            }
            if (!sessionEnded) {
                SessionResult partial = null;
                if (!finished && schedLock.tryLock()) {
                    try {
                        // F-RTSOUND-16 (R9): once endSession has started finishing, the result is its to write.
                        if (!finished) {
                            flushLogsQuietly();
                            if (config.workerResultPath != null) {
                                partial = buildResultLocked(null);
                            }
                            closeLogsQuietly();
                        }
                    } finally {
                        schedLock.unlock();
                    }
                }
                if (partial != null) {
                    synchronized (workerResultLock) {
                        if (!workerResultWritten) {
                            writeWorkerResultQuietly(config.workerResultPath, partial);
                            workerResultWritten = true;
                            resultPublishedLatch.countDown();
                        }
                    }
                }
                awaitFinishingResultQuietly(ABORT_FINALIZE_WAIT_MS);
                testSeam("unwind_halt");
                Runtime.getRuntime().halt(1);
            }
        }
    }

    private void recordUnmanagedThreadLocked(String name) {
        String safeName = (name != null && !name.isEmpty()) ? name : "<unnamed>";
        observedUnmanagedThreadNames.add(safeName);
    }

    private UnmanagedThreadPolicy getEffectiveUnmanagedPolicy() {
        if (config.failOnUnmanaged) {
            return UnmanagedThreadPolicy.FAIL;
        }
        return config.unmanagedPolicy != null ? config.unmanagedPolicy : UnmanagedThreadPolicy.ADOPT;
    }

    private long getEffectiveQueueDelayMaxMs() {
        if (config.queueDelayMaxMs > 0L) {
            return config.queueDelayMaxMs;
        }
        return Math.max(0L, config.queueDelayMs);
    }

    public boolean hasPendingAsyncWork() {
        return pendingExternalAsyncTasks > 0 || pendingVirtualTimers.get() > 0;
    }

    public Thread getActiveJavaThread() {
        return activeJavaThread;
    }

    private ThreadState adoptCurrentThreadLocked(Thread curr, boolean spontaneous) {
        FAST_SINGLE_THREAD = null;
        if (spontaneous) {
            spontaneousThreadAdopted = true;
            partiallyControlled = true;
            recordUnmanagedThreadLocked(curr.getName());
        }
        int tid = nextThreadId++;
        ThreadState adopted = new ThreadState(tid, curr, schedLock.newCondition());
        adopted.adopted = true;
        adopted.started = true;
        adopted.pctBand = 0L;
        adopted.pctSubprio = schedRng.nextU64();
        adopted.hbClock = vcEnsure(adopted.hbClock, tid);
        adopted.hbClock[tid] = 1L;
        threadMap.put(curr, adopted);
        threadsById.put(tid, adopted);
        liveThreadsById.put(tid, adopted);
        adoptedThreads.add(adopted);
        adoptedThreadsCount++;
        liveThreadCount++;
        recordWakeupTargetLocked(adopted);
        externalIoCond.signalAll();
        String name = curr.getName();
        String safeName = (name != null && !name.isEmpty()) ? name : "<unnamed>";
        emitEventLocked(step, adopted.tid, EventKind.STEP, "ADOPT", "", adopted.tid,
                "thread=" + safeName);
        return adopted;
    }

    private ThreadState requireManagedThreadLocked() {
        return requireManagedThreadLocked(true);
    }

    private ThreadState requireManagedThreadLocked(boolean syncCritical) {
        commitPendingLeaseLocked(activeThreadState);
        Thread curr = Thread.currentThread();
        ThreadState st = threadMap.get(curr);
        if (st == null) {
            if (aborted || finished) {
                return null;
            }
            String name = curr.getName();
            if (isJvmInternalThreadObj(curr)
                    || isRewindInternalBypassThread(curr)
                    || (httpBridgeUsed && isBridgedHttpThread(name))) {
                return null;
            }
            if (ignoredThreads.containsKey(curr)) {
                return null;
            }
            UnmanagedThreadPolicy policy = getEffectiveUnmanagedPolicy();
            if (policy == UnmanagedThreadPolicy.FAIL) {
                recordUnmanagedThreadLocked(name);
                FailureInfo info = new FailureInfo();
                info.kind = "unmanaged_thread";
                info.message = "unmanaged thread entered instrumented code: " + name;
                info.step = step;
                info.thread = name;
                emitEventLocked(step, name, EventKind.UNMANAGED, "thread", "", "", info.message);
                abortLocked("unmanaged_error", info);
                throw new RewindAbortError("unmanaged_thread", info.message);
            }
            if (policy == UnmanagedThreadPolicy.IGNORE) {
                ignoredThreads.put(curr, Boolean.TRUE);
                ignoredThreadsCount++;
                recordUnmanagedThreadLocked(name);
                partiallyControlled = true;
                replayable = false;
                String safeName = (name != null && !name.isEmpty()) ? name : "<unnamed>";
                emitEventLocked(step, "unmanaged:" + safeName, EventKind.STEP, "thread_ignored",
                        "", safeName, "policy=ignore thread=" + safeName);
                return null;
            }
            boolean holdsRaw = hasAnyRawMonitorLocked(curr);
            if (holdsRaw) {
                partiallyControlled = true;
                if (!syncCritical) {
                    return null;
                }
            }
            ThreadState adopted = adoptCurrentThreadLocked(curr, true);
            if (activeTid != adopted.id && !aborted && !finished) {
                waitForTurnLocked(adopted);
                if (aborted || finished) {
                    return null;
                }
            }
            return adopted;
        }
        if (st.waitingInScheduler || isInSchedulerInternal()) {
            return null;
        }
        if (st.yieldedByWatchdog && !aborted && !finished) {
            st.yieldedByWatchdog = false;
            waitForTurnLocked(st);
            if (aborted || finished) {
                return null;
            }
        }
        return st;
    }

    /**
     * Returns {@code true} if the current thread should be governed by the scheduler's virtual
     * synchronization primitives, or {@code false} if the current thread is ignored/bypassed
     * (e.g., {@code --unmanaged ignore} or JVM internal bypass) and must fall back to real JDK
     * primitives instead of turning locks/sleeps/parks into no-ops.
     */
    public boolean shouldControlCurrentThread() {
        if (!isActive() || aborted || finished) {
            return false;
        }
        Thread curr = Thread.currentThread();
        schedLock.lock();
        try {
            if (!isActive() || aborted || finished) {
                return false;
            }
            ThreadState existing = threadMap.get(curr);
            if (existing != null) {
                return !existing.waitingInScheduler;
            }
            String name = curr.getName();
            if (isJvmInternalThreadObj(curr)
                    || isRewindInternalBypassThread(curr)
                    || (httpBridgeUsed && isBridgedHttpThread(name))
                    || ignoredThreads.containsKey(curr)) {
                return false;
            }
            if (getEffectiveUnmanagedPolicy() == UnmanagedThreadPolicy.IGNORE) {
                ignoredThreads.put(curr, Boolean.TRUE);
                ignoredThreadsCount++;
                recordUnmanagedThreadLocked(name);
                partiallyControlled = true;
                replayable = false;
                String safeName = (name != null && !name.isEmpty()) ? name : "<unnamed>";
                emitEventLocked(step, "unmanaged:" + safeName, EventKind.STEP, "thread_ignored",
                        "", safeName, "policy=ignore thread=" + safeName);
                return false;
            }
            return true;
        } finally {
            schedLock.unlock();
        }
    }

    public boolean isCurrentThreadAdopted() {
        return isAdoptedThread(Thread.currentThread());
    }

    public boolean isAdoptedThread(Thread t) {
        if (t == null) {
            return false;
        }
        schedLock.lock();
        try {
            ThreadState st = threadMap.get(t);
            return st != null && st.adopted;
        } finally {
            schedLock.unlock();
        }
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

    private static final long SHARED_FIELD_MASK = -1L;
    private static final long FIELD_SEEN_READ = 1L << 56;
    private static final long FIELD_SEEN_WRITE = 1L << 57;
    private static final int FIELD_PROBE_SHIFT = 58;
    private static final long FIELD_PROBE_MASK = 0xFL << FIELD_PROBE_SHIFT;
    private static final long FIELD_OWNER_BITS_MASK = (1L << 56) - 1L;
    private static final int MAX_SINGLE_OWNER_RMW_PROBES = 3;
    private static final int FIELD_ACCESS_SKIP = 0;
    private static final int FIELD_ACCESS_PROBE = 1;
    private static final int FIELD_ACCESS_SHARED = 2;
    private final ConcurrentHashMap<String, ConcurrentHashMap<String, Long>> sharedFieldOwners =
            new ConcurrentHashMap<>();
    private final ConcurrentHashMap<String, String> canonicalFieldOwnerCache =
            new ConcurrentHashMap<>();

    private static final ClassValue<ConcurrentHashMap<String, Object>> DECLARING_FIELD_OWNER_CACHE =
            new ClassValue<ConcurrentHashMap<String, Object>>() {
                @Override
                protected ConcurrentHashMap<String, Object> computeValue(Class<?> type) {
                    return new ConcurrentHashMap<>();
                }
            };
    private static final Object UNRESOLVED_DECLARING_SENTINEL = new Object();

    private static Class<?> resolveDeclaringClassCached(Class<?> symbolicCls, String name, String descriptor) {
        if (symbolicCls == null || name == null || name.isEmpty()) {
            return symbolicCls;
        }
        String key = (descriptor != null && !descriptor.isEmpty()) ? (name + "\u0000" + descriptor) : name;
        ConcurrentHashMap<String, Object> map = DECLARING_FIELD_OWNER_CACHE.get(symbolicCls);
        Object cached = map.get(key);
        if (cached == UNRESOLVED_DECLARING_SENTINEL) {
            return null;
        }
        if (cached instanceof Class<?>) {
            return (Class<?>) cached;
        }
        Class<?> decl = findDeclaringFieldClass(symbolicCls, name, descriptor, new HashSet<Class<?>>());
        map.putIfAbsent(key, decl != null ? decl : UNRESOLVED_DECLARING_SENTINEL);
        return decl;
    }

    private static final class StaticTargetResolution {
        final Object target;
        final String canonicalOwner;

        StaticTargetResolution(Object target, String canonicalOwner) {
            this.target = target;
            this.canonicalOwner = canonicalOwner;
        }
    }

    private StaticTargetResolution resolveStaticTargetAndOwner(
            Object target,
            String owner,
            String name,
            String safeDesc,
            boolean ownerCanonical
    ) {
        if (target instanceof Class<?>) {
            Class<?> symbolicCls = (Class<?>) target;
            String symbolicInternal = symbolicCls.getName().replace('.', '/');
            if (ownerCanonical && owner != null && symbolicInternal.equals(owner)) {
                return new StaticTargetResolution(symbolicCls, owner);
            }
            Class<?> declaring = resolveDeclaringClassCached(symbolicCls, name, safeDesc);
            if (declaring != null) {
                return new StaticTargetResolution(declaring, declaring.getName().replace('.', '/'));
            }
            String canonicalOwner = ownerCanonical ? owner : resolveCanonicalFieldOwner(symbolicCls, owner, name, safeDesc);
            return new StaticTargetResolution(symbolicCls, canonicalOwner);
        }
        if (target instanceof String) {
            String strTarget = (String) target;
            Class<?> callerCls = RewindStackWalker.findUserCallerClass();
            ClassLoader callerLoader = callerCls != null ? callerCls.getClassLoader() : null;
            ClassLoader tccl = Thread.currentThread().getContextClassLoader();
            if (!ownerCanonical) {
                Class<?> loaded = loadStaticClassWithoutInit(strTarget, callerCls != null, callerLoader, tccl);
                if (loaded != null) {
                    Class<?> declaring = resolveDeclaringClassCached(loaded, name, safeDesc);
                    Class<?> resolvedCls = declaring != null ? declaring : loaded;
                    return new StaticTargetResolution(resolvedCls, resolvedCls.getName().replace('.', '/'));
                }
            }
            String canonicalOwner = ownerCanonical ? owner : resolveCanonicalFieldOwner(target, owner, name, safeDesc);
            ClassLoader effectiveLoader;
            if (callerCls != null) {
                effectiveLoader = (callerCls.getName().startsWith("dev.rewind.") && tccl != null)
                        ? tccl
                        : callerLoader;
            } else {
                effectiveLoader = tccl;
            }
            return new StaticTargetResolution(
                    canonicalLegacyStaticTarget(effectiveLoader, canonicalOwner), canonicalOwner);
        }
        if (target instanceof LegacyStaticTarget) {
            LegacyStaticTarget legacy = (LegacyStaticTarget) target;
            String canonicalOwner = ownerCanonical ? owner : legacy.owner;
            return new StaticTargetResolution(legacy, canonicalOwner);
        }
        String canonicalOwner = ownerCanonical ? owner : resolveCanonicalFieldOwner(target, owner, name, safeDesc);
        return new StaticTargetResolution(target, canonicalOwner);
    }

    private Object resolveWeakStaticTarget(Object target, String fieldId, String descriptor) {
        if (!(target instanceof String)) {
            return target;
        }
        int sep = fieldId != null ? fieldId.lastIndexOf('#') : -1;
        if (sep <= 0 || fieldId.startsWith("vh#") || (fieldId.startsWith("[") && fieldId.endsWith("]"))) {
            return target;
        }
        String owner = fieldId.substring(0, sep);
        String name = fieldId.substring(sep + 1);
        return resolveStaticTargetAndOwner(target, owner, name, descriptor != null ? descriptor : "", true).target;
    }

    private static Class<?> loadStaticClassWithoutInit(
            String internalOrBinaryName, boolean hasCallerClass, ClassLoader callerLoader, ClassLoader tccl) {
        if (internalOrBinaryName == null || internalOrBinaryName.isEmpty()) {
            return null;
        }
        String dotted = internalOrBinaryName.indexOf('/') >= 0
                ? internalOrBinaryName.replace('/', '.')
                : internalOrBinaryName;
        if (hasCallerClass) {
            try {
                return Class.forName(dotted, false, callerLoader);
            } catch (RewindAbortError | VirtualMachineError err) {
                throw err;
            } catch (Throwable ignored) {
            }
        }
        if (tccl != null && (!hasCallerClass || tccl != callerLoader)) {
            try {
                return Class.forName(dotted, false, tccl);
            } catch (RewindAbortError | VirtualMachineError err) {
                throw err;
            } catch (Throwable ignored) {
            }
        }
        ClassLoader own = RewindScheduler.class.getClassLoader();
        if (own != null && own != callerLoader && own != tccl) {
            try {
                return Class.forName(dotted, false, own);
            } catch (RewindAbortError | VirtualMachineError err) {
                throw err;
            } catch (Throwable ignored) {
            }
        }
        try {
            return Class.forName(dotted, false, ClassLoader.getSystemClassLoader());
        } catch (RewindAbortError | VirtualMachineError err) {
            throw err;
        } catch (Throwable ignored) {
            return null;
        }
    }

    private static String staticSiteScopeSuffix(Object target) {
        if (target instanceof Class<?>) {
            return "@" + System.identityHashCode(target);
        }
        if (target instanceof LegacyStaticTarget) {
            return "@L" + ((LegacyStaticTarget) target).loaderIdentityHash;
        }
        return "";
    }

    private String resolveCanonicalFieldOwner(Object target, String owner, String name) {
        return resolveCanonicalFieldOwner(target, owner, name, "");
    }

    private String resolveCanonicalFieldOwner(Object target, String owner, String name, String descriptor) {
        if (owner == null || owner.isEmpty() || name == null || name.isEmpty()
                || "array".equals(owner) || "$content".equals(name) || name.startsWith("unsafe@")) {
            return owner;
        }
        String safeDesc = descriptor != null ? descriptor : "";
        boolean isClassTarget = target instanceof Class<?>;
        boolean isInstance = target != null && !(target instanceof String)
                && !isClassTarget && !(target instanceof LegacyStaticTarget);
        String cacheKey;
        Class<?> runtimeCls = null;
        Class<?> callerCls = null;
        ClassLoader callerLoader = null;
        ClassLoader tccl = null;
        if (isInstance || isClassTarget) {
            runtimeCls = isClassTarget ? (Class<?>) target : target.getClass();
            cacheKey = (isClassTarget ? "C|" : "I|")
                    + runtimeCls.getName() + "|" + System.identityHashCode(runtimeCls)
                    + "|" + owner + "|" + name + "|" + safeDesc;
        } else {
            callerCls = RewindStackWalker.findUserCallerClass();
            callerLoader = callerCls != null ? callerCls.getClassLoader() : null;
            tccl = Thread.currentThread().getContextClassLoader();
            ClassLoader effectiveLoader = (callerCls != null && !callerCls.getName().startsWith("dev.rewind."))
                    ? callerLoader
                    : (tccl != null ? tccl : callerLoader);
            int loaderHash = effectiveLoader != null ? System.identityHashCode(effectiveLoader) : 0;
            cacheKey = "S|" + loaderHash + "|" + owner + "|" + name + "|" + safeDesc;
        }
        String cached = canonicalFieldOwnerCache.get(cacheKey);
        if (cached != null) {
            return cached;
        }
        String resolved = owner;
        try {
            Class<?> ownerCls = (isInstance || isClassTarget)
                    ? findClassInHierarchy(runtimeCls, owner)
                    : loadStaticClassWithoutInit(owner, callerCls != null, callerLoader, tccl);
            if (ownerCls != null) {
                Class<?> declaring = findDeclaringFieldClass(ownerCls, name, safeDesc, new HashSet<Class<?>>());
                if (declaring != null) {
                    resolved = declaring.getName().replace('.', '/');
                }
            }
        } catch (RewindAbortError | VirtualMachineError err) {
            throw err;
        } catch (Throwable ignored) {
            resolved = owner;
        }
        if (canonicalFieldOwnerCache.size() < 4096) {
            canonicalFieldOwnerCache.putIfAbsent(cacheKey, resolved);
        }
        return resolved;
    }

    private static Class<?> findClassInHierarchy(Class<?> cls, String internalOrBinaryName) {
        String dotted = internalOrBinaryName.indexOf('/') >= 0
                ? internalOrBinaryName.replace('/', '.')
                : internalOrBinaryName;
        return findClassInHierarchy(cls, dotted, new HashSet<Class<?>>());
    }

    private static Class<?> findClassInHierarchy(Class<?> cls, String dottedName, Set<Class<?>> visited) {
        Class<?> cur = cls;
        while (cur != null && visited.add(cur)) {
            if (dottedName.equals(cur.getName())) {
                return cur;
            }
            try {
                for (Class<?> iface : cur.getInterfaces()) {
                    Class<?> match = findClassInHierarchy(iface, dottedName, visited);
                    if (match != null) {
                        return match;
                    }
                }
                cur = cur.getSuperclass();
            } catch (RewindAbortError | VirtualMachineError err) {
                throw err;
            } catch (Throwable ignored) {
                return null;
            }
        }
        return null;
    }

    private static Class<?> loadClassWithoutInit(String internalOrBinaryName, ClassLoader tccl) {
        String dotted = internalOrBinaryName.indexOf('/') >= 0
                ? internalOrBinaryName.replace('/', '.')
                : internalOrBinaryName;
        if (tccl != null) {
            try {
                return Class.forName(dotted, false, tccl);
            } catch (RewindAbortError | VirtualMachineError err) {
                throw err;
            } catch (Throwable ignored) {
            }
        }
        ClassLoader own = RewindScheduler.class.getClassLoader();
        if (own != null && own != tccl) {
            try {
                return Class.forName(dotted, false, own);
            } catch (RewindAbortError | VirtualMachineError err) {
                throw err;
            } catch (Throwable ignored) {
            }
        }
        try {
            return Class.forName(dotted, false, ClassLoader.getSystemClassLoader());
        } catch (RewindAbortError | VirtualMachineError err) {
            throw err;
        } catch (Throwable ignored) {
            return null;
        }
    }

    static java.lang.reflect.Field findDeclaringField(
            Class<?> cls,
            String fieldName,
            String descriptor
    ) {
        if (cls == null || fieldName == null || fieldName.isEmpty()) {
            return null;
        }
        return findDeclaringField(cls, fieldName, descriptor, new HashSet<Class<?>>());
    }

    private static java.lang.reflect.Field findDeclaringField(
            Class<?> cls,
            String fieldName,
            String descriptor,
            Set<Class<?>> visited
    ) {
        boolean matchDescriptor = descriptor != null && !descriptor.isEmpty();
        Class<?> cur = cls;
        while (cur != null && visited.add(cur)) {
            try {
                if (matchDescriptor) {
                    for (java.lang.reflect.Field f : cur.getDeclaredFields()) {
                        if (fieldName.equals(f.getName())
                                && descriptor.equals(RewindVarHandles.fieldDescriptor(f.getType()))) {
                            return f;
                        }
                    }
                } else {
                    java.lang.reflect.Field f = cur.getDeclaredField(fieldName);
                    if (f != null) {
                        return f;
                    }
                }
            } catch (NoSuchFieldException ignored) {
                // Continue walking interfaces and superclasses when this class doesn't declare fieldName.
            } catch (RewindAbortError | VirtualMachineError err) {
                throw err;
            } catch (Throwable ignored) {
                return null;
            }
            try {
                for (Class<?> iface : cur.getInterfaces()) {
                    java.lang.reflect.Field match = findDeclaringField(iface, fieldName, descriptor, visited);
                    if (match != null) {
                        return match;
                    }
                }
                cur = cur.getSuperclass();
            } catch (RewindAbortError | VirtualMachineError err) {
                throw err;
            } catch (Throwable ignored) {
                return null;
            }
        }
        return null;
    }

    private static Class<?> findDeclaringFieldClass(
            Class<?> cls,
            String fieldName,
            String descriptor,
            Set<Class<?>> visited
    ) {
        java.lang.reflect.Field f = findDeclaringField(cls, fieldName, descriptor, visited);
        return f != null ? f.getDeclaringClass() : null;
    }

    private boolean hasExternalIoWaitersFast() {
        return pendingExternalIoCount > 0 || inFlightHttpExchanges > 0 || pendingExternalAsyncTasks > 0;
    }

    private void updateFastSingleThreadLocked() {
        if (this != currentInstance) return;
        FAST_SINGLE_THREAD = active && !finished && !aborted && liveThreadCount == 1
                && nextThreadId <= 1 && !hasAnyTimedWaitersLocked() && !hasPendingAsyncWork()
                && !hasExternalIoWaitersFast() && !config.gcChaos && !config.staleReads
                && !config.detectRaces && !config.detectCheckThenAct && config.stepCostNs <= 0L
                && config.mode == Mode.RUN && config.forcedStep == null && config.maxSteps <= 0
                && !isExternalBoundaryActive() && !spontaneousThreadAdopted ? activeJavaThread : null;
    }

    public boolean canFastSkipSingleThreadStep() {
        if (!(isActive()
                && !aborted
                && !finished
                && !spontaneousThreadAdopted
                && liveThreadCount <= 1
                && pendingVirtualTimers.get() == 0
                && !hasExternalIoWaitersFast()
                && config.stepCostNs <= 0L
                && Thread.currentThread() == activeJavaThread)) {
            return false;
        }
        debitFastSkipTicks(1L, "");
        return true;
    }

    public boolean canFastSkipSingleThreadFieldAccess() {
        if (!(isActive()
                && !aborted
                && !finished
                && !spontaneousThreadAdopted
                && liveThreadCount <= 1
                && pendingVirtualTimers.get() == 0
                && !hasExternalIoWaitersFast()
                && config.stepCostNs <= 0L
                && (!(config.detectRaces || config.staleReads || config.detectCheckThenAct) || nextThreadId <= 1)
                && Thread.currentThread() == activeJavaThread)) {
            return false;
        }
        debitFastSkipTicks(1L, "");
        return true;
    }

    /**
     * Loop back-edge variant of {@link #canFastSkipSingleThreadStep()}: the hook samples one in
     * {@code iterations} back-edges, so the sample debits that many ticks (A2:TIME-02).
     */
    public boolean canFastSkipSingleThreadLoopBackEdge(int iterations, String loc) {
        if (!(isActive()
                && !aborted
                && !finished
                && !spontaneousThreadAdopted
                && liveThreadCount <= 1
                && pendingVirtualTimers.get() == 0
                && !hasExternalIoWaitersFast()
                && config.stepCostNs <= 0L
                && Thread.currentThread() == activeJavaThread)) {
            return false;
        }
        debitFastSkipTicks(iterations, loc);
        return true;
    }

    // A2:TIME-02 / F-SYNC-44: single-thread fast paths skip checkStep, so they debit the max_steps
    // budget here instead: 4096 fast-skipped hooks (lines, field accesses, loop iterations) cost one
    // step, so single-threaded setup stays nearly free while a runaway loop still ends (default budget:
    // ~400M iterations). Pure function of the execution (no wall clock), only touched by the active
    // thread, and never emits anything unless the budget is exceeded, so in-budget step numbering and
    // eventHash are unchanged.
    static final int FAST_SKIP_TICKS_PER_STEP_SHIFT = 12;
    private long fastSkipTicks = 0L;

    private void debitFastSkipTicks(long ticks, String loc) {
        long prev = fastSkipTicks;
        long now = prev + ticks;
        fastSkipTicks = now;
        long debt = now >>> FAST_SKIP_TICKS_PER_STEP_SHIFT;
        if (debt != (prev >>> FAST_SKIP_TICKS_PER_STEP_SHIFT)
                && config.maxSteps > 0L
                && step + debt > config.maxSteps) {
            abortFastSkipBudgetExceeded(debt, loc);
        }
    }

    private void abortFastSkipBudgetExceeded(long debt, String loc) {
        schedLock.lock();
        try {
            checkAbortedLocked();
            if (finished) {
                return;
            }
            ThreadState me = threadMap.get(Thread.currentThread());
            String tid = me != null ? me.tid : ("T" + activeTid);
            step++;
            FailureInfo info = new FailureInfo();
            info.kind = "step_budget_exhausted";
            info.message = "max_steps exceeded (" + config.maxSteps + ")";
            info.step = step;
            info.thread = tid;
            info.detail = "single_thread_fast_path_steps=" + debt;
            emitEventLocked(step, tid, EventKind.TIMEOUT, "max_steps", loc != null ? loc : "", "",
                    info.message + " single_thread_fast_path_steps=" + debt);
            abortLocked("timeout", info);
            throw new RewindAbortError("timeout", info.message);
        } finally {
            schedLock.unlock();
        }
    }

    private int classifyFieldAccessForYield(int tid, String owner, String name, boolean isWrite) {
        return classifyFieldAccessForYield(tid, owner, name, "", isWrite);
    }

    private int classifyFieldAccessForYield(int tid, String owner, String name, String descriptor, boolean isWrite) {
        if (!config.sharedFieldsOnly) {
            return FIELD_ACCESS_SHARED;
        }
        String safeOwner = owner != null ? owner : "";
        String safeName = name != null ? name : "";
        String safeDesc = descriptor != null ? descriptor : "";
        String fieldLookupKey = safeDesc.isEmpty() ? safeName : (safeName + "|" + safeDesc);
        ConcurrentHashMap<String, Long> byField = sharedFieldOwners.get(safeOwner);
        if (byField == null) {
            byField = new ConcurrentHashMap<>();
            ConcurrentHashMap<String, Long> prevMap = sharedFieldOwners.putIfAbsent(safeOwner, byField);
            if (prevMap != null) {
                byField = prevMap;
            }
        }
        long tidMask = (tid >= 0 && tid < 56) ? (1L << tid) : SHARED_FIELD_MASK;
        Long cur = byField.get(fieldLookupKey);
        if (cur == null) {
            long initial = (tidMask == SHARED_FIELD_MASK)
                    ? SHARED_FIELD_MASK
                    : (tidMask | (isWrite ? FIELD_SEEN_WRITE : FIELD_SEEN_READ));
            Long prev = byField.putIfAbsent(fieldLookupKey, Long.valueOf(initial));
            if (prev == null) {
                return tidMask == SHARED_FIELD_MASK ? FIELD_ACCESS_SHARED : FIELD_ACCESS_SKIP;
            }
            cur = prev;
        }
        long prevMask = cur.longValue();
        if (prevMask == SHARED_FIELD_MASK) {
            return FIELD_ACCESS_SHARED;
        }
        long prevOwner = prevMask & FIELD_OWNER_BITS_MASK;
        if (prevOwner != tidMask) {
            byField.put(fieldLookupKey, Long.valueOf(SHARED_FIELD_MASK));
            return FIELD_ACCESS_SHARED;
        }
        if (liveThreadCount <= 1) {
            return FIELD_ACCESS_SKIP;
        }
        if (isWrite || (prevMask & FIELD_SEEN_WRITE) != 0L) {
            int probes = (int) ((prevMask & FIELD_PROBE_MASK) >>> FIELD_PROBE_SHIFT);
            if (probes < MAX_SINGLE_OWNER_RMW_PROBES) {
                long updated = (prevMask & ~FIELD_PROBE_MASK)
                        | (isWrite ? FIELD_SEEN_WRITE : FIELD_SEEN_READ)
                        | (((long) (probes + 1)) << FIELD_PROBE_SHIFT);
                byField.put(fieldLookupKey, Long.valueOf(updated));
                return FIELD_ACCESS_PROBE;
            }
        }
        return FIELD_ACCESS_SKIP;
    }

    public void checkStep(String loc, String op) {
        if (FOREIGN_ASYNC_THREADS.get() != 0 && inForeignAsyncWork()) return;
        if (Thread.currentThread() == FAST_SINGLE_THREAD) return;
        if (!isActive()) return;
        if (canFastSkipSingleThreadStep()) {
            if (config.gcChaos) {
                maybeTriggerGcChaos(loc);
            }
            return;
        }
        ThreadState meFast = activeThreadState;
        if (meFast != null
                && meFast.javaThread == Thread.currentThread()
                && meFast.stepLease > 0
                && !meFast.yieldedByWatchdog
                && !aborted && !finished) {
            int opCode = resolveOpCode(op);
            if ((opCode == OP_LINE || opCode == OP_CUSTOM)
                    && !isSyncOrSharedMemYield(EventKind.STEP, opCode)
                    && (OP_FLAGS[opCode] & (OP_FLAG_SPIN | OP_FLAG_RESET_TINY_POLL | OP_FLAG_SYNC_YIELD)) == 0) {
                int idx = meFast.leasedCount;
                if (idx < 64) {
                    meFast.leasedCount = idx + 1;
                    meFast.stepLease--;
                    meFast.leaseKinds[idx] = EventKind.STEP;
                    meFast.leaseOpCodes[idx] = opCode;
                    meFast.leaseOps[idx] = op != null ? op : "";
                    meFast.leaseLocs[idx] = loc != null ? loc : "";
                    meFast.leaseRes[idx] = "";
                    meFast.leaseReadTargets[idx] = null;
                    heartbeatSeq++;
                    return;
                }
            }
        }
        schedLock.lock();
        try {
            commitPendingLeaseLocked(activeThreadState);
            ThreadState me = requireManagedThreadLocked(false);
            if (me == null || me.clinitDepth > 0) return;
            checkAbortedLocked();
            yieldPointLocked(me, EventKind.STEP, op, loc, "", "", ScheduleCodec.KIND_YIELD);
        } finally {
            schedLock.unlock();
        }
        if (config.gcChaos) {
            maybeTriggerGcChaos(loc);
        }
    }

    public void onObservationPoint(String loc, String detail) {
        if (!isActive()) {
            return;
        }
        if (canFastSkipSingleThreadStep()) {
            return;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked(false);
            if (me == null) {
                return;
            }
            checkAbortedLocked();
            yieldPointLocked(
                    me,
                    EventKind.STEP,
                    OP_OBSERVE,
                    "OBSERVE",
                    loc != null ? loc : "",
                    "observe",
                    detail != null ? detail : "",
                    ScheduleCodec.KIND_YIELD,
                    false
            );
        } finally {
            schedLock.unlock();
        }
    }

    public RewindAsyncBoundary.AsyncTaskToken beginAsyncEnqueue(
            Object executor,
            boolean rewindManaged,
            String op,
            String loc
    ) {
        if (!active) {
            return null;
        }
        String safeLoc = loc != null ? loc : "";
        schedLock.lock();
        try {
            if (!active || aborted || finished) {
                return null;
            }
            ThreadState me = requireManagedThreadLocked();
            String chainId = "C" + (nextChainId++);
            String taskId = "task#" + (nextAsyncTaskId++);
            long delayMaxMs = getEffectiveQueueDelayMaxMs();
            long delayNs = 0L;
            long readyAtNs = virtualTimeNs;
            if (delayMaxMs > 0L) {
                long delayMs = queueDelayRng.nextBound(delayMaxMs + 1L);
                delayNs = satMul(delayMs, 1_000_000L);
                readyAtNs = satAdd(virtualTimeNs, delayNs);
            }
            long[] enqueuerHb = me != null ? vcClone(me.hbClock) : null;
            if (me != null) {
                me.hbClock = vcBump(me.hbClock, me.id);
            }
            RewindAsyncBoundary.AsyncTaskToken token = new RewindAsyncBoundary.AsyncTaskToken(
                    taskId, chainId, readyAtNs, delayNs, rewindManaged, executor, enqueuerHb, sessionGeneration);
            if (me != null) {
                yieldPointLocked(
                        me,
                        EventKind.STEP,
                        OP_ASYNC_ENQUEUE,
                        "ASYNC_ENQUEUE",
                        safeLoc,
                        "chain=" + chainId,
                        "task=" + taskId,
                        ScheduleCodec.KIND_YIELD,
                        false
                );
            }
            if (delayNs > 0L) {
                String tid = me != null ? me.tid : ("T" + activeTid);
                emitEventLocked(
                        step,
                        tid,
                        EventKind.STEP,
                        "QUEUE_DELAY",
                        safeLoc,
                        "chain=" + chainId,
                        "delay_ns=" + delayNs + " task=" + taskId
                );
            }
            return token;
        } finally {
            schedLock.unlock();
        }
    }

    public void recordAsyncEnqueuedPending(RewindAsyncBoundary.AsyncTaskToken token) {
        if (token == null) {
            return;
        }
        schedLock.lock();
        try {
            if (!aborted && !finished && !token.entered.get() && token.countedPending.compareAndSet(false, true)) {
                FAST_SINGLE_THREAD = null;
                pendingExternalAsyncTasks++;
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void enterAsyncTask(RewindAsyncBoundary.AsyncTaskToken token, String op, String loc) {
        String safeLoc = loc != null ? loc : "";
        schedLock.lock();
        try {
            if (aborted || finished) {
                if (token != null) {
                    token.entered.set(true);
                    if (token.countedPending.compareAndSet(true, false) && pendingExternalAsyncTasks > 0) {
                        pendingExternalAsyncTasks--;
                    }
                    token.arrivedLatch.countDown();
                }
                return;
            }
            Thread curr = Thread.currentThread();
            ThreadState me = threadMap.get(curr);
            if (me == null) {
                UnmanagedThreadPolicy policy = getEffectiveUnmanagedPolicy();
                if (policy == UnmanagedThreadPolicy.FAIL || policy == UnmanagedThreadPolicy.IGNORE) {
                    if (token != null) {
                        token.entered.set(true);
                        if (token.countedPending.compareAndSet(true, false) && pendingExternalAsyncTasks > 0) {
                            pendingExternalAsyncTasks--;
                        }
                        token.arrivedLatch.countDown();
                    }
                    requireManagedThreadLocked(true);
                    return;
                }
                if (isJvmInternalThreadObj(curr)
                        || isRewindInternalBypassThread(curr)
                        || (httpBridgeUsed && isBridgedHttpThread(curr.getName()))) {
                    if (token != null) {
                        token.entered.set(true);
                        if (token.countedPending.compareAndSet(true, false) && pendingExternalAsyncTasks > 0) {
                            pendingExternalAsyncTasks--;
                        }
                        token.arrivedLatch.countDown();
                    }
                    return;
                }
                me = adoptCurrentThreadLocked(curr, false);
            } else if (me.idleInExternalPool) {
                me.idleInExternalPool = false;
                me.waitingForResource = null;
                RewindAsyncBoundary.unmarkExternalWorkerIdle(curr);
                liveThreadCount++;
            }

            if (token != null) {
                token.entered.set(true);
                if (token.countedPending.compareAndSet(true, false) && pendingExternalAsyncTasks > 0) {
                    pendingExternalAsyncTasks--;
                }
                if (token.enqueuerHb != null) {
                    me.hbClock = vcMerge(me.hbClock, token.enqueuerHb);
                }
                me.externalTaskDepth++;
                if (token.readyAtNs > virtualTimeNs && me.externalTaskDepth == 1) {
                    me.status = ThreadStatus.BLOCKED;
                    me.hasTimeout = true;
                    me.wakeTimeNs = token.readyAtNs;
                    me.waitingForResource = "queue.delay";
                } else {
                    me.status = ThreadStatus.RUNNABLE;
                    me.hasTimeout = false;
                    me.waitingForResource = null;
                }
                recordWakeupTargetLocked(me);
                externalIoCond.signalAll();
                RewindAsyncBoundary.markTokenPoolBusy(token);
                token.arrivedLatch.countDown();
            } else {
                me.externalTaskDepth++;
                me.status = ThreadStatus.RUNNABLE;
                me.hasTimeout = false;
                me.waitingForResource = null;
                recordWakeupTargetLocked(me);
                externalIoCond.signalAll();
            }

            if (me.status == ThreadStatus.BLOCKED && activeTid == me.id) {
                yieldPointLocked(
                        me,
                        EventKind.SLEEP,
                        OP_CUSTOM,
                        "queue.delay.wait",
                        safeLoc,
                        token != null ? ("chain=" + token.chainId) : "",
                        token != null ? ("delay_ns=" + token.delayNs) : "",
                        ScheduleCodec.KIND_CLOCK_JUMP,
                        false
                );
            } else {
                waitForTurnLocked(me);
            }
            if (aborted || finished) {
                return;
            }
            me.waitingForResource = null;
            yieldPointLocked(
                    me,
                    EventKind.STEP,
                    OP_ASYNC_DEQUEUE,
                    "ASYNC_DEQUEUE",
                    safeLoc,
                    token != null ? ("chain=" + token.chainId) : "",
                    token != null ? ("task=" + token.taskId) : "",
                    ScheduleCodec.KIND_YIELD,
                    false
            );
        } finally {
            schedLock.unlock();
        }
    }

    public void exitAsyncTask(RewindAsyncBoundary.AsyncTaskToken token, String op, String loc) {
        String safeLoc = loc != null ? loc : "";
        schedLock.lock();
        try {
            Thread curr = Thread.currentThread();
            if (isRewindInternalBypassThread(curr)) {
                return;
            }
            ThreadState me = threadMap.get(curr);
            if (me == null) {
                return;
            }
            if (me.externalTaskDepth > 0) {
                me.externalTaskDepth--;
            }
            if (me.adopted && me.externalTaskDepth == 0 && !me.exited && !aborted && !finished) {
                me.status = ThreadStatus.BLOCKED;
                me.hasTimeout = false;
                me.waitingForResource = "pool.idle";
                me.idleInExternalPool = true;
                me.consecutiveSteps = 0;
                me.consecutiveSyncSteps = 0;
                wakeupQueue.remove(me.id);
                liveThreadCount--;
                RewindAsyncBoundary.markExternalWorkerIdle(curr);
                emitEventLocked(
                        step,
                        me.tid,
                        EventKind.STEP,
                        "ASYNC_TASK_END",
                        safeLoc,
                        token != null ? ("chain=" + token.chainId) : "",
                        ""
                );
                if (activeTid == me.id && pendingExternalAsyncTasks > 0 && token != null
                        && collectRunnableLocked().isEmpty()
                        && ExternalPoolHandoff.workerTakesNextQueuedTask(token.executor)) {
                    return; // A2:CON-10: keep the turn; this worker's next enterAsyncTask is the only possible arrival
                }
                if (activeTid == me.id) {
                    scheduleNextOnPoolIdleLocked(me);
                }
            }
        } finally {
            schedLock.unlock();
        }
    }

    private void scheduleNextOnPoolIdleLocked(ThreadState idleThread) {
        List<ThreadState> runnable = collectRunnableLocked();
        if (runnable.isEmpty()
                && !hasAnyTimedWaitersLocked()
                && !hasPendingExternalIoWaitersLocked()
                && pendingExternalAsyncTasks <= 0) {
            if (!hasAnyLiveThreadsLocked()) {
                return;
            }
            if (!rescueIoWaitersLocked() && !awaitRealLockContentionLocked(false)) {
                detectAndAbortDeadlockLocked(idleThread.tid);
                return;
            }
        }
        step++;
        boolean isHandoff = pendingWakeupHandoff;
        pendingWakeupHandoff = false;
        ThreadState chosen = selectAndRecordDecisionLocked(
                ScheduleCodec.KIND_YIELD, true, isHandoff, "", "", "async.idle");
        activeTid = chosen.id;
        activeJavaThread = chosen.javaThread;
        activeThreadState = chosen;
        heartbeatSeq++;
        chosen.turnCond.signal();
    }

    public String nextCfChainId() {
        schedLock.lock();
        try {
            return "C" + (nextChainId++);
        } finally {
            schedLock.unlock();
        }
    }

    public String getCurrentTid() {
        schedLock.lock();
        try {
            ThreadState me = threadMap.get(Thread.currentThread());
            return me != null ? me.tid : ("T" + activeTid);
        } finally {
            schedLock.unlock();
        }
    }

    public void emitCfEvent(String op, String chainId, String loc, String detail, boolean yieldIfMulti) {
        if (!active) {
            return;
        }
        String safeOp = (op != null && !op.isEmpty()) ? op : "CF_COMPLETE";
        String safeChain = chainId != null ? chainId : "";
        String safeLoc = loc != null ? loc : "";
        String safeDetail = detail != null ? detail : "";
        schedLock.lock();
        try {
            if (aborted || finished) {
                return;
            }
            ThreadState me = threadMap.get(Thread.currentThread());
            if (yieldIfMulti && liveThreadCount > 1 && me != null) {
                yieldPointLocked(
                        me,
                        EventKind.STEP,
                        resolveOpCode(safeOp),
                        safeOp,
                        safeLoc,
                        "chain=" + safeChain,
                        safeDetail,
                        ScheduleCodec.KIND_YIELD,
                        false
                );
            } else {
                String tid = me != null ? me.tid : ("T" + activeTid);
                emitEventLocked(step, tid, EventKind.STEP, safeOp, safeLoc, "chain=" + safeChain, safeDetail);
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void recordAsyncCallbackRegister(String op, String chainId, String loc) {
        if (!active) {
            return;
        }
        String safeChain = chainId != null ? chainId : "";
        String safeLoc = loc != null ? loc : "";
        String safeDetail = (op != null && !op.isEmpty()) ? ("op=" + op) : "";
        schedLock.lock();
        try {
            if (aborted || finished) {
                return;
            }
            ThreadState me = threadMap.get(Thread.currentThread());
            String tid = me != null ? me.tid : ("T" + activeTid);
            emitEventLocked(step, tid, EventKind.STEP, "CF_REGISTER", safeLoc, "chain=" + safeChain, safeDetail);
        } finally {
            schedLock.unlock();
        }
    }

    public void enterAsyncCallback(String op, String chainId, String loc) {
        if (!active) {
            return;
        }
        String safeChain = chainId != null ? chainId : "";
        String safeLoc = loc != null ? loc : "";
        String safeDetail = (op != null && !op.isEmpty()) ? ("op=" + op) : "";
        schedLock.lock();
        try {
            if (aborted || finished) {
                return;
            }
            Thread curr = Thread.currentThread();
            ThreadState me = threadMap.get(curr);
            if (me == null) {
                me = requireManagedThreadLocked(true);
                if (me == null) {
                    return;
                }
            } else if (me.idleInExternalPool) {
                me.idleInExternalPool = false;
                me.waitingForResource = null;
                RewindAsyncBoundary.unmarkExternalWorkerIdle(curr);
                liveThreadCount++;
                me.status = ThreadStatus.RUNNABLE;
                me.hasTimeout = false;
                recordWakeupTargetLocked(me);
                externalIoCond.signalAll();
            }
            if (activeTid != me.id && !aborted && !finished) {
                waitForTurnLocked(me);
            }
            if (aborted || finished) {
                return;
            }
            me.externalTaskDepth++;
            yieldPointLocked(
                    me,
                    EventKind.STEP,
                    OP_CF_CALLBACK_START,
                    "CF_CALLBACK_START",
                    safeLoc,
                    "chain=" + safeChain,
                    safeDetail,
                    ScheduleCodec.KIND_YIELD,
                    false
            );
        } finally {
            schedLock.unlock();
        }
    }

    public void exitAsyncCallback(String op, String chainId, String loc) {
        String safeChain = chainId != null ? chainId : "";
        String safeLoc = loc != null ? loc : "";
        String safeDetail = (op != null && !op.isEmpty()) ? ("op=" + op) : "";
        schedLock.lock();
        try {
            Thread curr = Thread.currentThread();
            if (isRewindInternalBypassThread(curr)) {
                return;
            }
            ThreadState me = threadMap.get(curr);
            if (me == null) {
                return;
            }
            if (!aborted && !finished) {
                emitEventLocked(step, me.tid, EventKind.STEP, "CF_CALLBACK_END", safeLoc,
                        "chain=" + safeChain, safeDetail);
            }
            if (me.externalTaskDepth > 0) {
                me.externalTaskDepth--;
            }
            if (me.adopted && me.externalTaskDepth == 0 && !me.exited && !aborted && !finished) {
                me.status = ThreadStatus.BLOCKED;
                me.hasTimeout = false;
                me.waitingForResource = "pool.idle";
                me.idleInExternalPool = true;
                me.consecutiveSteps = 0;
                me.consecutiveSyncSteps = 0;
                wakeupQueue.remove(me.id);
                liveThreadCount--;
                RewindAsyncBoundary.markExternalWorkerIdle(curr);
                if (activeTid == me.id) {
                    scheduleNextOnPoolIdleLocked(me);
                }
            }
        } finally {
            schedLock.unlock();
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
            // A2:MR-01: only managed threads may draw from gcRng; bypassed/internal threads (e.g. the
            // late cleaner worker) reach this from hooks at wall-clock-dependent moments.
            ThreadState me = threadMap.get(Thread.currentThread());
            if (me == null) {
                return;
            }
            if (gcChaosCount < MAX_GC_TRIGGERS && gcRng.nextIntBound(32) == 0) {
                gcChaosCount++;
                shouldGc = true;
                String tid = me.tid;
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
                // A2:MR-01/02: the one in-session cleaner polling point, after a seeded collection
                // request, outside schedLock, on the managed thread that drew it.
                RewindCleaner.pollAfterCollection();
            } finally {
                IN_GC_CHAOS.remove();
            }
        }
    }

    public boolean isDetectRacesEnabled() {
        return isActive() && config.detectRaces;
    }

    public boolean isStaleReadsEnabled() {
        return isActive() && config.staleReads;
    }

    public boolean isTimeoutChaosEnabled() {
        return isActive() && config.timeoutChaos;
    }

    public boolean hasSpawnedMultipleThreads() {
        return nextThreadId > 1;
    }

    public void adjustPendingVirtualTimers(int delta) {
        schedLock.lock();
        try {
            pendingVirtualTimers.addAndGet(delta);
            updateFastSingleThreadLocked();
        } finally {
            schedLock.unlock();
        }
    }

    public boolean hasPendingVirtualTimers() {
        return pendingVirtualTimers.get() > 0;
    }

    private static long[] vcEnsure(long[] vc, int tid) {
        if (vc == null) {
            return new long[Math.max(8, tid + 1)];
        }
        if (tid < vc.length) {
            return vc;
        }
        int newLen = Math.max(vc.length << 1, tid + 1);
        return Arrays.copyOf(vc, newLen);
    }

    private static long vcGet(long[] vc, int tid) {
        if (vc == null || tid < 0 || tid >= vc.length) {
            return 0L;
        }
        return vc[tid];
    }

    private static long vcGetEffective(ThreadState me, int tid) {
        long best = vcGet(me.hbClock, tid);
        List<long[]> overlays = me.hbOverlayStack;
        for (int i = overlays.size() - 1; i >= 0; i--) {
            long v = vcGet(overlays.get(i), tid);
            if (v > best) {
                best = v;
            }
        }
        return best;
    }

    private static long[] vcCloneEffective(ThreadState me) {
        long[] out = vcClone(me.hbClock);
        List<long[]> overlays = me.hbOverlayStack;
        for (int i = 0; i < overlays.size(); i++) {
            out = vcMerge(out, overlays.get(i));
        }
        return out;
    }

    public static long[] mergeClockArrays(long[] a, long[] b) {
        if (a == null) return b == null ? null : vcClone(b);
        return b == null ? a : vcMerge(a, b);
    }

    public static long currentSessionEpoch() {
        RewindScheduler sched = currentInstance;
        return (sched != null && isActive()) ? sched.sessionEpoch : 0L;
    }

    static final class ScopedHb {
        final long sessionEpoch;
        final long[] clock;

        ScopedHb(long sessionEpoch, long[] clock) {
            this.sessionEpoch = sessionEpoch;
            this.clock = clock;
        }
    }

    static final class SessionHb {
        private long sessionEpoch;
        private long[] clock;

        void mergeIntoCurrent() {
            withManagedSession(null, (sched, me) -> {
                if (sessionEpoch != sched.sessionEpoch) {
                    sessionEpoch = sched.sessionEpoch;
                    clock = null;
                } else if (clock != null) {
                    me.hbClock = vcMerge(me.hbClock, clock);
                }
                return null;
            });
        }

        void consumeIntoCurrent() {
            withManagedSession(null, (sched, me) -> {
                if (sessionEpoch != sched.sessionEpoch) {
                    sessionEpoch = sched.sessionEpoch;
                } else if (clock != null) {
                    me.hbClock = vcMerge(me.hbClock, clock);
                }
                clock = null;
                return null;
            });
        }

        void recordJoin() {
            withManagedSession(null, (sched, me) -> {
                long[] snap = vcClone(me.hbClock);
                me.hbClock = vcBump(me.hbClock, me.id);
                if (sessionEpoch != sched.sessionEpoch) {
                    sessionEpoch = sched.sessionEpoch;
                    clock = snap;
                } else {
                    clock = mergeClockArrays(clock, snap);
                }
                return null;
            });
        }

        void replace() {
            withManagedSession(null, (sched, me) -> {
                long[] snap = vcClone(me.hbClock);
                me.hbClock = vcBump(me.hbClock, me.id);
                sessionEpoch = sched.sessionEpoch;
                clock = snap;
                return null;
            });
        }
    }

    private static <T> T withManagedSession(T fallback, BiFunction<RewindScheduler, ThreadState, T> action) {
        if (FOREIGN_ASYNC_THREADS.get() != 0 && inForeignAsyncWork()) return fallback;
        RewindScheduler sched = currentInstance;
        if (sched == null) return fallback;
        sched.schedLock.lock();
        try {
            if (!isActive() || sched != currentInstance) return fallback;
            ThreadState me = sched.threadMap.get(Thread.currentThread());
            return me == null || me.exited ? fallback : action.apply(sched, me);
        } finally {
            sched.schedLock.unlock();
        }
    }

    private static <T> T withManagedThread(T fallback, Function<ThreadState, T> action) {
        return withManagedSession(fallback, (sched, me) -> action.apply(me));
    }

    public static long[] snapshotAndBumpHbClock() {
        return withManagedThread(null, me -> {
            long[] snapshot = vcClone(me.hbClock);
            me.hbClock = vcBump(me.hbClock, me.id);
            return snapshot;
        });
    }

    static ScopedHb snapshotScopedHb() {
        return withManagedSession(null, (sched, me) -> {
            long[] snap = vcClone(me.hbClock);
            me.hbClock = vcBump(me.hbClock, me.id);
            return new ScopedHb(sched.sessionEpoch, snap);
        });
    }

    static void mergeScopedHb(ScopedHb scoped) {
        if (scoped != null && scoped.clock != null) {
            withManagedSession(null, (sched, me) -> {
                if (scoped.sessionEpoch == sched.sessionEpoch) {
                    me.hbClock = vcMerge(me.hbClock, scoped.clock);
                }
                return null;
            });
        }
    }

    static long[] unwrapScopedHbForCurrentSession(ScopedHb scoped) {
        return (scoped != null && scoped.sessionEpoch == currentSessionEpoch()) ? scoped.clock : null;
    }

    static final class HbOverlayToken {
        final long sessionEpoch;
        final int previousDepth;

        HbOverlayToken(long sessionEpoch, int previousDepth) {
            this.sessionEpoch = sessionEpoch;
            this.previousDepth = previousDepth;
        }
    }

    static void mergeClock(long sessionEpoch, long[] clock) {
        if (sessionEpoch != 0L && clock != null) {
            withManagedSession(null, (sched, me) -> {
                if (sessionEpoch == sched.sessionEpoch) {
                    me.hbClock = vcMerge(me.hbClock, clock);
                }
                return null;
            });
        }
    }

    static HbOverlayToken pushHbOverlay(ScopedHb scoped) {
        return scoped == null ? null : pushHbOverlay(scoped.sessionEpoch, scoped.clock);
    }

    static HbOverlayToken pushHbOverlay(long sessionEpoch, long[] clock) {
        if (sessionEpoch == 0L || clock == null) {
            return null;
        }
        return withManagedSession(null, (sched, me) -> {
            if (sessionEpoch != sched.sessionEpoch) {
                return null;
            }
            int prevDepth = me.hbOverlayStack.size();
            me.hbOverlayStack.add(clock);
            return new HbOverlayToken(sched.sessionEpoch, prevDepth);
        });
    }

    static HbOverlayToken pushHbOverlay(long epoch1, long[] clock1, long epoch2, long[] clock2) {
        boolean has1 = epoch1 != 0L && clock1 != null;
        boolean has2 = epoch2 != 0L && clock2 != null;
        if (!has1 && !has2) {
            return null;
        }
        return withManagedSession(null, (sched, me) -> {
            boolean match1 = has1 && epoch1 == sched.sessionEpoch;
            boolean match2 = has2 && epoch2 == sched.sessionEpoch;
            if (!match1 && !match2) {
                return null;
            }
            int prevDepth = me.hbOverlayStack.size();
            if (match1) {
                me.hbOverlayStack.add(clock1);
            }
            if (match2) {
                me.hbOverlayStack.add(clock2);
            }
            return new HbOverlayToken(sched.sessionEpoch, prevDepth);
        });
    }

    static void popHbOverlay(HbOverlayToken token) {
        if (token == null) {
            return;
        }
        withManagedSession(null, (sched, me) -> {
            if (token.sessionEpoch == sched.sessionEpoch) {
                while (me.hbOverlayStack.size() > token.previousDepth) {
                    me.hbOverlayStack.remove(me.hbOverlayStack.size() - 1);
                }
            }
            return null;
        });
    }

    public static void mergeHbClock(long[] clock) {
        if (clock != null) withManagedThread(null, me -> me.hbClock = vcMerge(me.hbClock, clock));
    }

    public static void recordHeldResourceAcquired(String resourceId) {
        if (resourceId != null) withManagedThread(null, me -> me.heldResources.add(resourceId));
    }

    public static void recordHeldResourceReleased(String resourceId) {
        if (resourceId != null) withManagedThread(null, me -> me.heldResources.remove(resourceId));
    }

    public static void recordHeldResourceReleased(int tid, long sessionEpoch, String resourceId) {
        if (resourceId == null || tid < 0 || sessionEpoch == 0L) {
            return;
        }
        RewindScheduler sched = currentInstance;
        if (sched == null) {
            return;
        }
        sched.schedLock.lock();
        try {
            if (!isActive() || sched != currentInstance || sched.sessionEpoch != sessionEpoch) {
                return;
            }
            ThreadState owner = sched.threadsById.get(tid);
            if (owner != null) {
                owner.heldResources.remove(resourceId);
            }
        } finally {
            sched.schedLock.unlock();
        }
    }

    public static int currentThreadId() {
        return withManagedThread(-1, me -> me.id);
    }

    private static long[] vcMerge(long[] dst, long[] src) {
        if (src == null) {
            return dst;
        }
        int maxIdx = src.length - 1;
        while (maxIdx >= 0 && src[maxIdx] == 0L) {
            maxIdx--;
        }
        if (maxIdx < 0) {
            return dst;
        }
        dst = vcEnsure(dst, maxIdx);
        for (int i = 0; i <= maxIdx; i++) {
            long s = src[i];
            if (s > dst[i]) {
                dst[i] = s;
            }
        }
        return dst;
    }

    private static long[] vcClone(long[] src) {
        return src == null ? null : Arrays.copyOf(src, src.length);
    }

    private static long[] vcBump(long[] vc, int tid) {
        vc = vcEnsure(vc, tid);
        long cur = vc[tid];
        vc[tid] = (cur == 0L ? 1L : cur) + 1L;
        return vc;
    }

    private static long packEpoch(int tid, long clock) {
        return (((long) tid) << 48) | clock;
    }

    private static int epochTid(long epoch) {
        return (int) (epoch >>> 48);
    }

    private static long epochClock(long epoch) {
        return epoch & ((1L << 48) - 1L);
    }

    private static boolean canPackEpoch(int tid, long clock) {
        return tid >= 0 && tid < 65535 && clock > 0L && clock < (1L << 48);
    }

    private static boolean sameLockset(Set<String> existing, Set<String> current) {
        if (current.isEmpty()) {
            return existing != null && existing.isEmpty();
        }
        return existing != null && existing.size() == current.size() && existing.containsAll(current);
    }

    private static Set<String> reuseOrCopyLockset(Set<String> existing, Set<String> current) {
        if (current.isEmpty()) {
            return Collections.emptySet();
        }
        if (existing != null && existing.size() == current.size() && existing.containsAll(current)) {
            return existing;
        }
        return new LinkedHashSet<>(current);
    }

    public static boolean shouldInjectTimeoutChaosIfActive(String res, String loc) {
        if (!isActive()) {
            return false;
        }
        RewindScheduler sched = currentInstance;
        if (sched == null || !sched.config.timeoutChaos) {
            return false;
        }
        return sched.shouldInjectTimeoutChaos("", res, loc);
    }

    public boolean shouldInjectTimeoutChaos(String opDetail, String res, String loc) {
        if (!isActive() || !config.timeoutChaos) {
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
        onFieldAccess(owner, owner, name, "", false, isWrite, false, loc);
    }

    public void onFieldAccess(Object target, String owner, String name, boolean isWrite, boolean isVolatile, String loc) {
        onFieldAccess(target, owner, name, "", false, isWrite, isVolatile, loc);
    }

    public void onFieldAccess(
            Object target,
            String owner,
            String name,
            String descriptor,
            boolean isWrite,
            boolean isVolatile,
            String loc
    ) {
        onFieldAccess(target, owner, name, descriptor, false, isWrite, isVolatile, loc);
    }

    public void onFieldAccess(
            Object target,
            String owner,
            String name,
            String descriptor,
            boolean ownerCanonical,
            boolean isWrite,
            boolean isVolatile,
            String loc
    ) {
        onFieldAccessImpl(target, owner, name, descriptor, ownerCanonical, isWrite, isVolatile, loc, false);
    }

    public void onFieldAccessDeferred(
            Object target,
            String owner,
            String name,
            String descriptor,
            boolean ownerCanonical,
            boolean isWrite,
            boolean isVolatile,
            String loc
    ) {
        onFieldAccessImpl(target, owner, name, descriptor, ownerCanonical, isWrite, isVolatile, loc, true);
    }

    private void onFieldAccessImpl(
            Object target,
            String owner,
            String name,
            String descriptor,
            boolean ownerCanonical,
            boolean isWrite,
            boolean isVolatile,
            String loc,
            boolean deferWriteEffects
    ) {
        if (FOREIGN_ASYNC_THREADS.get() != 0 && inForeignAsyncWork()) return;
        if (Thread.currentThread() == FAST_SINGLE_THREAD) return;
        if (!isActive()) {
            return;
        }
        if (canFastSkipSingleThreadFieldAccess()) {
            return;
        }
        String safeDesc = descriptor != null ? descriptor : "";
        if (target instanceof Class<?> || target instanceof String || target instanceof LegacyStaticTarget) {
            StaticTargetResolution resolved = resolveStaticTargetAndOwner(
                    target, owner, name, safeDesc, ownerCanonical);
            target = resolved.target;
            owner = resolved.canonicalOwner;
        } else {
            owner = ownerCanonical ? owner : resolveCanonicalFieldOwner(target, owner, name, safeDesc);
        }
        int filterAction = -1;
        if (config.sharedFieldsOnly
                && !aborted
                && !finished
                && config.stepCostNs <= 0L
                && !config.detectRaces
                && !config.staleReads
                && !config.detectCheckThenAct) {
            Thread curr = Thread.currentThread();
            ThreadState meFast = activeThreadState;
            if (meFast != null
                    && meFast.javaThread == curr
                    && curr == activeJavaThread
                    && !meFast.yieldedByWatchdog
                    && meFast.clinitDepth == 0) {
                filterAction = classifyFieldAccessForYield(meFast.id, owner, name, safeDesc, isWrite);
                if (filterAction == FIELD_ACCESS_SKIP) {
                    return;
                }
            }
        }
        if (!isVolatile && !config.sharedFieldsOnly && !deferWriteEffects) {
            ThreadState meFast = activeThreadState;
            if (meFast != null
                    && meFast.javaThread == Thread.currentThread()
                    && meFast.stepLease > 0
                    && !meFast.yieldedByWatchdog
                    && !aborted && !finished) {
                int idx = meFast.leasedCount;
                if (idx < 64) {
                    meFast.leasedCount = idx + 1;
                    meFast.stepLease--;
                    meFast.leaseKinds[idx] = isWrite ? EventKind.MEM_WRITE : EventKind.MEM_READ;
                    meFast.leaseOpCodes[idx] = isWrite ? OP_PUTFIELD : OP_GETFIELD;
                    meFast.leaseOps[idx] = isWrite ? "putfield" : "getfield";
                    meFast.leaseLocs[idx] = loc != null ? loc : "";
                    meFast.leaseRes[idx] = owner + "." + name;
                    meFast.leaseReadTargets[idx] = isWrite ? null : target;
                    heartbeatSeq++;
                    return;
                }
            }
        }
        schedLock.lock();
        try {
            commitPendingLeaseLocked(activeThreadState);
            ThreadState me = requireManagedThreadLocked(false);
            if (me == null || me.clinitDepth > 0) return;
            checkAbortedLocked();
            boolean turbo = isInTurboPrefixLocked();
            if (!deferWriteEffects && !turbo && config.detectCheckThenAct && nextThreadId > 1 && target != null) {
                recordFieldCheckThenActLocked(me, target, owner, name, safeDesc, isWrite, loc);
            }
            int action = FIELD_ACCESS_SKIP;
            if (liveThreadCount > 1) {
                action = (filterAction >= 0)
                        ? filterAction
                        : classifyFieldAccessForYield(me.id, owner, name, safeDesc, isWrite);
            }
            if (action == FIELD_ACCESS_SHARED || config.stepCostNs > 0L) {
                me.pendingReadTarget = isWrite ? null : target;
                try {
                    yieldPointLocked(
                            me,
                            isWrite ? EventKind.MEM_WRITE : EventKind.MEM_READ,
                            isWrite ? OP_PUTFIELD : OP_GETFIELD,
                            null,
                            loc,
                            owner + "." + name,
                            "",
                            ScheduleCodec.KIND_YIELD,
                            false
                    );
                } finally {
                    me.pendingReadTarget = null;
                }
            } else if (action == FIELD_ACCESS_PROBE) {
                yieldPointLocked(
                        me,
                        EventKind.STEP,
                        OP_CUSTOM,
                        "field.probe",
                        loc,
                        "",
                        "",
                        ScheduleCodec.KIND_YIELD,
                        false
                );
            }
            if (deferWriteEffects) {
                return;
            }
            // A2:JMM-01: commit volatile HB and race metadata after the last yield. No other managed thread
            // runs between here and the real access, so the bookkeeping is atomic with what the access observes.
            turbo = isInTurboPrefixLocked();
            if (isVolatile && (config.staleReads || config.detectRaces || config.detectCheckThenAct)
                    && nextThreadId > 1 && target != null) {
                recordVolatileHbLocked(me, target, owner, name, safeDesc, isWrite);
            }
            if (!isVolatile && isWrite && (config.staleReads || config.detectRaces || config.detectCheckThenAct)
                    && target != null && !volatileHb.isEmpty()) {
                expungeStaleVolatileHbLocked();
                String fieldId = (owner != null ? owner : "") + "#" + (name != null ? name : "");
                HbClocks clocks = volatileHb.get(new FieldKey(target, fieldId, safeDesc, null));
                if (clocks != null) {
                    clocks.releaseClock = null;
                }
            }
            if (!turbo && config.detectRaces && nextThreadId > 1 && target != null && !isVolatile) {
                recordFieldAccessLocked(me, target, owner, name, safeDesc, isWrite, loc);
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void commitDeferredFieldWrite(
            Object target,
            String owner,
            String name,
            String descriptor,
            boolean ownerCanonical,
            boolean isVolatile,
            String loc
    ) {
        if (FOREIGN_ASYNC_THREADS.get() != 0 && inForeignAsyncWork()) return;
        if (Thread.currentThread() == FAST_SINGLE_THREAD || !isActive()) {
            return;
        }
        if (!(config.staleReads || config.detectRaces || config.detectCheckThenAct)) {
            return;
        }
        String safeDesc = descriptor != null ? descriptor : "";
        if (target instanceof Class<?> || target instanceof String || target instanceof LegacyStaticTarget) {
            StaticTargetResolution resolved = resolveStaticTargetAndOwner(
                    target, owner, name, safeDesc, ownerCanonical);
            target = resolved.target;
            owner = resolved.canonicalOwner;
        } else {
            owner = ownerCanonical ? owner : resolveCanonicalFieldOwner(target, owner, name, safeDesc);
        }
        schedLock.lock();
        try {
            commitPendingLeaseLocked(activeThreadState);
            ThreadState me = requireManagedThreadLocked(false);
            if (me == null || me.clinitDepth > 0) return;
            checkAbortedLocked();
            boolean turbo = isInTurboPrefixLocked();
            if (!turbo && config.detectCheckThenAct && nextThreadId > 1 && target != null) {
                recordFieldCheckThenActLocked(me, target, owner, name, safeDesc, true, loc);
            }
            if (isVolatile && nextThreadId > 1 && target != null) {
                recordVolatileHbLocked(me, target, owner, name, safeDesc, true);
            }
            if (!isVolatile && target != null && !volatileHb.isEmpty()) {
                expungeStaleVolatileHbLocked();
                String fieldId = (owner != null ? owner : "") + "#" + (name != null ? name : "");
                HbClocks clocks = volatileHb.get(new FieldKey(target, fieldId, safeDesc, null));
                if (clocks != null) {
                    clocks.releaseClock = null;
                }
            }
            if (!turbo && config.detectRaces && nextThreadId > 1 && target != null && !isVolatile) {
                recordFieldAccessLocked(me, target, owner, name, safeDesc, true, loc);
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void onNonThreadSafeCollectionAccess(Object target, boolean isWrite, String loc) {
        if (target == null || !isActive() || Thread.currentThread() == FAST_SINGLE_THREAD || canFastSkipSingleThreadFieldAccess()) {
            return;
        }
        onFieldAccess(target, target.getClass().getName(), "$content", isWrite, false, loc);
    }

    public boolean beginUnsafeCollectionMutation(Object target, String op, String loc) {
        if (target == null || !isActive() || Thread.currentThread() == FAST_SINGLE_THREAD || canFastSkipSingleThreadFieldAccess()) {
            return false;
        }
        schedLock.lock();
        try {
            commitPendingLeaseLocked(activeThreadState);
            ThreadState me = requireManagedThreadLocked(false);
            if (me == null || me.clinitDepth > 0) {
                return false;
            }
            checkAbortedLocked();
            UnsafeMutationLock existing = activeUnsafeMutations.get(target);
            if (existing != null && existing.owner != me && !existing.owner.exited) {
                if (!isInTurboPrefixLocked() && config.detectRaces && nextThreadId > 1) {
                    recordFieldAccessLocked(me, target, target.getClass().getName(), "$content", true, loc);
                }
                throw new ConcurrentModificationException("Concurrent unsynchronized mutation of "
                        + target.getClass().getName() + " (" + op + ") by " + me.tid
                        + " while " + existing.owner.tid + " is mutating");
            }
            if (existing != null && existing.owner == me) {
                existing.depth++;
            } else {
                activeUnsafeMutations.put(target, new UnsafeMutationLock(me));
            }
            try {
                if (liveThreadCount > 1 || config.stepCostNs > 0L) {
                    yieldPointLocked(
                            me,
                            EventKind.MEM_WRITE,
                            OP_PUTFIELD,
                            null,
                            loc,
                            target.getClass().getName() + ".$mutate",
                            "",
                            ScheduleCodec.KIND_YIELD,
                            false
                    );
                }
                if (!isInTurboPrefixLocked() && config.detectRaces && nextThreadId > 1) {
                    recordFieldAccessLocked(me, target, target.getClass().getName(), "$content", true, loc);
                }
                return true;
            } catch (Throwable t) {
                UnsafeMutationLock cur = activeUnsafeMutations.get(target);
                if (cur != null && cur.owner == me) {
                    cur.depth--;
                    if (cur.depth <= 0) {
                        activeUnsafeMutations.remove(target);
                    }
                }
                throw t;
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void endUnsafeCollectionMutation(Object target) {
        if (target == null || !active) {
            return;
        }
        schedLock.lock();
        try {
            ThreadState me = threadMap.get(Thread.currentThread());
            if (me == null) {
                return;
            }
            UnsafeMutationLock existing = activeUnsafeMutations.get(target);
            if (existing != null && existing.owner == me) {
                existing.depth--;
                if (existing.depth <= 0) {
                    activeUnsafeMutations.remove(target);
                }
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void recordParallelStreamUnsafeMutation(Object target, String op, String loc, long beforeEpoch) {
        if (target == null || !isActive() || Thread.currentThread() == FAST_SINGLE_THREAD || canFastSkipSingleThreadFieldAccess()) {
            return;
        }
        schedLock.lock();
        try {
            commitPendingLeaseLocked(activeThreadState);
            ThreadState me = requireManagedThreadLocked(false);
            if (me == null || me.clinitDepth > 0) {
                return;
            }
            checkAbortedLocked();
            long myEpoch = beforeEpoch > 0L ? beforeEpoch : vcGet(me.hbClock, me.id);
            UnsafeMutationRecord prev = parallelUnsafeMutations.get(target);
            if (prev != null && prev.tid != me.id) {
                boolean prevBeforeMe = vcGetEffective(me, prev.tid) >= prev.epoch;
                boolean meBeforePrev = vcGet(prev.hbClock, me.id) >= myEpoch;
                if (!prevBeforeMe && !meBeforePrev) {
                    if (!isInTurboPrefixLocked() && config.detectRaces && nextThreadId > 1) {
                        recordFieldAccessLocked(me, target, target.getClass().getName(), "$content", true, loc);
                    }
                    throw new ConcurrentModificationException("Concurrent unsynchronized mutation of "
                            + target.getClass().getName() + " in parallel stream (" + op + ") by "
                            + me.tid + " and T" + prev.tid);
                }
            }
            parallelUnsafeMutations.put(target, new UnsafeMutationRecord(me.id, myEpoch, vcClone(me.hbClock)));
            if (liveThreadCount > 1 || config.stepCostNs > 0L) {
                yieldPointLocked(
                        me,
                        EventKind.MEM_WRITE,
                        OP_PUTFIELD,
                        null,
                        loc,
                        target.getClass().getName() + ".$mutate",
                        "",
                        ScheduleCodec.KIND_YIELD,
                        false
                );
            }
            if (!isInTurboPrefixLocked() && config.detectRaces && nextThreadId > 1) {
                recordFieldAccessLocked(me, target, target.getClass().getName(), "$content", true, loc);
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void onArrayAccess(Object arrayRef, int index, boolean isWrite, String loc) {
        if (Thread.currentThread() == FAST_SINGLE_THREAD || !isActive() || arrayRef == null) {
            return;
        }
        if (canFastSkipSingleThreadFieldAccess()) {
            return;
        }
        ThreadState meFast = activeThreadState;
        if (meFast != null
                && meFast.javaThread == Thread.currentThread()
                && meFast.stepLease > 0
                && !meFast.yieldedByWatchdog
                && !aborted && !finished) {
            int idx = meFast.leasedCount;
            if (idx < 64) {
                meFast.leasedCount = idx + 1;
                meFast.stepLease--;
                meFast.leaseKinds[idx] = isWrite ? EventKind.MEM_WRITE : EventKind.MEM_READ;
                meFast.leaseOpCodes[idx] = isWrite ? OP_PUTFIELD : OP_GETFIELD;
                meFast.leaseOps[idx] = isWrite ? "putfield" : "getfield";
                meFast.leaseLocs[idx] = loc != null ? loc : "";
                meFast.leaseRes[idx] = "array[" + index + "]";
                heartbeatSeq++;
                return;
            }
        }
        schedLock.lock();
        try {
            commitPendingLeaseLocked(activeThreadState);
            ThreadState me = requireManagedThreadLocked(false);
            if (me == null || me.clinitDepth > 0) return;
            checkAbortedLocked();
            if (liveThreadCount > 1 || config.stepCostNs > 0L) {
                yieldPointLocked(
                        me,
                        isWrite ? EventKind.MEM_WRITE : EventKind.MEM_READ,
                        isWrite ? OP_PUTFIELD : OP_GETFIELD,
                        null,
                        loc,
                        "array[" + index + "]",
                        "",
                        ScheduleCodec.KIND_YIELD,
                        false
                );
            }
            // A2:JMM-01/02: record after the last yield, and only for an index the JVM will actually access
            // (an out-of-range index throws ArrayIndexOutOfBoundsException instead of touching memory).
            boolean validElement = index >= 0 && arrayRef.getClass().isArray()
                    && index < java.lang.reflect.Array.getLength(arrayRef);
            if (isWrite && validElement
                    && (config.staleReads || config.detectRaces || config.detectCheckThenAct)
                    && !volatileHb.isEmpty()) {
                expungeStaleVolatileHbLocked();
                HbClocks clocks = volatileHb.get(new FieldKey(
                        arrayRef, RewindVarHandles.arrayElementFieldId(index), "", null));
                if (clocks != null) {
                    clocks.releaseClock = null;
                }
            }
            if (!isInTurboPrefixLocked() && config.detectRaces && nextThreadId > 1 && validElement) {
                recordFieldAccessLocked(me, arrayRef, "array", Integer.toString(index), isWrite, loc);
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void onSurgicalPoint(String siteKey, int roleCode) {
        if (!isActive()) {
            return;
        }
        String safeKey = siteKey != null ? siteKey : "";
        String roleName;
        if (roleCode == RewindSurgicalStrategy.ROLE_WINDOW_OPEN_AFTER) {
            roleName = "window_open_after";
        } else if (roleCode == RewindSurgicalStrategy.ROLE_WINDOW_CLOSE_BEFORE) {
            roleName = "window_close_before";
        } else if (roleCode == RewindSurgicalStrategy.ROLE_CONFLICT_WRITE) {
            roleName = "conflict_write";
        } else {
            roleName = "point";
        }
        schedLock.lock();
        try {
            commitPendingLeaseLocked(activeThreadState);
            ThreadState me = requireManagedThreadLocked(false);
            if (me == null || me.clinitDepth > 0) return;
            checkAbortedLocked();
            if (surgicalStrategy != null) {
                if (roleCode == RewindSurgicalStrategy.ROLE_WINDOW_OPEN_AFTER) {
                    surgicalStrategy.onWindowOpenAfter(me.id, safeKey, countRunnableLocked());
                } else if (roleCode == RewindSurgicalStrategy.ROLE_WINDOW_CLOSE_BEFORE) {
                    surgicalStrategy.onWindowCloseBefore(me.id, safeKey);
                } else if (roleCode == RewindSurgicalStrategy.ROLE_CONFLICT_WRITE) {
                    surgicalStrategy.onConflictWrite(me.id, safeKey, countRunnableLocked());
                }
            }
            yieldPointLocked(me, EventKind.STEP, "surgical." + roleName, safeKey, safeKey, "", ScheduleCodec.KIND_YIELD);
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

    @SuppressWarnings("unchecked")
    private void expungeStaleAtomicHbLocked() {
        FieldKey ref;
        while ((ref = (FieldKey) atomicHbQueue.poll()) != null) {
            atomicHb.remove(ref);
        }
    }

    @SuppressWarnings("unchecked")
    private void expungeStaleAqsHbLocked() {
        FieldKey ref;
        while ((ref = (FieldKey) aqsHbQueue.poll()) != null) {
            aqsHb.remove(ref);
        }
    }

    private static long[] joinClocks(long[] current, long[] addition) {
        if (addition == null) {
            return current;
        }
        return current == null ? vcClone(addition) : vcMerge(current, addition);
    }

    private void applyHbOperationLocked(
            ThreadState me,
            Map<FieldKey, HbClocks> map,
            ReferenceQueue<Object> queue,
            FieldKey lookup,
            Object putTarget,
            String putFieldId,
            String putDescriptor,
            boolean doRead,
            boolean readIsVolatile,
            boolean doWrite,
            boolean writeIsVolatile,
            boolean writeIsPureStore
    ) {
        applyHbOperationLocked(
                me, map, queue, lookup, putTarget, putFieldId, putDescriptor,
                doRead, readIsVolatile, doWrite, writeIsVolatile, writeIsPureStore, false);
    }

    private void applyHbOperationLocked(
            ThreadState me,
            Map<FieldKey, HbClocks> map,
            ReferenceQueue<Object> queue,
            FieldKey lookup,
            Object putTarget,
            String putFieldId,
            String putDescriptor,
            boolean doRead,
            boolean readIsVolatile,
            boolean doWrite,
            boolean writeIsVolatile,
            boolean writeIsPureStore,
            boolean clearRelease
    ) {
        if (doRead) {
            HbClocks clocks = map.get(lookup);
            if (clocks != null) {
                if (readIsVolatile && clocks.volatileClock != null) {
                    me.hbClock = vcMerge(me.hbClock, clocks.volatileClock);
                }
                if (clocks.releaseClock != null) {
                    me.hbClock = vcMerge(me.hbClock, clocks.releaseClock);
                }
            }
        }
        if (doWrite) {
            HbClocks clocks = map.get(lookup);
            if (clocks == null) {
                clocks = new HbClocks();
                map.put(new FieldKey(putTarget, putFieldId, putDescriptor, queue), clocks);
            }
            if (writeIsVolatile) {
                clocks.volatileClock = joinClocks(clocks.volatileClock, me.hbClock);
                clocks.releaseClock = vcClone(me.hbClock);
            } else if (writeIsPureStore) {
                clocks.releaseClock = vcClone(me.hbClock);
            } else {
                clocks.releaseClock = joinClocks(clocks.releaseClock, me.hbClock);
            }
            me.hbClock = vcBump(me.hbClock, me.id);
        } else if (clearRelease) {
            HbClocks clocks = map.get(lookup);
            if (clocks != null) {
                clocks.releaseClock = null;
            }
        }
    }

    private void recordVolatileHbLocked(
            ThreadState me,
            Object target,
            String owner,
            String name,
            String descriptor,
            boolean isWrite
    ) {
        expungeStaleVolatileHbLocked();
        String fieldId = (owner != null ? owner : "") + "#" + (name != null ? name : "");
        String safeDesc = descriptor != null ? descriptor : "";
        FieldKey lookup = new FieldKey(target, fieldId, safeDesc, null);
        applyHbOperationLocked(
                me, volatileHb, volatileHbQueue, lookup, target, fieldId, safeDesc,
                !isWrite, true, isWrite, true, false);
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
        recordNonVolatileWrite(target, owner, name, "", false, oldVal, newVal, loc);
    }

    public void recordNonVolatileWrite(
            Object target,
            String owner,
            String name,
            String descriptor,
            Object oldVal,
            Object newVal,
            String loc
    ) {
        recordNonVolatileWrite(target, owner, name, descriptor, false, oldVal, newVal, loc);
    }

    public void recordNonVolatileWrite(
            Object target,
            String owner,
            String name,
            String descriptor,
            boolean ownerCanonical,
            Object oldVal,
            Object newVal,
            String loc
    ) {
        if (Thread.currentThread() == FAST_SINGLE_THREAD || !active || target == null
                || !config.staleReads) {
            return;
        }
        String safeDesc = descriptor != null ? descriptor : "";
        String canonicalOwner;
        if (target instanceof Class<?> || target instanceof String || target instanceof LegacyStaticTarget) {
            StaticTargetResolution resolved = resolveStaticTargetAndOwner(
                    target, owner, name, safeDesc, ownerCanonical);
            target = resolved.target;
            canonicalOwner = resolved.canonicalOwner;
        } else {
            canonicalOwner = ownerCanonical ? owner : resolveCanonicalFieldOwner(target, owner, name, safeDesc);
        }
        String safeOwner = canonicalOwner != null ? canonicalOwner : "";
        String safeName = name != null ? name : "";
        recordWeakWrite(target, safeOwner + "#" + safeName, safeDesc, oldVal, newVal, "", false, loc, true, false);
    }

    public void recordWeakWrite(
            Object target,
            String fieldId,
            Object oldVal,
            Object newVal,
            boolean establishHb,
            String loc
    ) {
        recordWeakWrite(target, fieldId, "", oldVal, newVal, "", establishHb, loc, true, !establishHb);
    }

    /** {@code staleHistory == false}: location of unknown identity (A1:BC-11); happens-before only. */
    public void recordWeakWrite(
            Object target,
            String fieldId,
            Object oldVal,
            Object newVal,
            boolean establishHb,
            String loc,
            boolean staleHistory
    ) {
        recordWeakWrite(target, fieldId, "", oldVal, newVal, "", establishHb, loc, staleHistory, !establishHb);
    }

    public void recordWeakWrite(
            Object target,
            String fieldId,
            String descriptor,
            Object oldVal,
            Object newVal,
            boolean establishHb,
            String loc,
            boolean staleHistory
    ) {
        recordWeakWrite(target, fieldId, descriptor, oldVal, newVal, "", establishHb, loc, staleHistory, !establishHb);
    }

    public void recordWeakWrite(
            Object target,
            String fieldId,
            String descriptor,
            Object oldVal,
            Object newVal,
            String methodName,
            boolean establishHb,
            String loc,
            boolean staleHistory,
            boolean recordRace
    ) {
        recordWeakWrite(
                target, fieldId, descriptor, oldVal, newVal, methodName, establishHb, loc,
                staleHistory, recordRace, null);
    }

    public void recordWeakWrite(
            Object target,
            String fieldId,
            String descriptor,
            Object oldVal,
            Object newVal,
            String methodName,
            boolean establishHb,
            String loc,
            boolean staleHistory,
            boolean recordRace,
            ByteOrder valueOrder
    ) {
        if (Thread.currentThread() == FAST_SINGLE_THREAD || !isActive() || target == null
                || !(config.staleReads || config.detectRaces || config.detectCheckThenAct)) {
            return;
        }
        String safeFieldId = fieldId != null ? fieldId : "";
        String safeDesc = descriptor != null ? descriptor : "";
        target = resolveWeakStaticTarget(target, safeFieldId, safeDesc);
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked(false);
            if (me == null || me.clinitDepth > 0) return;
            checkAbortedLocked();
            expungeStaleFieldWritesLocked();
            FieldKey lookup = new FieldKey(target, safeFieldId, safeDesc, null);
            if (recordRace && !establishHb && !isInTurboPrefixLocked() && config.detectRaces && nextThreadId > 1) {
                recordWeakRaceAccessLocked(me, target, safeFieldId, safeDesc, true, loc);
            }
            if (config.staleReads && staleHistory) {
                ArrayDeque<WriteRecord> history = staleFieldWrites.get(lookup);
                if (history == null) {
                    history = new ArrayDeque<>(MAX_WRITE_HISTORY);
                    staleFieldWrites.put(new FieldKey(target, safeFieldId, safeDesc, staleFieldQueue), history);
                }
                while (history.size() >= MAX_WRITE_HISTORY) {
                    history.pollFirst();
                }
                long epoch = vcGet(me.hbClock, me.id);
                if (epoch == 0L) epoch = 1L;
                boolean knownOld = oldVal != UNKNOWN_OLD_VALUE;
                WriteRecord prevRec = history.isEmpty() ? null : history.peekLast();
                boolean hasPrev = knownOld || (prevRec != null && prevRec.hasWrittenValue);
                Object previous = knownOld
                        ? oldVal
                        : ((prevRec != null && prevRec.hasWrittenValue) ? prevRec.writtenValue : null);
                ByteOrder prevOrder = knownOld
                        ? valueOrder
                        : ((prevRec != null && prevRec.hasWrittenValue) ? prevRec.writtenByteOrder : null);
                history.addLast(new WriteRecord(
                        me.id, epoch, previous, newVal, me.hbClock, hasPrev, prevOrder, valueOrder));
            }
            if (establishHb) {
                expungeStaleVolatileHbLocked();
                String safeMethod = methodName != null ? methodName : "";
                boolean writeIsVolatile = !safeMethod.endsWith("Release");
                boolean writeIsPureStore = "setRelease".equals(safeMethod);
                applyHbOperationLocked(
                        me, volatileHb, volatileHbQueue, lookup, target, safeFieldId, safeDesc,
                        false, false, true, writeIsVolatile, writeIsPureStore);
            } else {
                expungeStaleVolatileHbLocked();
                HbClocks clocks = volatileHb.get(lookup);
                if (clocks != null) {
                    clocks.releaseClock = null;
                }
                // Distinguish successive plain writes even without an intervening release.
                me.hbClock = vcBump(me.hbClock, me.id);
            }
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
        return maybeStaleRead(target, owner, name, "", false, actualVal, loc);
    }

    public Object maybeStaleRead(
            Object target,
            String owner,
            String name,
            String descriptor,
            Object actualVal,
            String loc
    ) {
        return maybeStaleRead(target, owner, name, descriptor, false, actualVal, loc);
    }

    public Object maybeStaleRead(
            Object target,
            String owner,
            String name,
            String descriptor,
            boolean ownerCanonical,
            Object actualVal,
            String loc
    ) {
        return maybeStaleRead(target, owner, name, descriptor, ownerCanonical, actualVal, loc, null);
    }

    public Object maybeStaleRead(
            Object target,
            String owner,
            String name,
            String descriptor,
            boolean ownerCanonical,
            Object actualVal,
            String loc,
            Class<?> readerType
    ) {
        if (Thread.currentThread() == FAST_SINGLE_THREAD || !active || target == null
                || !config.staleReads) {
            return actualVal;
        }
        String safeDesc = descriptor != null ? descriptor : "";
        String canonicalOwner;
        if (target instanceof Class<?> || target instanceof String || target instanceof LegacyStaticTarget) {
            StaticTargetResolution resolved = resolveStaticTargetAndOwner(
                    target, owner, name, safeDesc, ownerCanonical);
            target = resolved.target;
            canonicalOwner = resolved.canonicalOwner;
        } else {
            canonicalOwner = ownerCanonical ? owner : resolveCanonicalFieldOwner(target, owner, name, safeDesc);
        }
        String safeOwner = canonicalOwner != null ? canonicalOwner : "";
        String safeName = name != null ? name : "";
        return maybeStaleWeakRead(
                target, safeOwner + "#" + safeName, safeDesc, actualVal, "", false, loc, true, false,
                null, readerType);
    }

    public Object maybeStaleWeakRead(
            Object target,
            String fieldId,
            Object actualVal,
            boolean establishHb,
            String loc
    ) {
        return maybeStaleWeakRead(target, fieldId, "", actualVal, "", establishHb, loc, true, !establishHb);
    }

    /** {@code allowStale == false}: location of unknown identity (A1:BC-11); happens-before only. */
    public Object maybeStaleWeakRead(
            Object target,
            String fieldId,
            Object actualVal,
            boolean establishHb,
            String loc,
            boolean allowStale
    ) {
        return maybeStaleWeakRead(target, fieldId, "", actualVal, "", establishHb, loc, allowStale, !establishHb);
    }

    public Object maybeStaleWeakRead(
            Object target,
            String fieldId,
            String descriptor,
            Object actualVal,
            boolean establishHb,
            String loc,
            boolean allowStale
    ) {
        return maybeStaleWeakRead(target, fieldId, descriptor, actualVal, "", establishHb, loc, allowStale, !establishHb);
    }

    public Object maybeStaleWeakRead(
            Object target,
            String fieldId,
            String descriptor,
            Object actualVal,
            String methodName,
            boolean establishHb,
            String loc,
            boolean allowStale,
            boolean recordRace
    ) {
        return maybeStaleWeakRead(
                target, fieldId, descriptor, actualVal, methodName, establishHb, loc, allowStale, recordRace, null);
    }

    public Object maybeStaleWeakRead(
            Object target,
            String fieldId,
            String descriptor,
            Object actualVal,
            String methodName,
            boolean establishHb,
            String loc,
            boolean allowStale,
            boolean recordRace,
            ByteOrder readerOrder
    ) {
        return maybeStaleWeakRead(
                target, fieldId, descriptor, actualVal, methodName, establishHb, loc, allowStale, recordRace,
                readerOrder, null);
    }

    public Object maybeStaleWeakRead(
            Object target,
            String fieldId,
            String descriptor,
            Object actualVal,
            String methodName,
            boolean establishHb,
            String loc,
            boolean allowStale,
            boolean recordRace,
            ByteOrder readerOrder,
            Class<?> readerType
    ) {
        if (Thread.currentThread() == FAST_SINGLE_THREAD || !isActive() || target == null
                || !(config.staleReads
                        || ((establishHb || recordRace) && config.detectRaces)
                        || (establishHb && config.detectCheckThenAct))) {
            return actualVal;
        }
        String safeFieldId = fieldId != null ? fieldId : "";
        String safeDesc = descriptor != null ? descriptor : "";
        target = resolveWeakStaticTarget(target, safeFieldId, safeDesc);
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked(false);
            if (me == null || me.clinitDepth > 0) return actualVal;
            checkAbortedLocked();
            expungeStaleFieldWritesLocked();
            FieldKey lookup = new FieldKey(target, safeFieldId, safeDesc, null);
            if (establishHb) {
                expungeStaleVolatileHbLocked();
                String safeMethod = methodName != null ? methodName : "";
                if (isPureStoreMethodName(safeMethod) || isOpaqueReadMethodName(safeMethod)) {
                    return actualVal;
                }
                boolean readIsVolatile = !safeMethod.endsWith("Acquire");
                applyHbOperationLocked(
                        me, volatileHb, volatileHbQueue, lookup, target, safeFieldId, safeDesc,
                        true, readIsVolatile, false, false, false);
                return actualVal;
            }
            if (isPureStoreMethodName(methodName)) {
                return actualVal;
            }
            if (recordRace && !isInTurboPrefixLocked() && config.detectRaces && nextThreadId > 1) {
                recordWeakRaceAccessLocked(me, target, safeFieldId, safeDesc, false, loc);
            }
            if (!config.staleReads || !allowStale || isOpaqueReadMethodName(methodName)) return actualVal;
            ArrayDeque<WriteRecord> history = staleFieldWrites.get(lookup);
            if (history == null || history.isEmpty()) {
                return actualVal;
            }
            boolean primitiveLocation = isPrimitiveStaleLocation(safeDesc, target, safeFieldId, readerType);
            WriteRecord first = history.peekFirst();
            Object adaptedFirstPrev = first.hasPreviousValue
                    ? adaptValueForReader(first.previousValue, first.previousByteOrder, safeDesc, readerOrder, readerType)
                    : UNKNOWN_OLD_VALUE;
            boolean initial = first.hasPreviousValue
                    && adaptedFirstPrev != UNKNOWN_OLD_VALUE
                    && !staleValuesEqual(adaptedFirstPrev, actualVal, primitiveLocation);
            for (WriteRecord write : history) {
                if (write.happensBefore(me)) {
                    initial = false;
                    break;
                }
            }
            boolean latestConcurrent = !history.peekLast().happensBefore(me);
            List<WriteRecord> eligible = new ArrayList<>(history.size() + 1);
            if (initial) eligible.add(null); // The value before the first tracked write.
            candidates:
            for (WriteRecord write : history) {
                if (!write.hasWrittenValue || (!latestConcurrent && write.happensBefore(me))) {
                    continue;
                }
                Object adaptedWritten = adaptValueForReader(
                        write.writtenValue, write.writtenByteOrder, safeDesc, readerOrder, readerType);
                if (adaptedWritten == UNKNOWN_OLD_VALUE
                        || staleValuesEqual(adaptedWritten, actualVal, primitiveLocation)) {
                    continue;
                }
                for (WriteRecord later : history) {
                    if (write != later && later.happensBefore(me) && write.happensBefore(later)) {
                        continue candidates;
                    }
                }
                eligible.add(write);
            }
            if (!eligible.isEmpty() && staleReadRng.nextIntBound(100) < 50) {
                WriteRecord chosen = eligible.get(staleReadRng.nextIntBound(eligible.size()));
                Object value = chosen == null
                        ? adaptedFirstPrev
                        : adaptValueForReader(
                                chosen.writtenValue, chosen.writtenByteOrder, safeDesc, readerOrder, readerType);
                if (value == UNKNOWN_OLD_VALUE) {
                    return actualVal;
                }
                String safeLoc = loc != null ? loc : "";
                String res = safeFieldId.replace('/', '.');
                String detail = "stale=" + formatDeterministicValue(value)
                        + " actual=" + formatDeterministicValue(actualVal)
                        + " writer=T" + (chosen == null ? first : chosen).writerTid;
                emitEventLocked(step, me.tid, EventKind.STEP, "chaos.stale_read", safeLoc, res, detail);
                return value;
            }
            return actualVal;
        } finally {
            schedLock.unlock();
        }
    }

    private static Object adaptValueForReader(
            Object value, ByteOrder valueOrder, String descriptor, ByteOrder readerOrder, Class<?> readerType) {
        if (value == UNKNOWN_OLD_VALUE) {
            return UNKNOWN_OLD_VALUE;
        }
        Object nativeAdapted;
        if (readerOrder == null && valueOrder == null) {
            nativeAdapted = value;
        } else if (value == null || readerOrder == null || valueOrder == null) {
            return UNKNOWN_OLD_VALUE;
        } else if (readerOrder.equals(valueOrder)) {
            nativeAdapted = value;
        } else {
            nativeAdapted = swapByteOrder(value, descriptor);
        }
        if (nativeAdapted == UNKNOWN_OLD_VALUE) {
            return UNKNOWN_OLD_VALUE;
        }
        return readerType != null ? coerceVarHandleReadValue(readerType, nativeAdapted) : nativeAdapted;
    }

    /**
     * Converts a candidate value to {@code readerType} per VarHandle {@code asType} widening/boxing/unboxing rules,
     * or returns {@link #UNKNOWN_OLD_VALUE} if the conversion is not valid.
     */
    public static Object coerceVarHandleReadValue(Class<?> readerType, Object candidate) {
        if (candidate == UNKNOWN_OLD_VALUE || readerType == void.class) {
            return UNKNOWN_OLD_VALUE;
        }
        if (readerType == null || readerType == Object.class) {
            return candidate;
        }
        if (!readerType.isPrimitive()) {
            return (candidate == null || readerType.isInstance(candidate)) ? candidate : UNKNOWN_OLD_VALUE;
        }
        if (candidate == null) {
            return UNKNOWN_OLD_VALUE;
        }
        if (readerType == boolean.class) {
            return candidate instanceof Boolean ? candidate : UNKNOWN_OLD_VALUE;
        }
        if (readerType == byte.class) {
            return candidate instanceof Byte ? candidate : UNKNOWN_OLD_VALUE;
        }
        if (readerType == short.class) {
            if (candidate instanceof Short) {
                return candidate;
            }
            if (candidate instanceof Byte) {
                return Short.valueOf(((Byte) candidate).shortValue());
            }
            return UNKNOWN_OLD_VALUE;
        }
        if (readerType == char.class) {
            return candidate instanceof Character ? candidate : UNKNOWN_OLD_VALUE;
        }
        if (readerType == int.class) {
            if (candidate instanceof Integer) {
                return candidate;
            }
            if (candidate instanceof Byte || candidate instanceof Short) {
                return Integer.valueOf(((Number) candidate).intValue());
            }
            if (candidate instanceof Character) {
                return Integer.valueOf((int) ((Character) candidate).charValue());
            }
            return UNKNOWN_OLD_VALUE;
        }
        if (readerType == long.class) {
            if (candidate instanceof Long) {
                return candidate;
            }
            if (candidate instanceof Byte || candidate instanceof Short || candidate instanceof Integer) {
                return Long.valueOf(((Number) candidate).longValue());
            }
            if (candidate instanceof Character) {
                return Long.valueOf((long) ((Character) candidate).charValue());
            }
            return UNKNOWN_OLD_VALUE;
        }
        if (readerType == float.class) {
            if (candidate instanceof Float) {
                return candidate;
            }
            if (candidate instanceof Byte || candidate instanceof Short
                    || candidate instanceof Integer || candidate instanceof Long) {
                return Float.valueOf(((Number) candidate).floatValue());
            }
            if (candidate instanceof Character) {
                return Float.valueOf((float) ((Character) candidate).charValue());
            }
            return UNKNOWN_OLD_VALUE;
        }
        if (readerType == double.class) {
            if (candidate instanceof Double) {
                return candidate;
            }
            if (candidate instanceof Byte || candidate instanceof Short
                    || candidate instanceof Integer || candidate instanceof Long
                    || candidate instanceof Float) {
                return Double.valueOf(((Number) candidate).doubleValue());
            }
            if (candidate instanceof Character) {
                return Double.valueOf((double) ((Character) candidate).charValue());
            }
            return UNKNOWN_OLD_VALUE;
        }
        return UNKNOWN_OLD_VALUE;
    }

    private static Object swapByteOrder(Object value, String descriptor) {
        if ("I".equals(descriptor) && value instanceof Integer) {
            return Integer.valueOf(Integer.reverseBytes(((Integer) value).intValue()));
        }
        if ("J".equals(descriptor) && value instanceof Long) {
            return Long.valueOf(Long.reverseBytes(((Long) value).longValue()));
        }
        if ("S".equals(descriptor) && value instanceof Short) {
            return Short.valueOf(Short.reverseBytes(((Short) value).shortValue()));
        }
        if ("C".equals(descriptor) && value instanceof Character) {
            return Character.valueOf(Character.reverseBytes(((Character) value).charValue()));
        }
        if ("F".equals(descriptor) && value instanceof Float) {
            int bits = Integer.reverseBytes(Float.floatToRawIntBits(((Float) value).floatValue()));
            return Float.valueOf(Float.intBitsToFloat(bits));
        }
        if ("D".equals(descriptor) && value instanceof Double) {
            long bits = Long.reverseBytes(Double.doubleToRawLongBits(((Double) value).doubleValue()));
            return Double.valueOf(Double.longBitsToDouble(bits));
        }
        return UNKNOWN_OLD_VALUE;
    }

    private static boolean isPureStoreMethodName(String methodName) {
        return "set".equals(methodName)
                || "setOpaque".equals(methodName)
                || "setPlain".equals(methodName)
                || "setRelease".equals(methodName)
                || "setVolatile".equals(methodName)
                || "lazySet".equals(methodName);
    }

    private static boolean isOpaqueReadMethodName(String methodName) {
        return "getOpaque".equals(methodName);
    }

    private static boolean isPrimitiveStaleLocation(
            String safeDesc, Object target, String safeFieldId, Class<?> readerType) {
        if (safeDesc != null && !safeDesc.isEmpty()) {
            return "Z".equals(safeDesc) || "B".equals(safeDesc) || "C".equals(safeDesc)
                    || "S".equals(safeDesc) || "I".equals(safeDesc) || "J".equals(safeDesc)
                    || "F".equals(safeDesc) || "D".equals(safeDesc);
        }
        if (target != null && target.getClass().isArray()
                && safeFieldId != null && safeFieldId.startsWith("[")) {
            Class<?> component = target.getClass().getComponentType();
            return component != null && component.isPrimitive();
        }
        if (readerType != null) {
            return readerType.isPrimitive();
        }
        return false;
    }

    private static boolean staleValuesEqual(Object a, Object b, boolean primitive) {
        if (a == b) {
            return true;
        }
        if (!primitive || a == null || b == null) {
            return false;
        }
        if (a instanceof Float && b instanceof Float) {
            return Float.floatToRawIntBits((Float) a) == Float.floatToRawIntBits((Float) b);
        }
        if (a instanceof Double && b instanceof Double) {
            return Double.doubleToRawLongBits((Double) a) == Double.doubleToRawLongBits((Double) b);
        }
        if (a instanceof Integer && b instanceof Integer) {
            return ((Integer) a).intValue() == ((Integer) b).intValue();
        }
        if (a instanceof Long && b instanceof Long) {
            return ((Long) a).longValue() == ((Long) b).longValue();
        }
        if (a instanceof Boolean && b instanceof Boolean) {
            return ((Boolean) a).booleanValue() == ((Boolean) b).booleanValue();
        }
        if (a instanceof Byte && b instanceof Byte) {
            return ((Byte) a).byteValue() == ((Byte) b).byteValue();
        }
        if (a instanceof Short && b instanceof Short) {
            return ((Short) a).shortValue() == ((Short) b).shortValue();
        }
        if (a instanceof Character && b instanceof Character) {
            return ((Character) a).charValue() == ((Character) b).charValue();
        }
        return false;
    }

    private void recordWeakRaceAccessLocked(
            ThreadState me,
            Object target,
            String fieldId,
            String descriptor,
            boolean isWrite,
            String loc
    ) {
        if (target == null || fieldId == null) {
            return;
        }
        if (fieldId.startsWith("[") && fieldId.endsWith("]") && target.getClass().isArray()) {
            try {
                int index = Integer.parseInt(fieldId.substring(1, fieldId.length() - 1));
                if (index >= 0 && index < java.lang.reflect.Array.getLength(target)) {
                    recordFieldAccessLocked(me, target, "array", Integer.toString(index), "", isWrite, loc);
                }
            } catch (NumberFormatException ignored) {
            }
            return;
        }
        int sep = fieldId.lastIndexOf('#');
        if (sep > 0 && !fieldId.startsWith("vh#")) {
            recordFieldAccessLocked(
                    me, target, fieldId.substring(0, sep), fieldId.substring(sep + 1), descriptor, isWrite, loc);
        } else {
            recordFieldAccessLocked(me, target, "varhandle", fieldId, descriptor, isWrite, loc);
        }
    }

    @SuppressWarnings("unchecked")
    private void expungeStaleRaceFieldsLocked() {
        FieldKey ref;
        while ((ref = (FieldKey) raceFieldQueue.poll()) != null) {
            raceFieldAccesses.remove(ref);
        }
    }

    private static void promoteFieldAccessEntryLocked(FieldAccessEntry entry) {
        entry.byThread = new HashMap<>(4);
        if (entry.ftWriteEpoch != 0L) {
            int wTid = epochTid(entry.ftWriteEpoch);
            ThreadFieldAccess tfa = entry.byThread.computeIfAbsent(wTid, k -> new ThreadFieldAccess());
            tfa.writeEpoch = epochClock(entry.ftWriteEpoch);
            tfa.writeLocks = entry.ftWriteLocks != null ? entry.ftWriteLocks : Collections.emptySet();
            tfa.writeLoc = entry.ftWriteLoc != null ? entry.ftWriteLoc : "";
        }
        if (entry.ftReadEpoch != 0L) {
            int rTid = epochTid(entry.ftReadEpoch);
            ThreadFieldAccess tfa = entry.byThread.computeIfAbsent(rTid, k -> new ThreadFieldAccess());
            tfa.readEpoch = epochClock(entry.ftReadEpoch);
            tfa.readLocks = entry.ftReadLocks != null ? entry.ftReadLocks : Collections.emptySet();
            tfa.readLoc = entry.ftReadLoc != null ? entry.ftReadLoc : "";
        }
        entry.concurrentLockset = entry.ftLastLocks == null || entry.ftLastLocks.isEmpty()
                ? new LinkedHashSet<>()
                : new LinkedHashSet<>(entry.ftLastLocks);
        entry.concurrentHasWrite = entry.ftLastWasWrite;
        entry.ftWriteLocks = Collections.emptySet();
        entry.ftReadLocks = Collections.emptySet();
        entry.ftLastLocks = Collections.emptySet();
        entry.promoted = true;
    }

    private void recordFieldAccessLocked(
            ThreadState me,
            Object target,
            String owner,
            String name,
            boolean isWrite,
            String loc
    ) {
        recordFieldAccessLocked(me, target, owner, name, "", isWrite, loc);
    }

    private void recordFieldAccessLocked(
            ThreadState me,
            Object target,
            String owner,
            String name,
            String descriptor,
            boolean isWrite,
            String loc
    ) {
        expungeStaleRaceFieldsLocked();
        String safeOwner = owner != null ? owner : "";
        String safeName = name != null ? name : "";
        String safeDesc = descriptor != null ? descriptor : "";
        String fieldId = safeOwner + "#" + safeName;
        String res = safeOwner.replace('/', '.') + "#" + safeName;
        String baseSiteKey = safeDesc.isEmpty() ? res : (res + ":" + safeDesc);
        String raceSiteKey = baseSiteKey + staticSiteScopeSuffix(target);
        FieldKey lookup = new FieldKey(target, fieldId, safeDesc, null);
        FieldAccessEntry entry = raceFieldAccesses.get(lookup);
        if (entry == null) {
            entry = new FieldAccessEntry();
            raceFieldAccesses.put(new FieldKey(target, fieldId, safeDesc, raceFieldQueue), entry);
        }

        long myEpoch = vcGet(me.hbClock, me.id);
        if (myEpoch == 0L) {
            myEpoch = 1L;
        }
        String safeLoc = loc != null ? loc : "";

        if (!entry.promoted) {
            boolean needPromote = !canPackEpoch(me.id, myEpoch);
            if (!needPromote) {
                int wTid = entry.ftWriteEpoch != 0L ? epochTid(entry.ftWriteEpoch) : -1;
                int rTid = entry.ftReadEpoch != 0L ? epochTid(entry.ftReadEpoch) : -1;
                if ((wTid >= 0 && wTid != me.id) || (rTid >= 0 && rTid != me.id)) {
                    boolean wConc = (wTid >= 0 && wTid != me.id)
                            && epochClock(entry.ftWriteEpoch) > vcGetEffective(me, wTid);
                    boolean rConc = (rTid >= 0 && rTid != me.id)
                            && epochClock(entry.ftReadEpoch) > vcGetEffective(me, rTid);
                    boolean diffLocks = (wTid >= 0 && wTid != me.id && !sameLockset(entry.ftWriteLocks, me.heldResources))
                            || (rTid >= 0 && rTid != me.id && !sameLockset(entry.ftReadLocks, me.heldResources));
                    boolean wouldOverwriteOther = (isWrite && wTid >= 0 && wTid != me.id)
                            || (!isWrite && rTid >= 0 && rTid != me.id);
                    if (wConc || rConc || diffLocks || wouldOverwriteOther) {
                        needPromote = true;
                    }
                }
            }
            if (!needPromote) {
                long packed = packEpoch(me.id, myEpoch);
                if (isWrite) {
                    entry.ftWriteEpoch = packed;
                    entry.ftWriteLocks = reuseOrCopyLockset(entry.ftWriteLocks, me.heldResources);
                    entry.ftWriteLoc = safeLoc;
                    entry.ftLastLocks = entry.ftWriteLocks;
                } else {
                    entry.ftReadEpoch = packed;
                    entry.ftReadLocks = reuseOrCopyLockset(entry.ftReadLocks, me.heldResources);
                    entry.ftReadLoc = safeLoc;
                    entry.ftLastLocks = entry.ftReadLocks;
                }
                entry.ftLastWasWrite = isWrite;
                return;
            }
            promoteFieldAccessEntryLocked(entry);
        }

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
            long knownHb = vcGetEffective(me, otherTid);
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

        if (conflictTid >= 0 && reportedRaceSites.add(raceSiteKey)) {
            String myOp = isWrite ? "WRITE" : "READ";
            String detail = me.tid + " " + myOp + "@" + safeLoc
                    + " vs T" + conflictTid + " " + conflictOp + "@" + conflictLoc;
            emitEventLocked(step, me.tid, EventKind.STEP, "diag.data_race", safeLoc, res, detail);
        }

        ThreadFieldAccess mine = entry.byThread.computeIfAbsent(me.id, k -> new ThreadFieldAccess());
        if (isWrite) {
            mine.writeEpoch = myEpoch;
            mine.writeLocks = locksNow;
            mine.writeLoc = safeLoc;
        } else {
            mine.readEpoch = myEpoch;
            mine.readLocks = locksNow;
            mine.readLoc = safeLoc;
        }
    }

    @SuppressWarnings("unchecked")
    private void expungeStaleCtaMapsLocked() {
        FieldKey fRef;
        while ((fRef = (FieldKey) ctaFieldQueue.poll()) != null) {
            ctaFieldAccesses.remove(fRef);
        }
        MapKey mRef;
        while ((mRef = (MapKey) ctaMapQueue.poll()) != null) {
            ctaMapAccesses.remove(mRef);
        }
    }

    public void onMapAccess(Object map, Object key, boolean isWrite, boolean isAtomicRmw, String loc) {
        if (!active || !config.detectCheckThenAct || map == null) {
            return;
        }
        if (liveThreadCount <= 1 && pendingVirtualTimers.get() == 0 && unjoinedExitedThreads == 0 && nextThreadId <= 1) {
            return;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0) return;
            checkAbortedLocked();
            expungeStaleCtaMapsLocked();
            MapKey lookup = new MapKey(map, key, null);
            CheckThenActEntry entry = ctaMapAccesses.get(lookup);
            if (entry == null) {
                entry = new CheckThenActEntry();
                ctaMapAccesses.put(new MapKey(map, key, ctaMapQueue), entry);
            }
            String label = map.getClass().getSimpleName() + "[" + formatDeterministicValue(key) + "]";
            recordCheckThenActLocked(me, entry, label, isWrite, isAtomicRmw, loc);
        } finally {
            schedLock.unlock();
        }
    }

    public void onAtomicCheckThenAct(Object target, String methodName, boolean isWrite, boolean isAtomicRmw, String loc) {
        onAtomicCheckThenAct(target, null, methodName, isWrite, isAtomicRmw, loc);
    }

    public void onAtomicCheckThenAct(
            Object target, Object locationArg, String methodName, boolean isWrite, boolean isAtomicRmw, String loc) {
        if (!active || !config.detectCheckThenAct || target == null) {
            return;
        }
        if (liveThreadCount <= 1 && pendingVirtualTimers.get() == 0 && unjoinedExitedThreads == 0 && nextThreadId <= 1) {
            return;
        }
        Object keyTarget = target;
        String fieldId = "atomic";
        String desc = "";
        if ((target instanceof AtomicIntegerArray
                || target instanceof AtomicLongArray
                || target instanceof AtomicReferenceArray)
                && locationArg instanceof Integer) {
            fieldId = "atomic[" + ((Integer) locationArg).intValue() + "]";
        } else if (isAtomicFieldUpdater(target)) {
            if (locationArg == null) {
                return;
            }
            RewindHooks.AtomicFieldInfo info = RewindHooks.resolveAtomicFieldUpdater(target);
            keyTarget = locationArg;
            fieldId = info != null ? info.fieldId : "updater";
            desc = info != null ? info.descriptor : "";
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0) return;
            checkAbortedLocked();
            expungeStaleCtaMapsLocked();
            FieldKey lookup = new FieldKey(keyTarget, fieldId, desc, null);
            CheckThenActEntry entry = ctaFieldAccesses.get(lookup);
            if (entry == null) {
                entry = new CheckThenActEntry();
                ctaFieldAccesses.put(new FieldKey(keyTarget, fieldId, desc, ctaFieldQueue), entry);
            }
            String label = isAtomicFieldUpdater(target)
                    ? fieldId.replace('/', '.')
                    : (fieldId.startsWith("atomic[") ? (target.getClass().getName() + fieldId.substring(6)) : target.getClass().getName());
            recordCheckThenActLocked(me, entry, label, isWrite, isAtomicRmw, loc);
        } finally {
            schedLock.unlock();
        }
    }

    private static boolean isAtomicFieldUpdater(Object target) {
        return target instanceof AtomicIntegerFieldUpdater
                || target instanceof AtomicLongFieldUpdater
                || target instanceof AtomicReferenceFieldUpdater;
    }

    private void recordFieldCheckThenActLocked(
            ThreadState me,
            Object target,
            String owner,
            String name,
            String descriptor,
            boolean isWrite,
            String loc
    ) {
        expungeStaleCtaMapsLocked();
        String safeOwner = owner != null ? owner : "";
        String safeName = name != null ? name : "";
        String safeDesc = descriptor != null ? descriptor : "";
        String fieldId = safeOwner + "#" + safeName;
        FieldKey lookup = new FieldKey(target, fieldId, safeDesc, null);
        CheckThenActEntry entry = ctaFieldAccesses.get(lookup);
        if (entry == null) {
            entry = new CheckThenActEntry();
            ctaFieldAccesses.put(new FieldKey(target, fieldId, safeDesc, ctaFieldQueue), entry);
        }
        String label = safeOwner.replace('/', '.') + "#" + safeName;
        String baseSiteKey = safeDesc.isEmpty() ? label : (label + ":" + safeDesc);
        String siteKey = baseSiteKey + staticSiteScopeSuffix(target);
        recordCheckThenActLocked(me, entry, label, siteKey, isWrite, false, loc);
    }

    private void recordCheckThenActLocked(
            ThreadState me,
            CheckThenActEntry entry,
            String label,
            boolean isWrite,
            boolean isAtomicRmw,
            String loc
    ) {
        recordCheckThenActLocked(me, entry, label, label, isWrite, isAtomicRmw, loc);
    }

    private void recordCheckThenActLocked(
            ThreadState me,
            CheckThenActEntry entry,
            String label,
            String siteKey,
            boolean isWrite,
            boolean isAtomicRmw,
            String loc
    ) {
        String safeLoc = loc != null ? loc : "";
        long myEpoch = vcGet(me.hbClock, me.id);
        if (myEpoch == 0L) {
            myEpoch = 1L;
        }
        Set<String> locksNow = me.heldResources.isEmpty()
                ? Collections.emptySet()
                : new LinkedHashSet<>(me.heldResources);

        if (!isWrite) {
            if (!isAtomicRmw) {
                CtaCheckState cs = entry.checks.get(me.id);
                if (cs == null || cs.lockReleaseEpoch != me.lockReleaseEpoch) {
                    cs = new CtaCheckState();
                    cs.loc = safeLoc;
                    cs.locks = locksNow;
                    cs.lockReleaseEpoch = me.lockReleaseEpoch;
                    cs.joinedEpochs = vcClone(me.joinedThreadEpochs);
                    cs.hbAtCheck = vcCloneEffective(me);
                    entry.checks.put(me.id, cs);
                }
            }
            return;
        }

        // Write (act or atomic RMW)
        CtaCheckState myCheck = entry.checks.remove(me.id);
        if (!isAtomicRmw) {
            if (myCheck != null) {
                boolean sameLockContinuously = me.lockReleaseEpoch == myCheck.lockReleaseEpoch
                        && !myCheck.locks.isEmpty()
                        && !locksNow.isEmpty()
                        && !Collections.disjoint(myCheck.locks, locksNow);
                Set<String> commonLocks = Collections.emptySet();
                if (sameLockContinuously) {
                    commonLocks = new LinkedHashSet<>(myCheck.locks);
                    commonLocks.retainAll(locksNow);
                    if (commonLocks.isEmpty()) {
                        sameLockContinuously = false;
                    }
                }

                // Order A: another thread wrote concurrently after myCheck
                for (Map.Entry<Integer, CtaWriteState> e : entry.writes.entrySet()) {
                    int otherTid = e.getKey();
                    if (otherTid == me.id) {
                        continue;
                    }
                    CtaWriteState otherWrite = e.getValue();
                    if (otherWrite.epoch <= vcGet(myCheck.hbAtCheck, otherTid)) {
                        continue;
                    }
                    if (sameLockContinuously && !Collections.disjoint(commonLocks, otherWrite.locks)) {
                        continue;
                    }
                    if (vcGet(me.joinedThreadEpochs, otherTid) > vcGet(myCheck.joinedEpochs, otherTid)) {
                        continue;
                    }
                    if (reportedCheckThenActSites.add(siteKey)) {
                        String detail = "reader=" + me.tid + "@" + myCheck.loc
                                + " writer=T" + otherTid + "@" + otherWrite.loc
                                + " act=" + me.tid + "@" + safeLoc;
                        emitEventLocked(step, me.tid, EventKind.STEP, "diag.check_then_act", safeLoc, label, detail);
                    }
                    break;
                }

                CtaCompletedState comp = new CtaCompletedState();
                comp.checkLoc = myCheck.loc;
                comp.actLoc = safeLoc;
                comp.actEpoch = myEpoch;
                comp.hbAtCheck = myCheck.hbAtCheck;
                comp.continuousLocks = sameLockContinuously ? commonLocks : Collections.emptySet();
                comp.joinedEpochsAtAct = vcClone(me.joinedThreadEpochs);
                entry.completed.put(me.id, comp);
            }
        }

        // Order B: another thread completed check-then-act concurrently with me's write
        for (Map.Entry<Integer, CtaCompletedState> e : entry.completed.entrySet()) {
            int otherTid = e.getKey();
            if (otherTid == me.id) {
                continue;
            }
            CtaCompletedState otherComp = e.getValue();
            if (otherComp.actEpoch <= vcGetEffective(me, otherTid)) {
                continue;
            }
            if (!otherComp.continuousLocks.isEmpty() && !Collections.disjoint(otherComp.continuousLocks, locksNow)) {
                continue;
            }
            if (vcGet(otherComp.joinedEpochsAtAct, me.id) > 0L) {
                continue;
            }
            if (reportedCheckThenActSites.add(siteKey)) {
                String detail = "reader=T" + otherTid + "@" + otherComp.checkLoc
                        + " writer=" + me.tid + "@" + safeLoc
                        + " act=T" + otherTid + "@" + otherComp.actLoc;
                emitEventLocked(step, me.tid, EventKind.STEP, "diag.check_then_act", safeLoc, label, detail);
            }
            break;
        }

        CtaWriteState myWrite = entry.writes.computeIfAbsent(me.id, k -> new CtaWriteState());
        myWrite.epoch = myEpoch;
        myWrite.locks = locksNow;
        myWrite.loc = safeLoc;
    }

    public void onAtomicAccess(String owner, String methodName, String loc) {
        onWeakMemOpAccess("atomic.", owner, methodName, loc);
    }

    public void onWeakMemOpAccess(String kindPrefix, String owner, String methodName, String loc) {
        if (!active || (!aborted
                && !finished
                && liveThreadCount <= 1
                && pendingVirtualTimers.get() == 0
                && !hasExternalIoWaitersFast()
                && !config.staleReads
                && !config.detectCheckThenAct
                && Thread.currentThread() == activeJavaThread)) {
            return;
        }
        String prefix = (kindPrefix != null && !kindPrefix.isEmpty()) ? kindPrefix : "atomic.";
        String safeMethod = methodName != null ? methodName : "";
        boolean isRead = "get".equals(safeMethod)
                || "getVolatile".equals(safeMethod)
                || "getAcquire".equals(safeMethod)
                || "getOpaque".equals(safeMethod)
                || "getPlain".equals(safeMethod)
                || "getReference".equals(safeMethod)
                || "getStamp".equals(safeMethod)
                || "isMarked".equals(safeMethod)
                || "sum".equals(safeMethod)
                || "byteValue".equals(safeMethod)
                || "shortValue".equals(safeMethod)
                || "longValue".equals(safeMethod)
                || "intValue".equals(safeMethod)
                || "doubleValue".equals(safeMethod)
                || "floatValue".equals(safeMethod);
        boolean isWrite = !isRead;
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0) return;
            checkAbortedLocked();
            int opCode;
            String customOp = null;
            if ("atomic.".equals(prefix)) {
                if ("get".equals(safeMethod)) {
                    opCode = OP_ATOMIC_GET;
                } else if ("set".equals(safeMethod)) {
                    opCode = OP_ATOMIC_SET;
                } else if ("compareAndSet".equals(safeMethod)) {
                    opCode = OP_ATOMIC_CAS;
                } else {
                    opCode = isWrite ? OP_ATOMIC_OTHER_WRITE : OP_ATOMIC_OTHER_READ;
                    customOp = prefix + safeMethod;
                }
            } else {
                opCode = OP_CUSTOM;
                customOp = prefix + safeMethod;
            }
            if (liveThreadCount <= 1) return;
            yieldPointLocked(
                    me,
                    isWrite ? EventKind.MEM_WRITE : EventKind.MEM_READ,
                    opCode,
                    customOp,
                    loc,
                    owner,
                    "",
                    ScheduleCodec.KIND_YIELD,
                    false
            );
        } finally {
            schedLock.unlock();
        }
    }

    public boolean shouldInjectWeakCasFailure(Object target, String opPrefix, String methodName, String loc) {
        if (!active || !config.staleReads || target == null) {
            return false;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0 || aborted || finished) {
                return false;
            }
            if (staleReadRng.nextIntBound(100) < 25) {
                String prefix = (opPrefix != null && !opPrefix.isEmpty()) ? opPrefix : "atomic.";
                String res = prefix + (methodName != null ? methodName : "weakCompareAndSet");
                emitEventLocked(step, me.tid, EventKind.STEP, "chaos.spurious_weak_cas",
                        loc != null ? loc : "", res, "");
                return true;
            }
            return false;
        } finally {
            schedLock.unlock();
        }
    }

    public void onAtomicAfter(Object target, String methodName, boolean succeeded) {
        onAtomicAfter(target, null, methodName, succeeded);
    }

    public void onAtomicAfter(Object target, Object locationArg, String methodName, boolean succeeded) {
        // A2:JMM-03: synchronization edges are needed by the race detector as well as by stale-read injection.
        if (!isActive() || !(config.staleReads || config.detectRaces || config.detectCheckThenAct)
                || target == null || methodName == null) {
            return;
        }
        if (target instanceof java.util.concurrent.atomic.LongAdder
                || target instanceof java.util.concurrent.atomic.DoubleAdder
                || target instanceof java.util.concurrent.atomic.LongAccumulator
                || target instanceof java.util.concurrent.atomic.DoubleAccumulator) {
            return;
        }
        // A2:JMM-05/06 & N-JVM-09: explicit access-mode table (java.lang.invoke.VarHandle / j.u.c.atomic docs).
        // `succeeded` is false only for a CAS / compareAndExchange that did not write.
        boolean doRead = false;
        boolean doWrite = false;
        boolean readIsVolatile = false;
        boolean writeIsVolatile = false;
        boolean pureStore = false;
        boolean clearRelease = false;
        if ("getPlain".equals(methodName) || "getOpaque".equals(methodName)) {
            return;
        } else if ("setPlain".equals(methodName) || "setOpaque".equals(methodName)) {
            clearRelease = true;
        } else if ("weakCompareAndSetPlain".equals(methodName) || "weakCompareAndSet".equals(methodName)) {
            if (!succeeded) {
                return;
            }
            clearRelease = true;
        } else if ("get".equals(methodName) || "getVolatile".equals(methodName) || "getAcquire".equals(methodName)
                || "getReference".equals(methodName) || "getStamp".equals(methodName) || "isMarked".equals(methodName)
                || "byteValue".equals(methodName) || "shortValue".equals(methodName)
                || "intValue".equals(methodName) || "longValue".equals(methodName)
                || "floatValue".equals(methodName) || "doubleValue".equals(methodName)) {
            doRead = true;
            readIsVolatile = !"getAcquire".equals(methodName);
        } else if ("set".equals(methodName) || "setVolatile".equals(methodName)
                || "lazySet".equals(methodName) || "setRelease".equals(methodName)) {
            doWrite = true;
            writeIsVolatile = "set".equals(methodName) || "setVolatile".equals(methodName);
            pureStore = !writeIsVolatile;
        } else if (methodName.endsWith("Acquire")) {
            // weakCompareAndSetAcquire, compareAndExchangeAcquire, getAndXAcquire: acquire only.
            doRead = true;
            clearRelease = succeeded && !"getAcquire".equals(methodName);
        } else if (methodName.endsWith("Release")) {
            // weakCompareAndSetRelease, compareAndExchangeRelease, getAndXRelease: release on success only.
            doWrite = succeeded;
        } else if ("compareAndSet".equals(methodName) || "weakCompareAndSetVolatile".equals(methodName)
                || "compareAndExchange".equals(methodName)
                || "attemptStamp".equals(methodName) || "attemptMark".equals(methodName)) {
            // Volatile read of the witness always; volatile write only when it succeeded.
            doRead = true;
            doWrite = succeeded;
            readIsVolatile = true;
            writeIsVolatile = true;
        } else {
            // getAndSet, getAndAdd, incrementAndGet, updateAndGet, accumulateAndGet, getAndBitwise*, ...
            doRead = true;
            doWrite = true;
            readIsVolatile = true;
            writeIsVolatile = true;
        }
        boolean useVolatileMap = false;
        Object keyTarget = target;
        String keyFieldId = "";
        String keyDesc = "";
        if ((target instanceof AtomicIntegerArray
                || target instanceof AtomicLongArray
                || target instanceof AtomicReferenceArray)
                && locationArg instanceof Integer) {
            keyFieldId = "[" + ((Integer) locationArg).intValue() + "]";
        } else if (isAtomicFieldUpdater(target) && locationArg != null) {
            useVolatileMap = true;
            RewindHooks.AtomicFieldInfo info = RewindHooks.resolveAtomicFieldUpdater(target);
            keyTarget = locationArg;
            keyFieldId = info != null ? info.fieldId : "updater";
            keyDesc = info != null ? info.descriptor : "";
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0) return;
            FieldKey lookup = new FieldKey(keyTarget, keyFieldId, keyDesc, null);
            if (useVolatileMap) {
                expungeStaleVolatileHbLocked();
                applyHbOperationLocked(
                        me, volatileHb, volatileHbQueue, lookup, keyTarget, keyFieldId, keyDesc,
                        doRead, readIsVolatile, doWrite, writeIsVolatile, pureStore, clearRelease);
            } else {
                expungeStaleAtomicHbLocked();
                applyHbOperationLocked(
                        me, atomicHb, atomicHbQueue, lookup, keyTarget, keyFieldId, keyDesc,
                        doRead, readIsVolatile, doWrite, writeIsVolatile, pureStore, clearRelease);
            }
        } finally {
            schedLock.unlock();
        }
    }

    private static final Object UNSAFE_STATIC_TARGET = new Object();

    public void onUnsafeAccessBefore(Object target, long offset, String opName, String loc) {
        if (!isActive() || Thread.currentThread() == FAST_SINGLE_THREAD || canFastSkipSingleThreadFieldAccess()) {
            return;
        }
        boolean isRead = opName != null && opName.startsWith("get") && !opName.startsWith("getAnd");
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0) return;
            checkAbortedLocked();
            if (liveThreadCount <= 1) return;
            yieldPointLocked(
                    me,
                    isRead ? EventKind.MEM_READ : EventKind.MEM_WRITE,
                    OP_CUSTOM,
                    "unsafe." + (opName != null ? opName : "op"),
                    loc,
                    (target != null ? target.getClass().getName() : "static") + "@" + offset,
                    "",
                    ScheduleCodec.KIND_YIELD,
                    false
            );
        } finally {
            schedLock.unlock();
        }
    }

    public void onUnsafeAccessAfter(Object target, long offset, String opName, boolean succeeded) {
        if (!isActive() || !(config.staleReads || config.detectRaces || config.detectCheckThenAct) || opName == null) {
            return;
        }
        boolean doRead = false;
        boolean doWrite = false;
        boolean readIsVolatile = false;
        boolean writeIsVolatile = false;
        boolean writeIsPureStore = false;
        boolean clearRelease = false;
        if (opName.startsWith("getAndAdd") || opName.startsWith("getAndSet") || opName.startsWith("getAndBitwise")) {
            doRead = !opName.endsWith("Release");
            doWrite = !opName.endsWith("Acquire");
            readIsVolatile = doRead && !opName.endsWith("Acquire");
            writeIsVolatile = doWrite && !opName.endsWith("Release");
            clearRelease = !doWrite;
        } else if (opName.startsWith("get") && (opName.endsWith("Volatile") || opName.endsWith("Acquire"))) {
            doRead = true;
            readIsVolatile = opName.endsWith("Volatile");
        } else if ((opName.startsWith("put") && (opName.endsWith("Volatile") || opName.endsWith("Release")))
                || opName.startsWith("putOrdered")) {
            doWrite = true;
            writeIsVolatile = opName.endsWith("Volatile") && !opName.startsWith("putOrdered");
            writeIsPureStore = !writeIsVolatile;
        } else if (opName.startsWith("put")) {
            clearRelease = true;
        } else if (opName.startsWith("compareAndSwap") || opName.startsWith("compareAndSet")
                || opName.startsWith("weakCompareAndSet") || opName.startsWith("compareAndExchange")) {
            doRead = !opName.endsWith("Release") && !opName.endsWith("Plain") && !opName.endsWith("Opaque");
            doWrite = succeeded && !opName.endsWith("Acquire") && !opName.endsWith("Plain") && !opName.endsWith("Opaque");
            readIsVolatile = doRead && !opName.endsWith("Acquire");
            writeIsVolatile = doWrite && !opName.endsWith("Release");
            clearRelease = succeeded && !doWrite;
        }
        if (!doRead && !doWrite && !clearRelease) {
            return;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0) return;
            Object keyTarget = target != null ? target : UNSAFE_STATIC_TARGET;
            String fieldId = "unsafe@" + offset;
            expungeStaleVolatileHbLocked();
            FieldKey lookup = new FieldKey(keyTarget, fieldId, null);
            applyHbOperationLocked(
                    me, volatileHb, volatileHbQueue, lookup, keyTarget, fieldId, "",
                    doRead, readIsVolatile, doWrite, writeIsVolatile, writeIsPureStore, clearRelease);
        } finally {
            schedLock.unlock();
        }
    }

    public void onAqsRelease(Object sync) {
        if (!isActive() || !(config.staleReads || config.detectRaces || config.detectCheckThenAct)
                || sync == null) {
            return;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0) return;
            expungeStaleAqsHbLocked();
            FieldKey lookup = new FieldKey(sync, "aqs", "", null);
            applyHbOperationLocked(
                    me, aqsHb, aqsHbQueue, lookup, sync, "aqs", "",
                    false, false, true, false, false, false);
        } finally {
            schedLock.unlock();
        }
    }

    public void onAqsAcquire(Object sync) {
        if (!isActive() || !(config.staleReads || config.detectRaces || config.detectCheckThenAct)
                || sync == null) {
            return;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0) return;
            expungeStaleAqsHbLocked();
            FieldKey lookup = new FieldKey(sync, "aqs", "", null);
            applyHbOperationLocked(
                    me, aqsHb, aqsHbQueue, lookup, sync, "aqs", "",
                    true, false, false, false, false, false);
        } finally {
            schedLock.unlock();
        }
    }

    public void onVarHandleFence(String fenceName, String loc) {
        if (!active || (!aborted
                && !finished
                && liveThreadCount <= 1
                && pendingVirtualTimers.get() == 0
                && !hasExternalIoWaitersFast()
                && !config.staleReads
                && Thread.currentThread() == activeJavaThread)) {
            return;
        }
        String safeFence = (fenceName != null && !fenceName.isEmpty()) ? fenceName : "fullFence";
        boolean isRelease = "releaseFence".equals(safeFence)
                || "storeStoreFence".equals(safeFence)
                || "fullFence".equals(safeFence);
        // A2:JMM-08: a fence only orders the calling thread's own accesses. It transfers no clock between
        // threads and clears no stale-write history; it stays a scheduling point.
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0) {
                return;
            }
            checkAbortedLocked();
            if (liveThreadCount > 1) {
                yieldPointLocked(
                        me,
                        isRelease ? EventKind.MEM_WRITE : EventKind.MEM_READ,
                        OP_CUSTOM,
                        "varhandle." + safeFence,
                        loc,
                        "java/lang/invoke/VarHandle",
                        "",
                        ScheduleCodec.KIND_YIELD,
                        false
                );
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void enterJdkMonitorCallback() {
        if (!active) return;
        schedLock.lock();
        try {
            commitPendingLeaseLocked(activeThreadState);
            ThreadState me = threadMap.get(Thread.currentThread());
            if (me != null) {
                me.jdkMonitorCallbackDepth++;
                me.stepLease = 0;
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void exitJdkMonitorCallback() {
        if (!active) return;
        schedLock.lock();
        try {
            commitPendingLeaseLocked(activeThreadState);
            ThreadState me = threadMap.get(Thread.currentThread());
            if (me != null && me.jdkMonitorCallbackDepth > 0) {
                me.jdkMonitorCallbackDepth--;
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
            me.hbClock = vcMerge(me.hbClock, mon.releaseHb);
        }
        emitEventLocked(step, me.tid, EventKind.SYNC_ACQUIRE, "object.wait.resume", loc, mon.id, "");
    }

    private void acquireVirtualMonitorLocked(
            ThreadState me,
            VirtualMonitor mon,
            boolean trackShadowDepth,
            String loc
    ) {
        if (mon.owner == me) {
            mon.recursion++;
            if (trackShadowDepth) {
                me.shadowLockDepth++;
            }
            return;
        }
        yieldPointLocked(me, EventKind.SYNC_TRY, OP_MONITOR_TRY, null, loc, mon.id, "", ScheduleCodec.KIND_YIELD, false);
        while (mon.owner != null && mon.owner != me) {
            me.status = ThreadStatus.BLOCKED;
            me.waitingForResource = mon.id;
            mon.entryWaiters.add(me);
            yieldPointLocked(me, EventKind.SYNC_BLOCK, OP_MONITOR_BLOCK, null, loc, mon.id, "", ScheduleCodec.KIND_YIELD, false);
            mon.entryWaiters.remove(me);
            me.waitingForResource = null;
        }
        mon.owner = me;
        mon.recursion = 1;
        if (trackShadowDepth) {
            me.shadowLockDepth++;
        }
        me.heldResources.add(mon.id);
        onLockAcquiredForCycleLocked(me, mon.id, true, loc);
        if (mon.releaseHb != null) {
            me.hbClock = vcMerge(me.hbClock, mon.releaseHb);
        }
        emitEventLocked(step, me.tid, EventKind.SYNC_ACQUIRE, "monitor.enter", loc, mon.id, "");
    }

    private void releaseVirtualMonitorLocked(
            ThreadState me,
            VirtualMonitor mon,
            Object obj,
            boolean trackShadowDepth,
            boolean allowFallback,
            String loc
    ) {
        if (trackShadowDepth && me.shadowLockDepth > 0) {
            me.shadowLockDepth--;
        }
        if (mon == null || mon.owner != me) {
            if (aborted) {
                return;
            }
            throw new IllegalMonitorStateException("Current thread is not owner of monitor");
        }
        mon.recursion--;
        boolean released = false;
        if (mon.recursion == 0) {
            mon.owner = null;
            me.heldResources.remove(mon.id);
            me.lockReleaseEpoch++;
            onLockReleasedForCycleLocked(me, mon.id);
            mon.releaseHb = vcClone(me.hbClock);
            me.hbClock = vcBump(me.hbClock, me.id);
            if (!aborted) { // F-RTSOUND-20: unwinding after an abort runs in real time; keep it out of the log
                emitEventLocked(step, me.tid, EventKind.SYNC_RELEASE, "monitor.exit", loc, mon.id, "");
            }
            released = true;
            List<ThreadState> woken = wakeAllMonitorEntryWaitersLocked(mon);
            if (!woken.isEmpty()) {
                recordWakeupTargetsLocked(woken);
                pendingWakeupHandoff = true;
            }
        }
        if (!aborted) {
            yieldPointLocked(me, EventKind.STEP, OP_MONITOR_YIELD, null, loc, mon.id, "", ScheduleCodec.KIND_YIELD, released);
        }
    }

    /**
     * Virtual monitor acquisition. Returns {@code true} when the scheduler modelled the acquisition (managed
     * thread), {@code false} when it did not (inactive, or a thread the scheduler does not manage); in the
     * latter case the caller must take the object's real JVM monitor itself.
     */
    public boolean monitorEnter(Object obj, String loc) {
        if (obj == null) {
            throw new NullPointerException("Cannot enter synchronized block on null");
        }
        if (!active) return false;
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return false;
            checkAbortedLocked();
            VirtualMonitor mon = monitors.computeIfAbsent(obj, k -> new VirtualMonitor("mon:" + (nextMonitorId++)));
            acquireVirtualMonitorLocked(me, mon, false, loc);
            return true;
        } finally {
            schedLock.unlock();
        }
    }

    /**
     * Virtual monitor release. Returns {@code true} when the current thread virtually owned {@code obj} and one
     * level was released. A thread that does not virtually own {@code obj} (it holds the real monitor instead,
     * e.g. entered while the scheduler was inactive or unmanaged) gets {@code false} and no event: the physical
     * MONITOREXIT that follows reports any genuine ownership error. Never throws for non-ownership, so a second
     * call from a self-covering exception handler after a throwing first call is harmless.
     */
    public boolean monitorExit(Object obj, String loc) {
        if (obj == null) {
            throw new NullPointerException("Cannot exit synchronized block on null");
        }
        if (!active) return false;
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return false;
            VirtualMonitor mon = monitors.get(obj);
            if (mon == null || mon.owner != me) {
                return false;
            }
            releaseVirtualMonitorLocked(me, mon, obj, false, true, loc);
            return true;
        } finally {
            schedLock.unlock();
        }
    }

    public boolean shadowCollectionMonitorEnter(Object lockObj, String loc) {
        if (lockObj == null || !active) {
            return false;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0) {
                return false;
            }
            checkAbortedLocked();
            VirtualMonitor mon = monitors.computeIfAbsent(lockObj, k -> new VirtualMonitor("mon:" + (nextMonitorId++)));
            acquireVirtualMonitorLocked(me, mon, true, loc);
            return true;
        } finally {
            schedLock.unlock();
        }
    }

    public void shadowCollectionMonitorExit(Object lockObj, String loc) {
        if (lockObj == null || !active) {
            return;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) {
                return;
            }
            VirtualMonitor mon = monitors.get(lockObj);
            releaseVirtualMonitorLocked(me, mon, lockObj, true, false, loc);
        } finally {
            schedLock.unlock();
        }
    }

    public boolean shadowMonitorEnter(Object target, String loc) {
        if (target == null || !active) {
            return false;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0) {
                return false;
            }
            checkAbortedLocked();
            VirtualMonitor mon = shadowMonitors.computeIfAbsent(
                    target, k -> new VirtualMonitor("smon:" + (nextShadowMonitorId++)));
            acquireVirtualMonitorLocked(me, mon, true, loc);
            return true;
        } finally {
            schedLock.unlock();
        }
    }

    public void shadowMonitorExit(Object target, String loc) {
        if (target == null || !active) {
            return;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) {
                return;
            }
            VirtualMonitor mon = shadowMonitors.get(target);
            releaseVirtualMonitorLocked(me, mon, target, true, false, loc);
        } finally {
            schedLock.unlock();
        }
    }

    public boolean isShadowMonitorHeld(Object target) {
        if (!active || target == null) {
            return false;
        }
        schedLock.lock();
        try {
            VirtualMonitor mon = shadowMonitors.get(target);
            return mon != null && mon.owner != null;
        } finally {
            schedLock.unlock();
        }
    }

    private void beginWaitLocked(ThreadState me, List<ThreadState> queue, boolean interruptible) {
        me.notifiedFromWait = false;
        me.interruptibleWait = interruptible;
        me.waitQueue = queue;
        queue.add(me);
    }

    private void wakeWaiterLocked(ThreadState waiter, boolean notified) {
        waiter.notifiedFromWait = notified;
        waiter.status = ThreadStatus.RUNNABLE;
        waiter.hasTimeout = false;
        waiter.waitingForResource = null;
        waiter.tinyPollCount = 0;
        if (!notified) recordWakeupTargetLocked(waiter);
    }

    private void signalWaitersLocked(List<ThreadState> queue, boolean all, boolean random) {
        for (int i = queue.size() - 1; i >= 0; i--) {
            ThreadState waiter = queue.get(i);
            if (waiter.exited || waiter.status != ThreadStatus.BLOCKED) {
                queue.remove(i);
            } else if (waiter.interruptibleWait && isWaiterInterruptedLocked(waiter)) {
                queue.remove(i);
                wakeWaiterLocked(waiter, false);
            }
        }
        if (queue.isEmpty()) return;
        if (all) {
            for (ThreadState waiter : queue) wakeWaiterLocked(waiter, true);
            recordWakeupTargetsLocked(queue);
            queue.clear();
        } else {
            int index = random && queue.size() > 1 ? schedRng.nextIntBound(queue.size()) : 0;
            ThreadState waiter = queue.remove(index);
            wakeWaiterLocked(waiter, true);
            recordWakeupTargetLocked(waiter);
        }
        pendingWakeupHandoff = true;
    }

    private static boolean isWaiterInterruptedLocked(ThreadState waiter) {
        if (waiter == null || waiter.javaThread == null) {
            return false;
        }
        boolean raw = rawIsInterrupted(waiter.javaThread);
        return raw || (!waiter.exited && waiter.schedulerClearedInterrupt);
    }

    /** Returns {@code false} (without waiting) when the current thread is not managed by the active session. */
    public boolean objectWait(Object obj, long timeoutMs, int nanos, String loc) throws InterruptedException {
        if (obj == null) {
            throw new NullPointerException();
        }
        if (timeoutMs < 0 || nanos < 0 || nanos > 999999) {
            throw new IllegalArgumentException("Invalid wait timeout");
        }
        if (!active) {
            RewindHooks.objectWait(obj, timeoutMs, nanos, "", 0);
            return true;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return false;
            checkAbortedLocked();
            VirtualMonitor mon = monitors.get(obj);
            if (mon == null || mon.owner != me) {
                throw new IllegalMonitorStateException("Current thread is not owner of monitor");
            }
            if (consumeThreadInterruptedLocked(me)) {
                throw new InterruptedException();
            }

            int savedRec = mon.recursion;
            mon.recursion = 0;
            mon.owner = null;
            me.heldResources.remove(mon.id);
            me.lockReleaseEpoch++;
            onLockReleasedForCycleLocked(me, mon.id);
            mon.releaseHb = vcClone(me.hbClock);
            me.hbClock = vcBump(me.hbClock, me.id);
            List<ThreadState> woken = wakeAllMonitorEntryWaitersLocked(mon);
            if (!woken.isEmpty()) {
                recordWakeupTargetsLocked(woken);
            }

            boolean timed = (timeoutMs > 0 || nanos > 0);
            long scaledTimeoutNs = timed ? scaleDurationNsForSite(satAdd(satMul(timeoutMs, 1_000_000L), nanos), loc) : 0L;
            if (config.spuriousWakeups && me.consecutiveSpuriousWakeups < 2
                    && spuriousWakeupRng.nextIntBound(100) < 40) {
                me.consecutiveSpuriousWakeups++;
                if (timed && scaledTimeoutNs > 0L && scaledTimeoutNs != SCALE_NEVER) {
                    me.spuriousWakeupDeadlineNs = Math.max(me.spuriousWakeupDeadlineNs, satAdd(virtualTimeNs, scaledTimeoutNs));
                }
                yieldPointLocked(me, EventKind.STEP, "chaos.spurious_wakeup", loc, mon.id, "", ScheduleCodec.KIND_YIELD);
                reacquireMonitorLocked(mon, me, savedRec, loc);
                return true;
            }
            me.consecutiveSpuriousWakeups = 0;

            if (timed && scaledTimeoutNs == 0L) {
                me.spuriousWakeupDeadlineNs = 0L;
                me.tinyPollCount = 0;
                yieldPointLocked(me, EventKind.STEP, "object.wait.expired", loc, mon.id, "scale=0x", ScheduleCodec.KIND_YIELD);
                reacquireMonitorLocked(mon, me, savedRec, loc);
                return true;
            }

            if (timed && shouldInjectTimeoutChaosLocked(me, mon.id, loc)) {
                me.spuriousWakeupDeadlineNs = 0L;
                reacquireMonitorLocked(mon, me, savedRec, loc);
                return true;
            }

            if (shouldInjectInterruptChaosLocked(me, mon.id, loc)) {
                me.spuriousWakeupDeadlineNs = 0L;
                reacquireMonitorLocked(mon, me, savedRec, loc);
                throw new InterruptedException();
            }

            me.status = ThreadStatus.BLOCKED;
            me.waitingForResource = mon.id + ".wait";
            if (timed) {
                me.hasTimeout = true;
                if (scaledTimeoutNs == SCALE_NEVER) {
                    me.spuriousWakeupDeadlineNs = 0L;
                    me.tinyPollCount = 0;
                    me.wakeTimeNs = Math.max(satAdd(virtualTimeNs, 1L), satAdd(config.timeoutVirtualNs, 1L));
                } else {
                    me.wakeTimeNs = computeTinyPollWakeTimeLocked(me, scaledTimeoutNs, Long.MAX_VALUE);
                    if (me.spuriousWakeupDeadlineNs > me.wakeTimeNs
                            && (me.spuriousWakeupDeadlineNs - me.wakeTimeNs) <= 1_000_000L) {
                        me.wakeTimeNs = me.spuriousWakeupDeadlineNs;
                    }
                    me.spuriousWakeupDeadlineNs = 0L;
                }
            } else {
                me.spuriousWakeupDeadlineNs = 0L;
                me.tinyPollCount = 0;
                me.hasTimeout = false;
            }
            beginWaitLocked(me, mon.condWaiters, true);
            try {
                yieldPointLocked(me, EventKind.SYNC_BLOCK, "object.wait", loc, mon.id, "", ScheduleCodec.KIND_YIELD);
            } finally {
                mon.condWaiters.remove(me);
                me.waitQueue = null;
                me.interruptibleWait = false;
                me.hasTimeout = false;
                me.waitingForResource = null;
            }

            reacquireMonitorLocked(mon, me, savedRec, loc);
            if (!me.notifiedFromWait && consumeThreadInterruptedLocked(me)) {
                throw new InterruptedException();
            }
            return true;
        } finally {
            schedLock.unlock();
        }
    }

    /** Returns {@code false} (without notifying) when the current thread is not managed by the active session. */
    public boolean objectNotify(Object obj, boolean all, String loc) {
        if (obj == null) {
            throw new NullPointerException();
        }
        if (!active) {
            if (all) RewindHooks.objectNotifyAll(obj, "", 0); else RewindHooks.objectNotify(obj, "", 0);
            return true;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return false;
            checkAbortedLocked();
            VirtualMonitor mon = monitors.get(obj);
            if (mon == null || mon.owner != me) {
                throw new IllegalMonitorStateException("Current thread is not owner of monitor");
            }
            signalWaitersLocked(mon.condWaiters, all, true);
            yieldPointLocked(me, EventKind.STEP, all ? "object.notifyAll" : "object.notify", loc, mon.id, "", ScheduleCodec.KIND_YIELD);
            return true;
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
        if (lock.owner == null && lock.isRealLockHeldByOther()) {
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
        RewindReentrantLock rl = lockObj instanceof RewindReentrantLock ? (RewindReentrantLock) lockObj : null;
        boolean isInternal = rl != null && rl.isInternal();
        boolean transferHb = rl == null || rl.transfersHb();
        return locks.computeIfAbsent(lockObj, k -> new VirtualLock("lock:" + (nextLockId++), fair, isInternal, transferHb, rl));
    }

    private void onLockAcquiredForCycleLocked(ThreadState me, String lockId, boolean blocking, String loc) {
        if (!config.detectLockCycles || lockId == null) {
            return;
        }
        if (!me.heldLockStack.contains(lockId)) {
            me.heldLockStack.add(lockId);
        }
        if (isInTurboPrefixLocked()) {
            return;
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
        if (lock.transferHb && lock.releaseHb != null) {
            me.hbClock = vcMerge(me.hbClock, lock.releaseHb);
        }
    }

    private boolean tryGrantLockIfRealFreeLocked(
            VirtualLock lock,
            ThreadState me,
            int holdCount,
            boolean blockingForCycle,
            String loc
    ) {
        if (lock.owner == null) {
            if (lock.isRealLockHeldByOther()) {
                return false;
            }
            grantLockOwnershipLocked(lock, me, holdCount, blockingForCycle, loc);
            if (lock.isRealLockHeldByOther()) {
                lock.owner = null;
                lock.holdCount = 0;
                me.heldResources.remove(lock.id);
                if (!lock.internal) {
                    onLockReleasedForCycleLocked(me, lock.id);
                }
                return false;
            }
            return true;
        }
        if (lock.owner == me) {
            lock.holdCount += holdCount;
            return true;
        }
        return false;
    }

    private void reacquireLockAfterAwaitLocked(
            VirtualLock lock,
            ThreadState me,
            int savedHold,
            String loc
    ) {
        if (canAcquireLockLocked(lock, me) && tryGrantLockIfRealFreeLocked(lock, me, savedHold, true, loc)) {
            return;
        }
        boolean acquired = false;
        lock.waiters.add(me);
        try {
            while (!canAcquireLockLocked(lock, me)
                    || !tryGrantLockIfRealFreeLocked(lock, me, savedHold, true, loc)) {
                me.status = ThreadStatus.BLOCKED;
                me.waitingForResource = lock.id;
                yieldPointLocked(me, EventKind.SYNC_BLOCK, "cond.reacquire", loc, lock.id, "", ScheduleCodec.KIND_YIELD);
                me.waitingForResource = null;
            }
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
        if (canAcquireLockLocked(lock, me) && tryGrantLockIfRealFreeLocked(lock, me, 1, blockingForCycle, loc)) {
            emitEventLocked(step, me.tid, EventKind.SYNC_ACQUIRE, acquireOp, loc, lock.id,
                    "lock.trylock".equals(acquireOp) ? "acquired=true" : "");
            return true;
        }
        long scaledTimeoutNs = timeoutNs > 0L ? scaleDurationNsForSite(timeoutNs, loc) : timeoutNs;
        if (timeoutNs > 0L && scaledTimeoutNs == 0L) {
            me.tinyPollCount = 0;
            yieldPointLocked(me, EventKind.STEP, "lock.try.expired", loc, lock.id, "scale=0x", ScheduleCodec.KIND_YIELD);
            return false;
        }
        if (!lock.internal && timeoutNs > 0L && shouldInjectTimeoutChaosLocked(me, lock.id, loc)) {
            return false;
        }
        long deadline = (timeoutNs > 0L && scaledTimeoutNs != SCALE_NEVER)
                ? satAdd(virtualTimeNs, scaledTimeoutNs)
                : Long.MAX_VALUE;
        long outerDeadline = (timeoutNs > 0L && scaledTimeoutNs > 0L && scaledTimeoutNs <= 100_000L)
                ? Long.MAX_VALUE
                : deadline;
        boolean acquired = false;
        lock.waiters.add(me);
        try {
            while (!canAcquireLockLocked(lock, me)
                    || !tryGrantLockIfRealFreeLocked(lock, me, 1, blockingForCycle, loc)) {
                if (interruptible && consumeThreadInterruptedLocked(me)) {
                    throw new InterruptedException();
                }
                if (timeoutNs > 0L && scaledTimeoutNs != SCALE_NEVER && virtualTimeNs >= deadline) {
                    return false;
                }
                me.status = ThreadStatus.BLOCKED;
                me.waitingForResource = lock.id;
                me.interruptibleWait = interruptible;
                if (timeoutNs > 0L) {
                    me.hasTimeout = true;
                    if (scaledTimeoutNs == SCALE_NEVER) {
                        me.tinyPollCount = 0;
                        me.wakeTimeNs = Math.max(satAdd(virtualTimeNs, 1L), satAdd(config.timeoutVirtualNs, 1L));
                    } else {
                        long rem = Math.max(1L, deadline - virtualTimeNs);
                        me.wakeTimeNs = computeTinyPollWakeTimeLocked(me, rem, outerDeadline);
                    }
                } else {
                    me.tinyPollCount = 0;
                }
                try {
                    yieldPointLocked(me, EventKind.SYNC_BLOCK, "lock.block", loc, lock.id, "", ScheduleCodec.KIND_YIELD);
                } finally {
                    me.interruptibleWait = false;
                    me.hasTimeout = false;
                    me.waitingForResource = null;
                }
                if (interruptible && consumeThreadInterruptedLocked(me)) {
                    throw new InterruptedException();
                }
            }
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
                if (tryGrantLockIfRealFreeLocked(lock, me, 1, false, loc)) {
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
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) {
                if (Thread.interrupted()) {
                    throw new InterruptedException();
                }
                return;
            }
            checkAbortedLocked();
            if (consumeThreadInterruptedLocked(me)) {
                throw new InterruptedException();
            }
            VirtualLock lock = getOrCreateVirtualLockLocked(lockObj, fair);
            if (lock.owner == me) {
                lock.holdCount++;
                return;
            }
            yieldPointLocked(me, EventKind.SYNC_TRY, "lock.try", loc, lock.id, "", ScheduleCodec.KIND_YIELD);
            if (consumeThreadInterruptedLocked(me)) {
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
                if (tryGrantLockIfRealFreeLocked(lock, me, 1, false, loc)) {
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
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) {
                if (Thread.interrupted()) {
                    throw new InterruptedException();
                }
                return false;
            }
            checkAbortedLocked();
            if (consumeThreadInterruptedLocked(me)) {
                throw new InterruptedException();
            }
            VirtualLock lock = getOrCreateVirtualLockLocked(lockObj, fair);
            if (lock.owner == me) {
                lock.holdCount++;
                return true;
            }
            yieldPointLocked(me, EventKind.SYNC_TRY, "lock.try", loc, lock.id, "", ScheduleCodec.KIND_YIELD);
            if (consumeThreadInterruptedLocked(me)) {
                throw new InterruptedException();
            }
            if (!lock.internal && shouldInjectInterruptChaosLocked(me, lock.id, loc)) {
                throw new InterruptedException();
            }
            if (timeoutNs <= 0L) {
                if (canAcquireLockLocked(lock, me) && tryGrantLockIfRealFreeLocked(lock, me, 1, false, loc)) {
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
                me.lockReleaseEpoch++;
                if (!lock.internal) {
                    onLockReleasedForCycleLocked(me, lock.id);
                }
                if (lock.transferHb) lock.releaseHb = vcClone(me.hbClock);
                me.hbClock = vcBump(me.hbClock, me.id);
                if (!aborted) { // F-RTSOUND-20: as in releaseVirtualMonitorLocked
                    emitEventLocked(step, me.tid, EventKind.SYNC_RELEASE, "lock.unlock", loc, lock.id, "");
                }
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

    public void onRealReentrantLockReleased(Object lockObj, boolean fromManagedUnlock, String loc) {
        if (!active || lockObj == null) {
            return;
        }
        schedLock.lock();
        try {
            if (aborted || finished) {
                return;
            }
            boolean fair = lockObj instanceof RewindReentrantLock && ((RewindReentrantLock) lockObj).isFair();
            VirtualLock lock = fromManagedUnlock
                    ? getOrCreateVirtualLockLocked(lockObj, fair)
                    : locks.get(lockObj);
            if (lock == null) {
                return;
            }
            if (fromManagedUnlock) {
                ThreadState me = threadMap.get(Thread.currentThread());
                if (me != null && !me.exited) {
                    if (lock.owner == null && lock.transferHb) {
                        lock.releaseHb = vcClone(me.hbClock);
                    }
                    me.hbClock = vcBump(me.hbClock, me.id);
                    if (!aborted) {
                        emitEventLocked(step, me.tid, EventKind.SYNC_RELEASE, "lock.unlock", loc, lock.id, "");
                    }
                }
            }
            if (lock.owner == null && !lock.isRealLockHeldByOther()) {
                List<ThreadState> woken = wakeLockWaitersLocked(lock);
                if (!woken.isEmpty()) {
                    recordWakeupTargetsLocked(woken);
                    if (fromManagedUnlock) {
                        pendingWakeupHandoff = true;
                    }
                }
                externalIoCond.signalAll();
                if (fromManagedUnlock && !aborted && liveThreadCount > 1) {
                    ThreadState me = threadMap.get(Thread.currentThread());
                    if (me != null && activeThreadState == me && !me.exited) {
                        yieldPointLocked(me, EventKind.STEP, "lock.yield", loc, lock.id, "", ScheduleCodec.KIND_YIELD, true);
                    }
                }
            }
        } finally {
            schedLock.unlock();
        }
    }

    private boolean hasBlockedRealLockContentionLocked() {
        boolean anyContended = false;
        for (VirtualLock lock : locks.values()) {
            if (lock.owner == null && !lock.waiters.isEmpty()) {
                boolean hasBlockedWaiter = false;
                for (ThreadState w : lock.waiters) {
                    if (!w.exited && w.status == ThreadStatus.BLOCKED) {
                        hasBlockedWaiter = true;
                        break;
                    }
                }
                if (!hasBlockedWaiter) {
                    continue;
                }
                if (!lock.isRealLockHeldByOther()) {
                    List<ThreadState> woken = wakeLockWaitersLocked(lock);
                    if (!woken.isEmpty()) {
                        recordWakeupTargetsLocked(woken);
                    }
                } else {
                    anyContended = true;
                }
            }
        }
        return anyContended;
    }

    private boolean awaitRealLockContentionLocked(boolean hasTimedWaiters) {
        if (!hasBlockedRealLockContentionLocked()) {
            return !collectRunnableLocked().isEmpty();
        }
        long waitStartNs = System.nanoTime();
        long maxWaitMs = config.unmanagedBlockMs > 0L ? config.unmanagedBlockMs : 10_000L;
        long maxWaitNs = maxWaitMs * 1_000_000L;
        if (hasTimedWaiters) {
            long minWake = findCoalescedWakeTimeLocked();
            long remVirtualNs = Math.max(1L, minWake - virtualTimeNs);
            maxWaitNs = Math.min(maxWaitNs, remVirtualNs);
        }
        while (hasBlockedRealLockContentionLocked()
                && collectRunnableLocked().isEmpty()
                && !aborted
                && !finished) {
            try {
                awaitSchedulerCondition(externalIoCond, 1L, TimeUnit.MILLISECONDS);
            } catch (InterruptedException ignored) {
                if (aborted || finished) {
                    break;
                }
            }
            lastStepWallNs = System.nanoTime();
            if ((System.nanoTime() - waitStartNs) >= maxWaitNs) {
                break;
            }
        }
        checkAbortedLocked();
        return !collectRunnableLocked().isEmpty();
    }

    private boolean hasLiveIgnoredThreadLocked() {
        if (ignoredThreads.isEmpty()) {
            return false;
        }
        for (Thread t : ignoredThreads.keySet()) {
            if (t != null && t.isAlive()) {
                return true;
            }
        }
        return false;
    }

    private boolean hasBlockedUntimedParkWaiterLocked() {
        for (ThreadState ts : threadsById.values()) {
            if (!ts.exited && ts.status == ThreadStatus.BLOCKED && !ts.hasTimeout
                    && ("park:" + ts.tid).equals(ts.waitingForResource)) {
                return true;
            }
        }
        return false;
    }

    private boolean awaitLiveIgnoredParkWaitersLocked(boolean hasTimedWaiters) {
        if (!hasLiveIgnoredThreadLocked() || !hasBlockedUntimedParkWaiterLocked()) {
            return false;
        }
        long waitStartNs = System.nanoTime();
        long maxWaitMs = config.unmanagedBlockMs > 0L ? config.unmanagedBlockMs : 10_000L;
        long maxWaitNs = maxWaitMs * 1_000_000L;
        if (hasTimedWaiters) {
            long minWake = findCoalescedWakeTimeLocked();
            long remVirtualNs = Math.max(1L, minWake - virtualTimeNs);
            maxWaitNs = Math.min(maxWaitNs, remVirtualNs);
        }
        while (hasLiveIgnoredThreadLocked()
                && hasBlockedUntimedParkWaiterLocked()
                && collectRunnableLocked().isEmpty()
                && !aborted
                && !finished) {
            try {
                awaitSchedulerCondition(externalIoCond, 1L, TimeUnit.MILLISECONDS);
            } catch (InterruptedException ignored) {
                if (aborted || finished) {
                    break;
                }
            }
            lastStepWallNs = System.nanoTime();
            if ((System.nanoTime() - waitStartNs) >= maxWaitNs) {
                break;
            }
        }
        checkAbortedLocked();
        return !collectRunnableLocked().isEmpty();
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

    // F-RTSOUND-03 (A2:WARM-06): a lock acquired virtually stays virtual until released. These answer from this
    // session's virtual lock table in any phase (live, aborted, finished); they never schedule and never emit
    // events, because threads unwinding after an abort run concurrently and must not perturb the event log.

    // F-RTSOUND-19: threads that entered endSession of an aborted session. Once the session is finished, virtual
    // holds left by them or by exited threads are abandoned (nothing can release or replay them) and dropped.
    private final ConcurrentWeakIdentitySet<Thread> detachedHoldEnders = new ConcurrentWeakIdentitySet<>();
    private volatile boolean abortedBeforeEnd = false;
    private final ConcurrentWeakIdentitySet<Object> detachedWaitWarned = new ConcurrentWeakIdentitySet<>();

    /** First thing in {@link #endSession}: remembers the threads that end an aborted session. */
    private void noteDetachedLockEnder() {
        if (aborted && !finished) {
            abortedBeforeEnd = true;
        }
        if (abortedBeforeEnd) {
            detachedHoldEnders.add(Thread.currentThread());
        }
    }

    /** Whether waits on this session's leftover virtual holds are bounded (rewind.teardownJoinMs): it aborted. */
    public boolean isDetachedWaitBounded() {
        return abortedBeforeEnd || (aborted && !finished);
    }

    /** True only the first time a bounded wait on {@code lockObj} expires in this session (one warning per lock). */
    public boolean markDetachedWaitExpired(Object lockObj) {
        return detachedWaitWarned.add(lockObj);
    }

    private boolean isAbandonedDetachedHolder(Thread t) {
        return t == null || !t.isAlive() || detachedHoldEnders.contains(t);
    }

    /** The virtual lock for a detached call, minus holds abandoned once the session finished. Holds schedLock. */
    private VirtualLock detachedLockLocked(Object lockObj) {
        VirtualLock lock = locks.get(lockObj);
        if (lock != null && finished) {
            if (lock.owner != null && (lock.owner.exited || isAbandonedDetachedHolder(lock.owner.javaThread))) {
                lock.owner.heldResources.remove(lock.id);
                lock.owner = null;
                lock.holdCount = 0;
            }
            if (lock.unwindHolds != null) {
                lock.unwindHolds.keySet().removeIf(this::isAbandonedDetachedHolder);
            }
        }
        return lock;
    }

    /** Whether this finished session holds {@code lockObj} virtually no more, so the lock may forget it. */
    public boolean isDetachedLockFreeAfterFinish(Object lockObj) {
        if (!finished) {
            return false;
        }
        schedLock.lock();
        try {
            VirtualLock lock = detachedLockLocked(lockObj);
            return lock == null || (lock.owner == null && (lock.unwindHolds == null || lock.unwindHolds.isEmpty()));
        } finally {
            schedLock.unlock();
        }
    }

    /** Virtual holds of {@code lockObj} the current thread still has in this session (0 if none). */
    public int detachedLockHoldCount(Object lockObj) {
        schedLock.lock();
        try {
            VirtualLock lock = detachedLockLocked(lockObj);
            if (lock == null) {
                return 0;
            }
            Thread me = Thread.currentThread();
            int n = (lock.owner != null && lock.owner.javaThread == me) ? lock.holdCount : 0;
            if (lock.unwindHolds != null) {
                Integer extra = lock.unwindHolds.get(me);
                if (extra != null) {
                    n += extra;
                }
            }
            return n;
        } finally {
            schedLock.unlock();
        }
    }

    /** Whether a live thread other than the caller still holds {@code lockObj} virtually in this session. */
    public boolean isDetachedLockHeldByOther(Object lockObj) {
        return detachedLockHolderOther(lockObj) != null;
    }

    /** A live thread other than the caller that still holds {@code lockObj} virtually in this session, or null. */
    public Thread detachedLockHolderOther(Object lockObj) {
        schedLock.lock();
        try {
            VirtualLock lock = detachedLockLocked(lockObj);
            if (lock == null) {
                return null;
            }
            Thread me = Thread.currentThread();
            if (lock.owner != null && lock.owner.javaThread != me && lock.owner.javaThread.isAlive()) {
                return lock.owner.javaThread;
            }
            if (lock.unwindHolds != null) {
                for (Thread t : lock.unwindHolds.keySet()) {
                    if (t != me && t.isAlive()) {
                        return t;
                    }
                }
            }
            return null;
        } finally {
            schedLock.unlock();
        }
    }

    /** Re-enters a virtual hold the current thread already has, without scheduling. */
    public boolean reenterDetachedLockHold(Object lockObj) {
        schedLock.lock();
        try {
            VirtualLock lock = detachedLockLocked(lockObj);
            if (lock == null) {
                return false;
            }
            Thread me = Thread.currentThread();
            if (lock.owner != null && lock.owner.javaThread == me) {
                lock.holdCount++;
                return true;
            }
            if (lock.unwindHolds != null && lock.unwindHolds.containsKey(me)) {
                lock.unwindHolds.put(me, lock.unwindHolds.get(me) + 1);
                return true;
            }
            return false;
        } finally {
            schedLock.unlock();
        }
    }

    /** Releases one virtual hold of the current thread without scheduling; false if it holds none. */
    public boolean releaseDetachedLockHold(Object lockObj) {
        schedLock.lock();
        try {
            VirtualLock lock = detachedLockLocked(lockObj);
            if (lock == null) {
                return false;
            }
            Thread me = Thread.currentThread();
            if (lock.unwindHolds != null) {
                Integer n = lock.unwindHolds.get(me);
                if (n != null) {
                    if (n <= 1) {
                        lock.unwindHolds.remove(me);
                    } else {
                        lock.unwindHolds.put(me, n - 1);
                    }
                    return true;
                }
            }
            if (lock.owner != null && lock.owner.javaThread == me) {
                if (--lock.holdCount <= 0) {
                    lock.holdCount = 0;
                    lock.owner.heldResources.remove(lock.id);
                    lock.owner = null;
                }
                return true;
            }
            return false;
        } finally {
            schedLock.unlock();
        }
    }

    /**
     * A managed thread of an aborted (not yet finished) session unwinds with {@link RewindAbortError}, like every
     * other hook, instead of falling back to real JDK synchronization.
     */
    public boolean isAbortedOrFinished() {
        return aborted || finished;
    }

    public void checkAbortedForManagedThread() {
        if (!aborted || finished) {
            return;
        }
        schedLock.lock();
        try {
            if (!finished && threadMap.containsKey(Thread.currentThread())) {
                checkAbortedLocked();
            }
        } finally {
            schedLock.unlock();
        }
    }

    /** An abort cut a Condition.await short: the waiter still leaves await holding the lock (JDK contract). */
    private void keepAwaitHoldOnAbortLocked(VirtualLock lock, ThreadState me, int savedHold) {
        if (lock.owner == me || savedHold <= 0) {
            return;
        }
        if (lock.owner == null) {
            lock.owner = me;
            lock.holdCount = savedHold;
            me.heldResources.add(lock.id);
            return;
        }
        if (lock.unwindHolds == null) {
            lock.unwindHolds = new java.util.IdentityHashMap<>();
        }
        Integer prev = lock.unwindHolds.get(me.javaThread);
        lock.unwindHolds.put(me.javaThread, prev == null ? savedHold : prev + savedHold);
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
            ThreadState ts = getThreadStateLocked(thread);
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

    public boolean adoptRealLockHold(Object lockObj, boolean fair, int holdCount, String loc) {
        if (!active || lockObj == null || holdCount <= 0) {
            return false;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.exited) {
                return false;
            }
            checkAbortedLocked();
            VirtualLock lock = getOrCreateVirtualLockLocked(lockObj, fair);
            if (lock.owner != null && lock.owner != me) {
                return false;
            }
            if (lock.owner == me) {
                lock.holdCount += holdCount;
            } else {
                lock.owner = me;
                lock.holdCount = holdCount;
                me.heldResources.add(lock.id);
                if (!lock.internal) {
                    onLockAcquiredForCycleLocked(me, lock.id, false, loc);
                }
            }
            return true;
        } finally {
            schedLock.unlock();
        }
    }

    public boolean hasVirtualConditionWaitersIfHeld(Object condObj) {
        schedLock.lock();
        try {
            VirtualCondition vc = conditions.get(condObj);
            return vc != null && !vc.waiters.isEmpty();
        } finally {
            schedLock.unlock();
        }
    }

    public int getVirtualConditionWaitQueueLengthIfHeld(Object condObj) {
        schedLock.lock();
        try {
            VirtualCondition vc = conditions.get(condObj);
            return vc != null ? vc.waiters.size() : 0;
        } finally {
            schedLock.unlock();
        }
    }

    public java.util.Collection<Thread> getVirtualConditionWaitingThreadsIfHeld(Object condObj) {
        schedLock.lock();
        try {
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

    public void signalVirtualConditionIfWaiters(Object condObj, boolean all, String loc) {
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return;
            checkAbortedLocked();
            VirtualCondition vc = conditions.get(condObj);
            if (vc != null && !vc.waiters.isEmpty()) {
                signalWaitersLocked(vc.waiters, all, false);
                yieldPointLocked(me, EventKind.STEP, all ? "cond.signalAll" : "cond.signal", loc, vc.id, "", ScheduleCodec.KIND_YIELD);
            }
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

    public boolean conditionAwait(Object condObj, long timeoutNs, String loc) throws InterruptedException {
        return conditionAwait(condObj, timeoutNs >= 0L, timeoutNs, true, loc);
    }

    public boolean conditionAwait(Object condObj, boolean timed, long timeoutNs, String loc) throws InterruptedException {
        return conditionAwait(condObj, timed, timeoutNs, true, loc);
    }

    public boolean conditionAwait(
            Object condObj,
            boolean timed,
            long timeoutNs,
            boolean interruptible,
            String loc
    ) throws InterruptedException {
        VirtualLock awaitLock = null;
        ThreadState awaitMe = null;
        int awaitSavedHold = 0;
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return false;
            checkAbortedLocked();
            VirtualCondition vc = conditions.get(condObj);
            if (vc == null || vc.lock.owner != me) {
                throw new IllegalMonitorStateException("Current thread does not hold lock for Condition.await");
            }
            if (interruptible && consumeThreadInterruptedLocked(me)) {
                throw new InterruptedException();
            }
            VirtualLock lock = vc.lock;
            int savedHold = lock.holdCount;
            awaitLock = lock;
            awaitMe = me;
            awaitSavedHold = savedHold;
            lock.holdCount = 0;
            lock.owner = null;
            me.heldResources.remove(lock.id);
            me.lockReleaseEpoch++;
            if (!lock.internal) {
                onLockReleasedForCycleLocked(me, lock.id);
            }
            if (lock.transferHb) lock.releaseHb = vcClone(me.hbClock);
            me.hbClock = vcBump(me.hbClock, me.id);
            List<ThreadState> wokenOnAwait = wakeLockWaitersLocked(lock);
            if (!wokenOnAwait.isEmpty()) {
                recordWakeupTargetsLocked(wokenOnAwait);
                pendingWakeupHandoff = true;
            }

            if (timed && timeoutNs <= 0L) {
                me.spuriousWakeupDeadlineNs = 0L;
                me.tinyPollCount = 0;
                yieldPointLocked(me, EventKind.STEP, "cond.await.expired", loc, vc.id, "", ScheduleCodec.KIND_YIELD, true);
                reacquireLockAfterAwaitLocked(lock, me, savedHold, loc);
                return false;
            }

            long scaledTimeoutNs = (timed && timeoutNs > 0L) ? scaleDurationNsForSite(timeoutNs, loc) : timeoutNs;
            if (interruptible && !lock.internal && config.spuriousWakeups && me.consecutiveSpuriousWakeups < 2
                    && spuriousWakeupRng.nextIntBound(100) < 40) {
                me.consecutiveSpuriousWakeups++;
                if (timed && scaledTimeoutNs > 0L && scaledTimeoutNs != SCALE_NEVER) {
                    me.spuriousWakeupDeadlineNs = Math.max(me.spuriousWakeupDeadlineNs, satAdd(virtualTimeNs, scaledTimeoutNs));
                }
                yieldPointLocked(me, EventKind.STEP, "chaos.spurious_wakeup", loc, vc.id, "", ScheduleCodec.KIND_YIELD);
                reacquireLockAfterAwaitLocked(lock, me, savedHold, loc);
                return true;
            }
            me.consecutiveSpuriousWakeups = 0;

            if (timed && timeoutNs > 0L && scaledTimeoutNs == 0L) {
                me.spuriousWakeupDeadlineNs = 0L;
                me.tinyPollCount = 0;
                yieldPointLocked(me, EventKind.STEP, "cond.await.expired", loc, vc.id, "scale=0x", ScheduleCodec.KIND_YIELD);
                reacquireLockAfterAwaitLocked(lock, me, savedHold, loc);
                return false;
            }

            if (!lock.internal && timed && timeoutNs > 0L
                    && shouldInjectTimeoutChaosLocked(me, vc.id, loc)) {
                me.spuriousWakeupDeadlineNs = 0L;
                reacquireLockAfterAwaitLocked(lock, me, savedHold, loc);
                return false;
            }

            if (!lock.internal && interruptible && shouldInjectInterruptChaosLocked(me, vc.id, loc)) {
                me.spuriousWakeupDeadlineNs = 0L;
                reacquireLockAfterAwaitLocked(lock, me, savedHold, loc);
                throw new InterruptedException();
            }

            long deadline = (timed && scaledTimeoutNs != SCALE_NEVER)
                    ? satAdd(virtualTimeNs, scaledTimeoutNs)
                    : Long.MAX_VALUE;
            me.status = ThreadStatus.BLOCKED;
            me.waitingForResource = vc.id;
            if (timed) {
                me.hasTimeout = true;
                if (scaledTimeoutNs == SCALE_NEVER) {
                    me.spuriousWakeupDeadlineNs = 0L;
                    me.tinyPollCount = 0;
                    me.wakeTimeNs = Math.max(satAdd(virtualTimeNs, 1L), satAdd(config.timeoutVirtualNs, 1L));
                } else {
                    long outerDeadline = scaledTimeoutNs <= 100_000L ? Long.MAX_VALUE : deadline;
                    me.wakeTimeNs = computeTinyPollWakeTimeLocked(me, scaledTimeoutNs, outerDeadline);
                    if (me.spuriousWakeupDeadlineNs > me.wakeTimeNs
                            && (me.spuriousWakeupDeadlineNs - me.wakeTimeNs) <= 1_000_000L) {
                        me.wakeTimeNs = me.spuriousWakeupDeadlineNs;
                    }
                    me.spuriousWakeupDeadlineNs = 0L;
                }
            } else {
                me.spuriousWakeupDeadlineNs = 0L;
                me.tinyPollCount = 0;
            }
            beginWaitLocked(me, vc.waiters, interruptible);
            try {
                yieldPointLocked(me, EventKind.SYNC_BLOCK, "cond.await", loc, vc.id, "", ScheduleCodec.KIND_YIELD);
            } finally {
                vc.waiters.remove(me);
                me.waitQueue = null;
                me.interruptibleWait = false;
                me.hasTimeout = false;
                me.waitingForResource = null;
            }

            reacquireLockAfterAwaitLocked(lock, me, savedHold, loc);
            if (interruptible && !me.notifiedFromWait && consumeThreadInterruptedLocked(me)) {
                throw new InterruptedException();
            }
            return me.notifiedFromWait;
        } catch (RewindAbortError abortErr) {
            if (awaitLock != null) {
                keepAwaitHoldOnAbortLocked(awaitLock, awaitMe, awaitSavedHold);
            }
            throw abortErr;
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
            signalWaitersLocked(vc.waiters, all, false);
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
            if (!active || finished) {
                actualStart.run();
                return;
            }
            if (child.rewindRawThreadState() != Thread.State.NEW || threadMap.containsKey(child)) {
                throw new IllegalThreadStateException();
            }

            if (isRewindInternalBypassThread(child)) {
                actualStart.run();
                return;
            }

            ThreadState me = requireManagedThreadLocked();
            if (me == null) {
                Thread curr = Thread.currentThread();
                boolean callerIsInternal = isJvmInternalThreadObj(curr)
                        || isRewindInternalBypassThread(curr)
                        || (httpBridgeUsed && isBridgedHttpThread(curr.getName()));
                if (!callerIsInternal && !aborted && !finished) {
                    recordUnmanagedThreadLocked(curr.getName());
                    partiallyControlled = true;
                    replayable = false;
                    if (getEffectiveUnmanagedPolicy() == UnmanagedThreadPolicy.FAIL) {
                        FailureInfo info = new FailureInfo();
                        info.kind = "unmanaged_thread";
                        info.message = "unmanaged thread started RewindThread: " + curr.getName();
                        info.step = step;
                        info.thread = curr.getName();
                        emitEventLocked(step, curr.getName(), EventKind.UNMANAGED, "thread", "", "", info.message);
                        abortLocked("unmanaged_error", info);
                        throw new RewindAbortError("unmanaged_thread", info.message);
                    }
                }
                actualStart.run();
                return;
            }
            checkAbortedLocked();

            FAST_SINGLE_THREAD = null;
            int tid = nextThreadId++;
            ThreadState childState = new ThreadState(tid, child, schedLock.newCondition());
            childState.pctBand = 0L;
            childState.pctSubprio = schedRng.nextU64();
            threadMap.put(child, childState);
            threadsById.put(tid, childState);
            liveThreadsById.put(tid, childState);
            liveThreadCount++;

            boolean started = false;
            try {
                actualStart.run();
                started = true;
            } finally {
                if (!started) {
                    threadMap.remove(child);
                    threadsById.remove(tid);
                    liveThreadsById.remove(tid);
                    liveThreadCount--;
                    nextThreadId--;
                }
            }

            recordWakeupTargetLocked(childState);
            pendingWakeupHandoff = true;
            childState.hbClock = vcClone(me.hbClock);
            childState.hbClock = vcEnsure(childState.hbClock, childState.id);
            childState.hbClock[childState.id] = 1L;
            me.hbClock = vcBump(me.hbClock, me.id);
            yieldPointLocked(me, EventKind.THREAD_CREATE, OP_THREAD_START, null, "", childState.tid, "", ScheduleCodec.KIND_YIELD, false);
        } finally {
            schedLock.unlock();
        }
    }

    public void onThreadBodyEnter() {
        if (!active) return;
        schedLock.lock();
        try {
            Thread curr = Thread.currentThread();
            if (isRewindInternalBypassThread(curr)) {
                return;
            }
            ThreadState me = threadMap.get(curr);
            if (me == null) {
                return;
            }
            if (me.started) {
                // Nested body frame (subclass run() calling super.run(), or a direct run() call made from
                // inside the body). Main/adopted threads never entered a body (bodyDepth 0): stay untracked.
                if (me.bodyDepth > 0) me.bodyDepth++;
                return;
            }
            boolean wasInterrupted = false;
            while (activeTid != me.id && !aborted && !finished) {
                me.waitingInScheduler = true;
                try {
                    awaitSchedulerCondition(me.turnCond);
                } catch (InterruptedException e) {
                    if (aborted || finished) {
                        break;
                    }
                    wasInterrupted = true;
                    setSchedulerClearedInterruptLocked(me, true);
                } finally {
                    me.waitingInScheduler = false;
                }
            }
            if (wasInterrupted) {
                if (!aborted && !finished) {
                    Thread.currentThread().interrupt();
                }
                setSchedulerClearedInterruptLocked(me, false);
            } else {
                setSchedulerClearedInterruptLocked(me, false);
            }
            checkAbortedLocked();
            commitPendingLeaseLocked(activeThreadState);
            me.started = true;
            me.bodyDepth = 1;
            activeJavaThread = curr;
            activeThreadState = me;
            heartbeatSeq++;
            emitEventLocked(step, me.tid, EventKind.THREAD_START, "thread.enter", "", me.tid, "");
            maybeGrantPctLeaseLocked(me);
        } finally {
            schedLock.unlock();
        }
    }

    public void onClinitEnter() {
        if (!active) return;
        schedLock.lock();
        try {
            commitPendingLeaseLocked(activeThreadState);
            ThreadState me = threadMap.get(Thread.currentThread());
            if (me != null) {
                me.clinitDepth++;
                me.stepLease = 0;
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
            commitPendingLeaseLocked(activeThreadState);
            ThreadState me = threadMap.get(Thread.currentThread());
            if (me == null || me.exited) {
                return;
            }
            if (me.bodyDepth != 1) {
                // Inner frame returning (still inside the outer run()), or a body this thread never entered
                // (e.g. main calling worker.run() directly): the thread is not finished.
                if (me.bodyDepth > 1) me.bodyDepth--;
                return;
            }
            me.bodyDepth = 0;
            if (me.yieldedByWatchdog && !aborted && !finished) {
                me.yieldedByWatchdog = false;
                waitForTurnLocked(me);
            }
            markThreadExitedLocked(me);

            if (!aborted && !finished) {
                scheduleNextOnExitLocked(me);
            } else {
                activeJavaThread = null;
                activeThreadState = null;
                wakeAllThreadsLocked();
            }
        } finally {
            schedLock.unlock();
        }
    }

    private void markThreadExitedLocked(ThreadState me) {
        me.exited = true;
        setSchedulerClearedInterruptLocked(me, false);
        Thread exitedThread = me.javaThread;
        if (exitedThread != null) {
            pendingSchedulerInterruptThreads.remove(exitedThread);
            threadMap.remove(exitedThread);
            exitedThreadMap.put(exitedThread, me);
            if (activeJavaThread == exitedThread) {
                activeJavaThread = null;
            }
            me.javaThread = null;
        }
        if (activeThreadState == me) {
            activeThreadState = null;
        }
        liveThreadsById.remove(me.id);
        me.status = ThreadStatus.EXITED;
        if (!aborted && !finished) {
            emitEventLocked(step, me.tid, EventKind.THREAD_END, "thread.exit", "", me.tid, "");
        }
        if (!me.idleInExternalPool) liveThreadCount = Math.max(0, liveThreadCount - 1);
        me.idleInExternalPool = false;
        me.hasTimeout = false;
        unjoinedExitedThreads++;
        me.waitingForResource = null;
        me.heldResources.clear();
        me.heldLockStack.clear();
        me.exitHb = vcClone(me.hbClock);
        wakeupQueue.remove(me.id);

        // Wake any threads joining on me
        for (ThreadState other : liveThreadsById.values()) {
            if (me.tid.equals(other.waitingForResource) && other.status == ThreadStatus.BLOCKED) {
                other.status = ThreadStatus.RUNNABLE;
                other.hasTimeout = false;
                other.waitingForResource = null;
                recordWakeupTargetLocked(other);
            }
        }
    }

    private void reapDeadAdoptedThreadsLocked() {
        for (ThreadState ts : adoptedThreads) {
            if (!ts.exited && !ts.javaThread.isAlive()) onAdoptedThreadExitedLocked(ts);
        }
    }

    private void onAdoptedThreadExitedLocked(ThreadState ts) {
        if (ts == null || ts.exited) return;
        commitPendingLeaseLocked(activeThreadState);
        markThreadExitedLocked(ts);
        releaseAdoptedMonitorsLocked(monitors.values(), ts);
        releaseAdoptedMonitorsLocked(shadowMonitors.values(), ts);
        updateFastSingleThreadLocked();
        externalIoCond.signalAll();
        if (!aborted && !finished && activeTid == ts.id) scheduleNextOnExitLocked(ts);
    }

    private void releaseAdoptedMonitorsLocked(Collection<VirtualMonitor> owned, ThreadState ts) {
        for (VirtualMonitor mon : owned) {
            if (mon.owner != ts) continue;
            mon.owner = null;
            mon.recursion = 0;
            mon.releaseHb = ts.exitHb;
            recordWakeupTargetsLocked(wakeAllMonitorEntryWaitersLocked(mon));
        }
    }

    public void joinThread(Thread target, long timeoutMs, int nanos, String loc) throws InterruptedException {
        if (!active) {
            target.join(timeoutMs, nanos);
            return;
        }
        boolean fallbackRealJoin = false;
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) {
                fallbackRealJoin = !aborted && !finished;
            } else {
                joinThreadManagedLocked(me, target, timeoutMs, nanos, loc);
            }
        } finally {
            schedLock.unlock();
        }
        if (fallbackRealJoin) {
            target.join(timeoutMs, nanos);
        }
    }

    private void joinThreadManagedLocked(
            ThreadState me, Thread target, long timeoutMs, int nanos, String loc) throws InterruptedException {
        reapDeadAdoptedThreadsLocked();
        checkAbortedLocked();
        ThreadState targetState = getThreadStateLocked(target);
        if (targetState == null) {
            if (target.isAlive()) {
                yieldPointLocked(me, EventKind.STEP, "thread.join.external", loc, "", "", ScheduleCodec.KIND_YIELD);
                schedLock.unlock();
                try {
                    target.join(timeoutMs, nanos);
                } catch (InterruptedException ie) {
                    schedLock.lock();
                    try {
                        consumeInterruptHbLocked(me);
                    } finally {
                        schedLock.unlock();
                    }
                    throw ie;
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
        boolean timed = (timeoutMs > 0 || nanos > 0);
        long scaledTimeoutNs = timed
                ? scaleDurationNsForSite(satAdd(satMul(timeoutMs, 1_000_000L), nanos), loc)
                : 0L;
        if (timed && scaledTimeoutNs == 0L) {
            if (!targetState.exited) {
                me.tinyPollCount = 0;
                yieldPointLocked(me, EventKind.STEP, "thread.join.expired", loc, targetState.tid, "scale=0x", ScheduleCodec.KIND_YIELD);
            }
        } else {
            long deadline = (timed && scaledTimeoutNs != SCALE_NEVER)
                    ? satAdd(virtualTimeNs, scaledTimeoutNs)
                    : Long.MAX_VALUE;
            long outerDeadline = (timed && scaledTimeoutNs > 0L && scaledTimeoutNs <= 100_000L)
                    ? Long.MAX_VALUE
                    : deadline;
            while (!targetState.exited) {
                if (timed && scaledTimeoutNs != SCALE_NEVER && virtualTimeNs >= deadline) {
                    break;
                }
                if (consumeThreadInterruptedLocked(me)) {
                    throw new InterruptedException();
                }
                me.status = ThreadStatus.BLOCKED;
                me.interruptibleWait = true;
                me.waitingForResource = targetState.tid;
                if (timed) {
                    me.hasTimeout = true;
                    if (scaledTimeoutNs == SCALE_NEVER) {
                        me.tinyPollCount = 0;
                        me.wakeTimeNs = Math.max(satAdd(virtualTimeNs, 1L), satAdd(config.timeoutVirtualNs, 1L));
                    } else {
                        long rem = Math.max(1L, deadline - virtualTimeNs);
                        me.wakeTimeNs = computeTinyPollWakeTimeLocked(me, rem, outerDeadline);
                    }
                } else {
                    me.tinyPollCount = 0;
                }
                try {
                    yieldPointLocked(me, EventKind.SYNC_BLOCK, "thread.join", loc, targetState.tid, "", ScheduleCodec.KIND_YIELD);
                } finally {
                    me.interruptibleWait = false;
                    me.hasTimeout = false;
                    me.waitingForResource = null;
                }
                if (consumeThreadInterruptedLocked(me)) {
                    throw new InterruptedException();
                }
            }
        }
        if (targetState.exited) {
            if (targetState.exitHb != null) {
                me.hbClock = vcMerge(me.hbClock, targetState.exitHb);
                me.hbClock = vcBump(me.hbClock, me.id);
            }
            me.joinedThreadEpochs = vcBump(me.joinedThreadEpochs, targetState.id);
            if (!targetState.joinCounted) {
                targetState.joinCounted = true;
                if (unjoinedExitedThreads > 0) {
                    unjoinedExitedThreads--;
                }
            }
        }
    }

    public void sleep(long millis, int nanos, String loc) throws InterruptedException {
        sleepImpl(millis, nanos, loc, true);
    }

    void sleepVirtualInternal(long millis, int nanos, String loc) throws InterruptedException {
        sleepImpl(millis, nanos, loc, false);
    }

    private boolean matchesSleepScaleSite(String loc) {
        if (RewindCompat.isBlank(resolvedSleepScaleSite)) {
            return true;
        }
        String normSite = resolvedSleepScaleSite.trim().replace('\\', '/');
        if ("*".equals(normSite)) {
            return true;
        }
        if (RewindCompat.isBlank(loc)) {
            return false;
        }
        String normLoc = loc.trim().replace('\\', '/');
        return normLoc.equals(normSite)
                || normLoc.endsWith("/" + normSite)
                || normSite.endsWith("/" + normLoc);
    }

    private long scaleDurationNsForSite(long requestedNs, String loc) {
        if (requestedNs <= 0L || RewindCompat.isBlank(resolvedSleepScaleFactor)) {
            return requestedNs;
        }
        if (!matchesSleepScaleSite(loc)) {
            return requestedNs;
        }
        String raw = resolvedSleepScaleFactor.trim().toLowerCase(Locale.ROOT);
        if ("never".equals(raw) || "inf".equals(raw) || "infinity".equals(raw)) {
            return SCALE_NEVER;
        }
        if (raw.endsWith("x")) {
            raw = raw.substring(0, raw.length() - 1).trim();
        }
        if (raw.isEmpty()) {
            return requestedNs;
        }
        try {
            double factor = Double.parseDouble(raw);
            if (Double.isNaN(factor) || factor < 0.0) {
                return requestedNs;
            }
            if (Double.isInfinite(factor)) {
                return SCALE_NEVER;
            }
            if (factor == 0.0) {
                return 0L;
            }
            double scaled = (double) requestedNs * factor;
            if (scaled >= (double) Long.MAX_VALUE) {
                return Long.MAX_VALUE;
            }
            return Math.max(1L, Math.round(scaled));
        } catch (NumberFormatException ignored) {
            return requestedNs;
        }
    }

    /**
     * F-PREEMPT-14: sleep scale {@code starve}. Claims the first sleep at each eligible site (the
     * {@code sleepScaleSite} filter when set, every site otherwise) that runs while another managed thread is
     * RUNNABLE. A pure function of the run config and the deterministic thread states, so replay repeats it.
     * Later sleeps at a claimed site sleep normally, so polling loops still make progress.
     */
    private boolean claimStarvedSleepLocked(ThreadState me, String loc) {
        if (RewindCompat.isBlank(resolvedSleepScaleFactor)
                || !"starve".equals(resolvedSleepScaleFactor.trim().toLowerCase(Locale.ROOT))
                || !matchesSleepScaleSite(loc)) {
            return false;
        }
        String key = loc == null ? "" : loc;
        if (starvedSleepSites.contains(key)) {
            return false;
        }
        boolean otherRunnable = false;
        for (ThreadState cand : threadsById.values()) {
            if (cand != me && !cand.exited && cand.status == ThreadStatus.RUNNABLE) {
                otherRunnable = true;
                break;
            }
        }
        if (!otherRunnable) {
            return false;
        }
        starvedSleepSites.add(key);
        return true;
    }

    /**
     * The sleep gives other threads no progress (a legal schedule: the OS owes them no CPU time): the virtual
     * clock advances by the full duration through the ordinary clock path (expired timed waiters become
     * RUNNABLE, the horizon applies) and the sleeper keeps the turn. A failing run is marked timing_margin with
     * the site and the sleep duration as the margin.
     */
    private void starveSleepLocked(ThreadState me, String loc, long durationNs) {
        me.tinyPollCount = 0;
        me.waitingForResource = null;
        emitEventLocked(step, me.tid, EventKind.SLEEP, "sleep", loc,
                "delta_ns=" + durationNs, "starved=true");
        advanceVirtualClockLocked(durationNs);
        stepCostExpiredWhileRunnable = true;
        stepCostExpiredTid = me.tid;
        stepCostExpiredLoc = loc != null ? loc : "";
        stepCostExpiredDetail = "timing_margin sleep_starved=true margin_ns=" + durationNs
                + " sleep_site=" + stepCostExpiredLoc + " vtime_ns=" + virtualTimeNs;
    }

    private long computeSleepJitterNs(long durationNs) {
        if (config.sleepJitterPct <= 0 || durationNs <= 0L) {
            return 0L;
        }
        long maxJitter = satAdd(
                satMul(durationNs / 100L, config.sleepJitterPct),
                ((durationNs % 100L) * config.sleepJitterPct) / 100L);
        return maxJitter > 0L ? clockRng.nextBound(satAdd(maxJitter, 1L)) : 0L;
    }

    private void sleepImpl(long millis, int nanos, String loc, boolean allowInterruptChaos) throws InterruptedException {
        if (millis < 0 || nanos < 0 || nanos > 999999) {
            throw new IllegalArgumentException("Invalid sleep duration");
        }
        if (!active) {
            Thread.sleep(millis, nanos);
            return;
        }
        boolean fallbackRealSleep = false;
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) {
                if (Thread.interrupted()) {
                    throw new InterruptedException();
                }
                fallbackRealSleep = !aborted && !finished;
            } else {
                checkAbortedLocked();
                if (consumeThreadInterruptedLocked(me)) {
                    throw new InterruptedException();
                }
                if (allowInterruptChaos && shouldInjectInterruptChaosLocked(me, "sleep", loc)) {
                    throw new InterruptedException();
                }
                long requestedNs = satAdd(satMul(millis, 1_000_000L), nanos);
                if (requestedNs == 0L) {
                    me.tinyPollCount = 0;
                    yieldPointLocked(me, EventKind.SLEEP, "sleep", loc, "delta_ns=0", "", ScheduleCodec.KIND_YIELD);
                    if (consumeThreadInterruptedLocked(me)) {
                        throw new InterruptedException();
                    }
                    return;
                }
                long scaledNs = scaleDurationNsForSite(requestedNs, loc);
                if (scaledNs == 0L) {
                    me.tinyPollCount = 0;
                    yieldPointLocked(me, EventKind.SLEEP, "sleep", loc, "delta_ns=0", "scale=0x", ScheduleCodec.KIND_YIELD);
                    if (consumeThreadInterruptedLocked(me)) {
                        throw new InterruptedException();
                    }
                    return;
                }
                if (scaledNs > 100_000L && claimStarvedSleepLocked(me, loc)) {
                    starveSleepLocked(me, loc, scaledNs);
                    if (consumeThreadInterruptedLocked(me)) {
                        throw new InterruptedException();
                    }
                    return;
                }
                long jitter = 0L;
                if (scaledNs == SCALE_NEVER) {
                    me.tinyPollCount = 0;
                    me.status = ThreadStatus.BLOCKED;
                    me.hasTimeout = true;
                    me.wakeTimeNs = Math.max(satAdd(virtualTimeNs, 1L), satAdd(config.timeoutVirtualNs, 1L));
                } else {
                    jitter = computeSleepJitterNs(scaledNs);
                    long effectiveNs = satAdd(scaledNs, jitter);
                    me.status = ThreadStatus.BLOCKED;
                    me.hasTimeout = true;
                    if (scaledNs <= 100_000L) {
                        me.wakeTimeNs = computeTinyPollWakeTimeLocked(me, effectiveNs, Long.MAX_VALUE);
                    } else {
                        me.tinyPollCount = 0;
                        me.wakeTimeNs = satAdd(virtualTimeNs, effectiveNs);
                    }
                }
                me.interruptibleWait = true;
                me.waitingForResource = null;
                try {
                    yieldPointLocked(me, EventKind.SLEEP, "sleep", loc,
                            "delta_ns=" + (scaledNs == SCALE_NEVER ? "never" : Long.toString(scaledNs)),
                            "jitter_ns=" + jitter,
                            ScheduleCodec.KIND_YIELD);
                } finally {
                    me.interruptibleWait = false;
                    me.hasTimeout = false;
                }
                if (consumeThreadInterruptedLocked(me)) {
                    throw new InterruptedException();
                }
            }
        } finally {
            schedLock.unlock();
        }
        if (fallbackRealSleep) {
            Thread.sleep(millis, nanos);
        }
    }

    private static void consumeInterruptHbLocked(ThreadState me) {
        if (me != null && me.interruptHb != null) {
            me.hbClock = vcMerge(me.hbClock, me.interruptHb);
            me.interruptHb = null;
        }
    }

    private static void mergeInterruptHbWithoutClearLocked(ThreadState me) {
        if (me != null && me.interruptHb != null) {
            me.hbClock = vcMerge(me.hbClock, me.interruptHb);
        }
    }

    private boolean consumeThreadInterruptedLocked(ThreadState me) {
        boolean was = Thread.interrupted();
        if (me != null && !me.exited && me.schedulerClearedInterrupt) {
            was = true;
            setSchedulerClearedInterruptLocked(me, false);
        }
        if (was) {
            abortInterruptedThreads.remove(Thread.currentThread());
            if (me != null) {
                consumeInterruptHbLocked(me);
            }
        }
        return was;
    }

    private void setSchedulerClearedInterruptLocked(ThreadState st, boolean value) {
        if (st == null || st.schedulerClearedInterrupt == value) {
            return;
        }
        st.schedulerClearedInterrupt = value;
        Thread javaThread = st.javaThread;
        if (value) {
            if (javaThread != null) {
                pendingSchedulerInterruptThreads.add(javaThread);
            }
            pendingSchedulerInterruptCount++;
        } else {
            if (javaThread != null) {
                pendingSchedulerInterruptThreads.remove(javaThread);
            }
            if (pendingSchedulerInterruptCount > 0) {
                pendingSchedulerInterruptCount--;
            }
        }
    }

    public boolean hasPendingSchedulerInterrupt(Thread target) {
        return target != null
                && pendingSchedulerInterruptCount > 0
                && isActive()
                && pendingSchedulerInterruptThreads.contains(target);
    }

    public boolean isThreadInterrupted(Thread target, boolean clear) {
        if (target == null) {
            throw new NullPointerException();
        }
        if (!isActive()) {
            return clear ? Thread.interrupted() : target.isInterrupted();
        }
        schedLock.lock();
        try {
            if (clear) {
                ThreadState me = threadMap.get(Thread.currentThread());
                return consumeThreadInterruptedLocked(me);
            }
            ThreadState st = getThreadStateLocked(target);
            ThreadState me = threadMap.get(Thread.currentThread());
            boolean raw = rawIsInterrupted(target);
            boolean was = raw || (st != null && !st.exited && st.schedulerClearedInterrupt);
            if (was && st != null && st.interruptHb != null && me != null) {
                me.hbClock = vcMerge(me.hbClock, st.interruptHb);
            }
            return was;
        } finally {
            schedLock.unlock();
        }
    }

    public boolean isThreadInterruptedSuper(Thread target) {
        if (target == null) {
            throw new NullPointerException();
        }
        if (!isActive()) {
            return RewindHooks.rawThreadIsInterrupted(target);
        }
        return isThreadInterrupted(target, false);
    }

    private ThreadState getThreadStateLocked(Thread target) {
        if (target == null) {
            return null;
        }
        ThreadState st = threadMap.get(target);
        return st != null ? st : exitedThreadMap.get(target);
    }

    public boolean isAdoptedOrExternalThreadInterruptedWithoutHb(Thread target) {
        if (target == null) {
            return false;
        }
        if (rawIsInterrupted(target)) {
            return true;
        }
        if (hasPendingSchedulerInterrupt(target)) {
            return true;
        }
        if (!active) {
            return false;
        }
        schedLock.lock();
        try {
            ThreadState st = getThreadStateLocked(target);
            return st != null && !st.exited && st.schedulerClearedInterrupt;
        } finally {
            schedLock.unlock();
        }
    }

    public boolean isManagedThreadActive(Thread target) {
        if (!active || target == null || aborted || finished) {
            return false;
        }
        schedLock.lock();
        try {
            if (aborted || finished) {
                return false;
            }
            return threadMap.get(target) != null;
        } finally {
            schedLock.unlock();
        }
    }

    public void clearCurrentThreadInterruptWithoutHb() {
        Thread.interrupted();
        if (!active) {
            return;
        }
        schedLock.lock();
        try {
            ThreadState me = threadMap.get(Thread.currentThread());
            if (me != null && !me.exited) {
                setSchedulerClearedInterruptLocked(me, false);
                me.interruptHb = null;
            }
            abortInterruptedThreads.remove(Thread.currentThread());
        } finally {
            schedLock.unlock();
        }
    }

    public void onThreadInterrupted(Thread target) {
        if (!active || target == null) return;
        schedLock.lock();
        try {
            if (aborted || finished) return;
            abortInterruptedThreads.remove(target);
            ThreadState ts = getThreadStateLocked(target);
            ThreadState caller = threadMap.get(Thread.currentThread());
            if (ts != null && !ts.exited && caller != null && caller != ts) {
                ts.interruptHb = vcMerge(ts.interruptHb, caller.hbClock);
                caller.hbClock = vcBump(caller.hbClock, caller.id);
            }
            if (ts != null && !ts.exited && ts.waitingInScheduler) {
                setSchedulerClearedInterruptLocked(ts, true);
            }
            if (ts != null && !ts.exited && ts.status == ThreadStatus.BLOCKED) {
                if (!ts.interruptibleWait) {
                    return;
                }
                if (ts.waitQueue != null) {
                    if (ts.notifiedFromWait) return;
                    ts.waitQueue.remove(ts);
                }
                ts.status = ThreadStatus.RUNNABLE;
                ts.hasTimeout = false;
                ts.waitingForResource = null;
                ts.waitingCf = null;
                ts.ioWaitKey = null;
                ts.ioReadyPredicate = null;
                ts.selectorWaitState = null;
                ts.tinyPollCount = 0;
                recordWakeupTargetLocked(ts);
                if (activeTid == ts.id) {
                    ts.turnCond.signal();
                }
                externalIoCond.signalAll();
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

    long peekVirtualNanoTime() {
        schedLock.lock();
        try {
            return satAdd(1_000_000_000L, satAdd(virtualTimeNs, nanoReadOffset));
        } finally {
            schedLock.unlock();
        }
    }

    // ---- NET D-01: cooperative socket I/O primitives used by RewindIoReactor ----

    /** True when the calling thread is managed by this running session; throws the abort error once aborted. */
    public boolean isIoManagedThread() {
        if (!active || finished) return false;
        schedLock.lock();
        try {
            if (!active || finished) return false;
            checkAbortedLocked();
            ThreadState me = requireManagedThreadLocked();
            return me != null && !me.exited && me.clinitDepth == 0 && !aborted && !finished;
        } finally {
            schedLock.unlock();
        }
    }

    /**
     * Virtually blocks the calling managed thread until {@code ready} (evaluated under the scheduler lock; it
     * must only read volatile reactor state) holds, {@link #signalIo(Object)} with {@code ioKey} re-checks it,
     * or the virtual deadline {@code timeoutNs} (0 = none) passes. Returns false only on that timeout; returns
     * true (caller falls back to the raw call) when the session is inactive or finished or the thread is not
     * managed.
     */
    public boolean awaitIoReady(Object ioKey, BooleanSupplier ready, long timeoutNs, String op, String loc) {
        try {
            return awaitIoReadyImpl(ioKey, ready, timeoutNs, op, loc, false, null);
        } catch (InterruptedException impossible) {
            Thread.currentThread().interrupt();
            return true;
        }
    }

    public boolean awaitIoReadyInterruptible(
            Object ioKey,
            BooleanSupplier ready,
            long timeoutNs,
            String op,
            String loc
    ) throws InterruptedException {
        return awaitIoReadyImpl(ioKey, ready, timeoutNs, op, loc, true, null);
    }

    private static boolean safeEvalIoReady(BooleanSupplier ready) {
        if (ready == null) {
            return true;
        }
        try {
            return ready.getAsBoolean();
        } catch (Throwable ignored) {
            return true;
        }
    }

    private boolean awaitIoReadyImpl(
            Object ioKey,
            BooleanSupplier ready,
            long timeoutNs,
            String op,
            String loc,
            boolean interruptible,
            SelectorWaitState selWait
    ) throws InterruptedException {
        if (!active || ioKey == null) return true;
        schedLock.lock();
        try {
            if (finished) return true;
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0 || finished) return true;
            checkAbortedLocked();
            if (me.yieldedByWatchdog && !aborted && !finished) {
                me.yieldedByWatchdog = false;
                waitForTurnLocked(me);
                checkAbortedLocked();
            }
            if (interruptible && (rawIsInterrupted(Thread.currentThread()) || me.schedulerClearedInterrupt)) {
                mergeInterruptHbWithoutClearLocked(me);
                throw new InterruptedException();
            }
            long deadline = timeoutNs > 0L ? satAdd(virtualTimeNs, timeoutNs) : Long.MAX_VALUE;
            while (!safeEvalIoReady(ready)) {
                if (finished) return true;
                checkAbortedLocked();
                if (interruptible && (rawIsInterrupted(Thread.currentThread()) || me.schedulerClearedInterrupt)) {
                    mergeInterruptHbWithoutClearLocked(me);
                    throw new InterruptedException();
                }
                if (timeoutNs > 0L && virtualTimeNs >= deadline) return false;
                me.status = ThreadStatus.BLOCKED;
                me.interruptibleWait = interruptible;
                me.waitingForResource = "io:" + op;
                me.ioWaitKey = ioKey;
                me.ioReadyPredicate = ready;
                me.selectorWaitState = selWait;
                me.hasTimeout = timeoutNs > 0L;
                if (me.hasTimeout) me.wakeTimeNs = deadline;
                me.tinyPollCount = 0;
                try {
                    yieldPointLocked(me, EventKind.SYNC_BLOCK, op, loc, "", "", ScheduleCodec.KIND_YIELD);
                } catch (RewindAbortError e) {
                    if (finished) return true;
                    throw e;
                } finally {
                    me.interruptibleWait = false;
                    me.hasTimeout = false;
                    me.waitingForResource = null;
                    me.ioWaitKey = null;
                    me.ioReadyPredicate = null;
                    me.selectorWaitState = null;
                }
                if (interruptible && (rawIsInterrupted(Thread.currentThread()) || me.schedulerClearedInterrupt)) {
                    mergeInterruptHbWithoutClearLocked(me);
                    throw new InterruptedException();
                }
            }
            return true;
        } finally {
            schedLock.unlock();
        }
    }

    /** Wakes every thread virtually blocked in {@link #awaitIoReady} on {@code ioKey}; callable from any thread. */
    public void signalIo(Object ioKey) {
        if (!active || ioKey == null) return;
        schedLock.lock();
        try {
            if (aborted || finished) return;
            boolean woke = false;
            for (ThreadState ts : liveThreadsById.values()) {
                if (!ts.exited && ts.status == ThreadStatus.BLOCKED && ts.ioWaitKey == ioKey) {
                    if (ts.ioReadyPredicate == null || safeEvalIoReady(ts.ioReadyPredicate)) {
                        wakeIoWaiterLocked(ts);
                        woke = true;
                    }
                }
            }
            if (woke) {
                ioRescueEpoch++;
                externalIoCond.signalAll();
            }
        } finally {
            schedLock.unlock();
        }
    }

    private void wakeIoWaiterLocked(ThreadState ts) {
        ts.status = ThreadStatus.RUNNABLE;
        ts.hasTimeout = false;
        ts.waitingForResource = null;
        ts.ioWaitKey = null;
        ts.ioReadyPredicate = null;
        ts.selectorWaitState = null;
        ts.tinyPollCount = 0;
        recordWakeupTargetLocked(ts);
        if (activeTid == ts.id) {
            ts.turnCond.signal();
        }
    }

    private static final class IoSuspendToken {
        final ThreadState ts;
        final boolean handedOff;

        IoSuspendToken(ThreadState ts, boolean handedOff) {
            this.ts = ts;
            this.handedOff = handedOff;
        }
    }

    /**
     * Before a real blocking call on an untracked socket: when another managed thread is runnable or has a
     * pending virtual timer/sleep deadline within the session horizon, gives up the turn (BLOCKED
     * {@code external.io}, counted in {@code pendingExternalIoCount}); otherwise keeps it (no step,
     * deterministic). Either way {@code cancelOnAbort} is closed if the run aborts meanwhile. Returns null when
     * the thread is not managed. Pair with {@link #resumeFromExternalIo(Object)} in a finally block.
     */
    public Object suspendForExternalIo(String op, String loc, java.io.Closeable cancelOnAbort) {
        if (!active) return null;
        schedLock.lock();
        try {
            if (finished) return null;
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0 || finished) return null;
            checkAbortedLocked();
            me.ioCancel = cancelOnAbort;
            boolean noRunnableOrTimer = countRunnableLocked() <= 1 && !hasPendingTimerLocked(me);
            if (activeTid != me.id || (noRunnableOrTimer && pendingExternalIoCount <= 0)) {
                return new IoSuspendToken(me, false);
            }
            commitPendingLeaseLocked(activeThreadState);
            step++;
            if (step > config.maxSteps) {
                me.ioCancel = null;
                FailureInfo info = new FailureInfo();
                info.kind = "step_budget_exhausted";
                info.message = "max_steps exceeded (" + config.maxSteps + ")";
                info.step = step;
                info.thread = me.tid;
                emitEventLocked(step, me.tid, EventKind.TIMEOUT, "max_steps", loc, "", info.message);
                abortLocked("timeout", info);
                throw new RewindAbortError("timeout", info.message);
            }
            boolean syncYield = isSyncOrSharedMemYield(EventKind.SYNC_BLOCK, resolveOpCode(op));
            if (syncYield) syncStep++;
            me.status = ThreadStatus.BLOCKED;
            me.hasTimeout = false;
            me.waitingForResource = "external.io";
            FAST_SINGLE_THREAD = null;
            pendingExternalIoCount++;
            emitEventLocked(step, me.tid, EventKind.SYNC_BLOCK, op, loc, "", "external");
            me.consecutiveSteps = 0;
            me.consecutiveSyncSteps = 0;
            me.spinStepCount = 0;
            me.nonSpinSteps = 0;
            spinSinceProgress = 0;
            consecutiveClockPolls = 0;
            wakeupQueue.remove(me.id);
            boolean isHandoff = pendingWakeupHandoff;
            pendingWakeupHandoff = false;
            if (noRunnableOrTimer) {
                deferredExternalIoLoc = loc;
                deferredExternalIoOp = op;
                deferredExternalIoSyncYield = syncYield;
                deferredExternalIoIsHandoff = isHandoff;
                activeTid = -1;
                activeJavaThread = null;
                activeThreadState = null;
                heartbeatSeq++;
                lastStepWallNs = System.nanoTime();
                return new IoSuspendToken(me, true);
            }
            ThreadState chosen = selectAndRecordDecisionLocked(ScheduleCodec.KIND_YIELD, syncYield, isHandoff, loc, "", op);
            activeTid = chosen.id;
            activeJavaThread = chosen.javaThread;
            activeThreadState = chosen;
            heartbeatSeq++;
            chosen.turnCond.signal();
            return new IoSuspendToken(me, true);
        } finally {
            schedLock.unlock();
        }
    }

    boolean isExternalIoHandedOff(Object token) {
        return token instanceof IoSuspendToken && ((IoSuspendToken) token).handedOff;
    }

    /** Re-entry gate after {@link #suspendForExternalIo}: waits for the turn again if it was given up. */
    public void resumeFromExternalIo(Object token) {
        if (!(token instanceof IoSuspendToken)) return;
        IoSuspendToken t = (IoSuspendToken) token;
        ThreadState me = t.ts;
        schedLock.lock();
        try {
            me.ioCancel = null;
            if (!t.handedOff) return;
            pendingExternalIoCount = Math.max(0, pendingExternalIoCount - 1);
            if ("external.io".equals(me.waitingForResource)) me.waitingForResource = null;
            if (finished || !active) return;
            checkAbortedLocked();
            me.status = ThreadStatus.RUNNABLE;
            me.tinyPollCount = 0;
            recordWakeupTargetLocked(me);
            externalIoCond.signalAll();
            if (activeTid == -1) {
                activeTid = -2;
                try {
                    ThreadState chosen = selectAndRecordDecisionLocked(
                            ScheduleCodec.KIND_YIELD,
                            deferredExternalIoSyncYield,
                            deferredExternalIoIsHandoff,
                            deferredExternalIoLoc,
                            "",
                            deferredExternalIoOp);
                    activeTid = chosen.id;
                    activeJavaThread = chosen.javaThread;
                    activeThreadState = chosen;
                    heartbeatSeq++;
                    lastStepWallNs = System.nanoTime();
                    chosen.turnCond.signal();
                } finally {
                    if (activeTid == -2) {
                        activeTid = -1;
                    }
                }
            }
            if (activeTid == me.id) me.turnCond.signal();
            waitForTurnLocked(me);
        } finally {
            schedLock.unlock();
        }
    }

    /** Registers a socket to close on abort while the caller keeps the turn across a real socket call. */
    public Object registerIoCancel(java.io.Closeable cancelOnAbort) {
        if (!active || cancelOnAbort == null) return null;
        schedLock.lock();
        try {
            ThreadState me = threadMap.get(Thread.currentThread());
            if (me == null || finished) return null;
            me.ioCancel = cancelOnAbort;
            return me;
        } finally {
            schedLock.unlock();
        }
    }

    public void unregisterIoCancel(Object token) {
        if (token instanceof ThreadState) {
            ((ThreadState) token).ioCancel = null;
        }
    }

    /**
     * Deadlock-time soundness net: asks the reactor whether any virtual I/O wait is really satisfiable (bytes,
     * EOF or a connection arrived through a path the model did not see) and wakes those waiters. Returns true
     * if a thread became runnable, in which case the caller must re-pick instead of declaring a deadlock.
     */
    private boolean rescueIoWaitersLocked() {
        List<Object> keys = null;
        List<ThreadState> selectorWaiters = null;
        for (ThreadState ts : liveThreadsById.values()) {
            if (!ts.exited && ts.status == ThreadStatus.BLOCKED && ts.ioWaitKey != null) {
                if (ts.selectorWaitState == null) {
                    if (keys == null) keys = new ArrayList<>();
                    if (!keys.contains(ts.ioWaitKey)) keys.add(ts.ioWaitKey);
                } else if (ts.selectorWaitState.probedAtEpoch != ioRescueEpoch) {
                    if (selectorWaiters == null) selectorWaiters = new ArrayList<>();
                    selectorWaiters.add(ts);
                }
            }
        }
        boolean woke = false;
        if (keys != null) {
            List<Object> ready = RewindIoReactor.probeRealReadiness(keys);
            lastStepWallNs = System.nanoTime();
            if (!ready.isEmpty()) {
                for (ThreadState ts : liveThreadsById.values()) {
                    if (!ts.exited && ts.status == ThreadStatus.BLOCKED
                            && ts.selectorWaitState == null
                            && ts.ioWaitKey != null && ready.contains(ts.ioWaitKey)) {
                        wakeIoWaiterLocked(ts);
                        woke = true;
                    }
                }
                if (woke) {
                    ioRescueEpoch++;
                    emitEventLocked(step, "T" + activeTid, EventKind.EXTERNAL_IO, "io.probe_ready", "", "", "keys=" + ready.size());
                }
            }
        }
        boolean wokeSelectors = false;
        if (selectorWaiters != null) {
            for (int i = 0; i < selectorWaiters.size(); i++) {
                ThreadState ts = selectorWaiters.get(i);
                ts.selectorWaitState.probeRequested = true;
                wakeIoWaiterLocked(ts);
                wokeSelectors = true;
            }
        }
        return woke || wokeSelectors;
    }

    /** True when the next virtual clock jump would expire a timed socket wait (awaitIoReady with SO_TIMEOUT). */
    private boolean ioTimeoutIsNextLocked() {
        long min = Long.MAX_VALUE;
        long minIo = Long.MAX_VALUE;
        for (ThreadState ts : liveThreadsById.values()) {
            if (ts.status == ThreadStatus.BLOCKED && ts.hasTimeout && !ts.exited) {
                min = Math.min(min, ts.wakeTimeNs);
                if (ts.ioWaitKey != null) {
                    minIo = Math.min(minIo, ts.wakeTimeNs);
                }
            }
        }
        return minIo != Long.MAX_VALUE && minIo <= min;
    }

    private void closeIoCancelHandlesLocked() {
        for (ThreadState ts : threadsById.values()) {
            Closeable c = ts.ioCancel;
            if (c != null && !ts.exited) {
                ts.ioCancel = null;
                try {
                    c.close();
                } catch (Throwable ignored) {
                }
            }
        }
    }

    public void yieldForBlockingIo(String op, String loc) {
        if (!active) return;
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0) return;
            checkAbortedLocked();
            if (countRunnableLocked() > 1) {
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
            if (me.clinitDepth == 0 && countRunnableLocked() > 1) {
                demoteThreadOnSpinLocked(me);
            }
            yieldPointLocked(me, EventKind.STEP, OP_THREAD_YIELD, null, loc, "", "", ScheduleCodec.KIND_YIELD, false);
        } finally {
            schedLock.unlock();
        }
    }

    public void onSpinWait(String loc) {
        if (!active) {
            RewindSpinWait.onSpinWait();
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
            if (me.clinitDepth == 0 && countRunnableLocked() > 1) {
                demoteThreadOnSpinLocked(me);
            }
            yieldPointLocked(me, EventKind.STEP, OP_THREAD_ON_SPIN_WAIT, null, loc, "", "", ScheduleCodec.KIND_YIELD, false);
        } finally {
            schedLock.unlock();
        }
    }

    public Object getManagedParkBlockerOrSentinel(Thread t, Object unmanagedSentinel) {
        if (t == null || !active) {
            return unmanagedSentinel;
        }
        schedLock.lock();
        try {
            if (!active || aborted || finished) {
                return unmanagedSentinel;
            }
            ThreadState st = threadMap.get(t);
            if (st == null || st.exited) {
                return unmanagedSentinel;
            }
            return st.parkBlocker;
        } finally {
            schedLock.unlock();
        }
    }

    public void park(long timeoutNs, boolean isDeadlineMs, String loc) {
        park(null, timeoutNs, isDeadlineMs, loc);
    }

    public void park(Object blocker, long timeoutNs, boolean isDeadlineMs, String loc) {
        if (!active) return;
        boolean fallbackRealPark = false;
        ThreadState parkedState = null;
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) {
                fallbackRealPark = !aborted && !finished;
            } else {
                checkAbortedLocked();
                parkedState = me;
                me.parkBlocker = blocker;
                if (rawIsInterrupted(Thread.currentThread()) || me.schedulerClearedInterrupt) {
                    if (me.unparkPermit) {
                        me.unparkPermit = false;
                        if (me.unparkHb != null) {
                            me.hbClock = vcMerge(me.hbClock, me.unparkHb);
                            me.unparkHb = null;
                        }
                    }
                    if (me.interruptHb != null) {
                        me.hbClock = vcMerge(me.hbClock, me.interruptHb);
                    }
                    yieldPointLocked(me, EventKind.STEP, "park.interrupted", loc, "", "", ScheduleCodec.KIND_YIELD);
                    return;
                }
                if (!isDeadlineMs && timeoutNs == 0L) {
                    yieldPointLocked(me, EventKind.STEP, "park.expired", loc, me.tid, "", ScheduleCodec.KIND_YIELD);
                    return;
                }
                long scaledRemNs = timeoutNs;
                if (isDeadlineMs) {
                    long relMs = satAdd(timeoutNs, -baseWallEpochMs);
                    long relNs = satMul(relMs, 1_000_000L);
                    long nowNs = satAdd(virtualTimeNs, wallClockSkewNs);
                    long remNs = satAdd(relNs, nowNs == Long.MIN_VALUE ? Long.MAX_VALUE : -nowNs);
                    if (remNs <= 0L) {
                        yieldPointLocked(me, EventKind.STEP, "park.expired", loc, me.tid, "", ScheduleCodec.KIND_YIELD);
                        return;
                    }
                    scaledRemNs = scaleDurationNsForSite(remNs, loc);
                    if (scaledRemNs == 0L) {
                        me.tinyPollCount = 0;
                        yieldPointLocked(me, EventKind.STEP, "park.expired", loc, me.tid, "scale=0x", ScheduleCodec.KIND_YIELD);
                        return;
                    }
                } else if (timeoutNs > 0L) {
                    scaledRemNs = scaleDurationNsForSite(timeoutNs, loc);
                    if (scaledRemNs == 0L) {
                        me.tinyPollCount = 0;
                        yieldPointLocked(me, EventKind.STEP, "park.expired", loc, me.tid, "scale=0x", ScheduleCodec.KIND_YIELD);
                        return;
                    }
                }
                if (me.unparkPermit) {
                    me.unparkPermit = false;
                    if (me.unparkHb != null) {
                        me.hbClock = vcMerge(me.hbClock, me.unparkHb);
                        me.unparkHb = null;
                    }
                    yieldPointLocked(me, EventKind.STEP, OP_PARK_PERMIT, null, loc, "", "", ScheduleCodec.KIND_YIELD, false);
                    return;
                }
                if (config.spuriousWakeups && me.consecutiveSpuriousWakeups < 2
                        && spuriousWakeupRng.nextIntBound(100) < 40) {
                    me.consecutiveSpuriousWakeups++;
                    if ((isDeadlineMs || timeoutNs > 0L) && scaledRemNs > 0L && scaledRemNs != SCALE_NEVER) {
                        me.spuriousWakeupDeadlineNs = Math.max(me.spuriousWakeupDeadlineNs, satAdd(virtualTimeNs, scaledRemNs));
                    }
                    yieldPointLocked(me, EventKind.STEP, "chaos.spurious_wakeup", loc, "park:" + me.tid, "", ScheduleCodec.KIND_YIELD);
                    return;
                }
                me.consecutiveSpuriousWakeups = 0;
                if (shouldInjectInterruptChaosLocked(me, "park:" + me.tid, loc)) {
                    me.spuriousWakeupDeadlineNs = 0L;
                    if (!rawIsInterrupted(Thread.currentThread())) {
                        abortInterruptedThreads.add(Thread.currentThread());
                    }
                    Thread.currentThread().interrupt();
                    return;
                }
                me.status = ThreadStatus.BLOCKED;
                me.interruptibleWait = true;
                me.waitingForResource = "park:" + me.tid;
                if (isDeadlineMs || timeoutNs > 0L) {
                    me.hasTimeout = true;
                    if (scaledRemNs == SCALE_NEVER) {
                        me.spuriousWakeupDeadlineNs = 0L;
                        me.tinyPollCount = 0;
                        me.wakeTimeNs = Math.max(satAdd(virtualTimeNs, 1L), satAdd(config.timeoutVirtualNs, 1L));
                    } else if (isDeadlineMs) {
                        me.tinyPollCount = 0;
                        me.wakeTimeNs = satAdd(virtualTimeNs, scaledRemNs);
                        if (me.spuriousWakeupDeadlineNs > me.wakeTimeNs
                                && (me.spuriousWakeupDeadlineNs - me.wakeTimeNs) <= 1_000_000L) {
                            me.wakeTimeNs = me.spuriousWakeupDeadlineNs;
                        }
                        me.spuriousWakeupDeadlineNs = 0L;
                    } else {
                        me.wakeTimeNs = computeTinyPollWakeTimeLocked(me, scaledRemNs, Long.MAX_VALUE);
                        if (me.spuriousWakeupDeadlineNs > me.wakeTimeNs
                                && (me.spuriousWakeupDeadlineNs - me.wakeTimeNs) <= 1_000_000L) {
                            me.wakeTimeNs = me.spuriousWakeupDeadlineNs;
                        }
                        me.spuriousWakeupDeadlineNs = 0L;
                    }
                } else {
                    me.spuriousWakeupDeadlineNs = 0L;
                    me.tinyPollCount = 0;
                }
                try {
                    yieldPointLocked(me, EventKind.SYNC_BLOCK, "park", loc, me.tid, "", ScheduleCodec.KIND_YIELD);
                } finally {
                    me.interruptibleWait = false;
                    me.hasTimeout = false;
                    me.waitingForResource = null;
                }
                if (rawIsInterrupted(Thread.currentThread()) || me.schedulerClearedInterrupt) {
                    mergeInterruptHbWithoutClearLocked(me);
                }
                if (me.unparkPermit) {
                    if (me.unparkHb != null) {
                        me.hbClock = vcMerge(me.hbClock, me.unparkHb);
                        me.unparkHb = null;
                    }
                    me.unparkPermit = false;
                }
            }
        } finally {
            if (parkedState != null) {
                parkedState.parkBlocker = null;
            }
            schedLock.unlock();
        }
        if (fallbackRealPark) {
            if (isDeadlineMs) {
                if (blocker != null) {
                    java.util.concurrent.locks.LockSupport.parkUntil(blocker, timeoutNs);
                } else {
                    java.util.concurrent.locks.LockSupport.parkUntil(timeoutNs);
                }
            } else if (timeoutNs > 0L) {
                if (blocker != null) {
                    java.util.concurrent.locks.LockSupport.parkNanos(blocker, timeoutNs);
                } else {
                    java.util.concurrent.locks.LockSupport.parkNanos(timeoutNs);
                }
            } else if (timeoutNs < 0L) {
                if (blocker != null) {
                    java.util.concurrent.locks.LockSupport.park(blocker);
                } else {
                    java.util.concurrent.locks.LockSupport.park();
                }
            }
        }
    }

    public void unpark(Thread target, String loc) {
        unparkImpl(target, loc, true);
    }

    public void unparkWithoutHb(Thread target, String loc) {
        unparkImpl(target, loc, false);
    }

    private void unparkImpl(Thread target, String loc, boolean publishHb) {
        if (!active || target == null) return;
        boolean fallbackRealUnpark = false;
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) {
                if (!aborted && !finished) {
                    ThreadState targetState = threadMap.get(target);
                    if (targetState == null) {
                        fallbackRealUnpark = true;
                    } else if (!targetState.exited) {
                        targetState.unparkPermit = true;
                        targetState.tinyPollCount = 0;
                        if (targetState.status == ThreadStatus.BLOCKED
                                && ("park:" + targetState.tid).equals(targetState.waitingForResource)) {
                            targetState.status = ThreadStatus.RUNNABLE;
                            targetState.hasTimeout = false;
                            targetState.waitingForResource = null;
                            recordWakeupTargetLocked(targetState);
                            if (activeTid == targetState.id) {
                                targetState.turnCond.signal();
                            }
                            externalIoCond.signalAll();
                        }
                    }
                }
            } else {
                checkAbortedLocked();
                ThreadState targetState = threadMap.get(target);
                if (targetState == null) {
                    java.util.concurrent.locks.LockSupport.unpark(target);
                } else if (!targetState.exited) {
                    if (publishHb) {
                        targetState.unparkHb = vcMerge(targetState.unparkHb, me.hbClock);
                        me.hbClock = vcBump(me.hbClock, me.id);
                    }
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
            }
        } finally {
            schedLock.unlock();
        }
        if (fallbackRealUnpark) {
            java.util.concurrent.locks.LockSupport.unpark(target);
        }
    }

    private void maybeAdvanceClockOnPollLocked(ThreadState me, boolean userClockRead) {
        if (me == null || me.clinitDepth > 0 || aborted || finished) {
            return;
        }
        if (userClockRead) {
            me.clockReadsSinceTinyPoll++;
        }
        me.nonSpinSteps = 0;
        me.spinStepCount++;
        consecutiveClockPolls++;
        if (consecutiveClockPolls >= 8
                && (consecutiveClockPolls % 8 == 0)
                && countRunnableLocked() > 1) {
            demoteThreadOnSpinLocked(me);
            yieldPointLocked(me, EventKind.STEP, OP_CLOCK_POLL_YIELD, null, "", "", "", ScheduleCodec.KIND_YIELD, false);
            if (aborted || finished) {
                return;
            }
        }
        if (consecutiveClockPolls >= 32) {
            consecutiveClockPolls = 0;
            spinSinceProgress = 0;
            me.spinStepCount = 0;
            long deltaNs = hasAnyTimedWaitersLocked()
                    ? Math.min(Math.max(0L, findCoalescedWakeTimeLocked() - virtualTimeNs), 10_000_000L)
                    : 5_000_000L;
            advanceVirtualClockLocked(deltaNs);
            emitEventLocked(step, me.tid, EventKind.CLOCK_JUMP, "advance", "",
                    "delta_ns=" + deltaNs, "vtime_ns=" + virtualTimeNs);
        }
    }

    public long nanoTime() {
        return nanoTime(false);
    }

    public long nanoTime(boolean userClockRead) {
        if (!active) return System.nanoTime();
        schedLock.lock();
        try {
            commitPendingLeaseLocked(activeThreadState);
            ThreadState me = threadMap.get(Thread.currentThread());
            if (me != null && me.yieldedByWatchdog && !aborted && !finished) {
                me.yieldedByWatchdog = false;
                waitForTurnLocked(me);
            }
            maybeAdvanceClockOnPollLocked(me, userClockRead);
            long offset = nanoReadOffset;
            nanoReadOffset = satAdd(nanoReadOffset, 1L);
            return satAdd(1_000_000_000L, satAdd(virtualTimeNs, offset));
        } finally {
            schedLock.unlock();
        }
    }

    /**
     * F-PREEMPT-15: with a clock-epoch preset, force one crossing of the preset's edge per run, on the wall clock only
     * ({@code nanoTime} is untouched). With {@code k = seed mod 5}, k == 0 never forces it; otherwise, right before the
     * (k+1)-th wall-clock read of the run, the wall skew moves wall time forward onto the edge if it is still before
     * it, so two reads with no virtual time between them can straddle midnight. A pure function of seed and preset.
     */
    private void applyWallEdgeCrossingLocked(ThreadState me) {
        if (wallEdgeMs == Long.MIN_VALUE) {
            return;
        }
        long readIndex = wallEdgeReads++;
        long k = Long.remainderUnsigned(effectiveSeed, 5L);
        if (k == 0L || readIndex != k) {
            return;
        }
        long nowNs = satAdd(virtualTimeNs, wallClockSkewNs);
        long deltaNs = satAdd(satMul(wallEdgeMs - baseWallEpochMs, 1_000_000L), -nowNs);
        if (deltaNs <= 0L) {
            return;
        }
        wallClockSkewNs = satAdd(wallClockSkewNs, deltaNs);
        virtualClockJumped = true;
        String tid = me != null ? me.tid : "T" + activeTid;
        emitEventLocked(step, tid, EventKind.CLOCK_JUMP, "wall.edge", "",
                "delta_ns=" + deltaNs, "skew_ns=" + wallClockSkewNs + " edge_ms=" + wallEdgeMs);
    }

    private void applyWallClockChaosLocked(ThreadState me) {
        applyWallEdgeCrossingLocked(me);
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
            if (wallClockSkewNs != 0L) {
                virtualClockJumped = true;
            }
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
            commitPendingLeaseLocked(activeThreadState);
            ThreadState me = threadMap.get(Thread.currentThread());
            if (me != null && me.yieldedByWatchdog && !aborted && !finished) {
                me.yieldedByWatchdog = false;
                waitForTurnLocked(me);
            }
            maybeAdvanceClockOnPollLocked(me, true);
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
            commitPendingLeaseLocked(activeThreadState);
            ThreadState me = threadMap.get(Thread.currentThread());
            if (me != null && me.yieldedByWatchdog && !aborted && !finished) {
                me.yieldedByWatchdog = false;
                waitForTurnLocked(me);
            }
            maybeAdvanceClockOnPollLocked(me, true);
            applyWallClockChaosLocked(me);
            nanoReadOffset = satAdd(nanoReadOffset, 1_000L);
            // F-SYNC-70: same millisecond as currentTimeMillis(); no sub-ms digits on a Java 8 (ms-resolution) clock.
            return VirtualWallClock.instant(baseWallEpochMs, satAdd(virtualTimeNs, wallClockSkewNs),
                    nanoReadOffset, VirtualWallClock.MILLIS_RESOLUTION);
        } finally {
            schedLock.unlock();
        }
    }

    public long getThreadId(Thread target) {
        if (target == null) {
            throw new NullPointerException();
        }
        if (!active) {
            return RewindHooks.realThreadId(target);
        }
        schedLock.lock();
        try {
            ThreadState st = getThreadStateLocked(target);
            // Unmanaged fallback is the real final threadId, never a subclass getId() override (A1:BC-07).
            return st != null ? (1000L + st.id) : RewindHooks.realThreadId(target);
        } finally {
            schedLock.unlock();
        }
    }

    public Thread.State getThreadState(Thread target) {
        if (target == null) {
            throw new NullPointerException();
        }
        if (!active || RewindHooks.overridesThreadGetState(target.getClass())) {
            return target.getState();
        }
        return getThreadStateSuper(target);
    }

    public Thread.State getThreadStateSuper(Thread target) {
        if (target == null) {
            throw new NullPointerException();
        }
        if (!active) {
            return RewindHooks.rawThreadState(target);
        }
        schedLock.lock();
        try {
            ThreadState st = getThreadStateLocked(target);
            if (st == null) {
                return RewindHooks.rawThreadState(target);
            }
            if (target != Thread.currentThread() && !st.exited && st.status != ThreadStatus.EXITED) {
                ThreadState me = threadMap.get(Thread.currentThread());
                if (me != null && me.clinitDepth == 0 && !aborted && !finished) {
                    me.nonSpinSteps = 0;
                    me.spinStepCount++;
                    spinSinceProgress++;
                    if (countRunnableLocked() > 1) {
                        demoteThreadOnSpinLocked(me);
                    }
                    yieldPointLocked(me, EventKind.STEP, OP_CUSTOM, "thread.getState", "", st.tid, "",
                            ScheduleCodec.KIND_YIELD, false);
                    if (aborted || finished) {
                        return RewindHooks.rawThreadState(target);
                    }
                }
            }
            if (st.exited || st.status == ThreadStatus.EXITED) {
                ThreadState me = threadMap.get(Thread.currentThread());
                if (me != null && st.exitHb != null) {
                    me.hbClock = vcMerge(me.hbClock, st.exitHb);
                }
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

    private static int rawSelect(Selector sel, Consumer<SelectionKey> action, long timeoutMs) throws IOException {
        if (timeoutMs == 0L) {
            return action != null ? RewindCompat.selectorSelect(sel, action) : sel.select();
        }
        return action != null ? RewindCompat.selectorSelect(sel, action, timeoutMs) : sel.select(timeoutMs);
    }

    private int selectNowOutside(Selector sel, Consumer<SelectionKey> action) throws IOException {
        try {
            return action != null ? RewindCompat.selectorSelectNow(sel, action) : sel.selectNow();
        } finally {
            lastStepWallNs = System.nanoTime();
        }
    }

    private int selectTimedOutside(Selector sel, Consumer<SelectionKey> action, long ms) throws IOException {
        Object cancelToken = registerIoCancel(() -> sel.wakeup());
        try {
            lastStepWallNs = System.nanoTime();
            return rawSelect(sel, action, ms);
        } finally {
            lastStepWallNs = System.nanoTime();
            unregisterIoCancel(cancelToken);
        }
    }

    private void checkAbortedFromOutside() {
        if (!aborted || finished) {
            return;
        }
        schedLock.lock();
        try {
            if (!finished) {
                checkAbortedLocked();
            }
        } finally {
            schedLock.unlock();
        }
    }

    private long currentIoRescueEpoch() {
        schedLock.lock();
        try {
            return ioRescueEpoch;
        } finally {
            schedLock.unlock();
        }
    }

    private void bumpIoRescueEpoch() {
        schedLock.lock();
        try {
            ioRescueEpoch++;
        } finally {
            schedLock.unlock();
        }
    }

    public int cooperativeSelect(
            Selector sel,
            Consumer<SelectionKey> action,
            long timeoutMs,
            String loc
    ) throws IOException {
        if (timeoutMs < 0L) {
            throw new IllegalArgumentException("Negative timeout");
        }
        if (RewindHooks.consumeSelectorWakeup(sel)) {
            return selectNowOutside(sel, action);
        }
        int ready = selectNowOutside(sel, action);
        if (ready > 0) {
            RewindHooks.consumeSelectorWakeup(sel);
            return ready;
        }
        if (!sel.isOpen()) {
            return ready;
        }
        if (action == null
                && RewindIoReactor.hasAlreadySelectedReadyKey(sel)
                && RewindIoReactor.isSelectorModelReady(this, sel)) {
            return 0;
        }
        if (!active || !isIoManagedThread()) {
            return rawSelect(sel, action, timeoutMs);
        }
        long virtualDeadlineNs = timeoutMs > 0L
                ? satAdd(getVirtualTimeNs(), satMul(timeoutMs, 1_000_000L))
                : Long.MAX_VALUE;
        SelectorWaitState waitState = new SelectorWaitState(sel);
        BooleanSupplier selReady = () -> !sel.isOpen()
                || RewindHooks.hasSelectorWakeup(sel)
                || waitState.probeRequested
                || RewindIoReactor.isSelectorModelReady(this, sel);
        RewindIoReactor.onSelectorWaitStart(this);
        try {
            while (!aborted && !finished && sel.isOpen()) {
                if (rawIsInterrupted(Thread.currentThread())) {
                    return 0;
                }
                if (RewindIoReactor.isSelectorModelReady(this, sel)) {
                    ready = selectNowOutside(sel, action);
                    if (ready > 0) {
                        RewindHooks.consumeSelectorWakeup(sel);
                        return ready;
                    }
                    if (!sel.isOpen()) {
                        return ready;
                    }
                    if (action == null && RewindIoReactor.hasAlreadySelectedReadyKey(sel)) {
                        return 0;
                    }
                    long lagDeadline = System.nanoTime() + 20_000_000L;
                    while (System.nanoTime() < lagDeadline && !aborted && !finished && sel.isOpen()) {
                        if (rawIsInterrupted(Thread.currentThread())) {
                            return 0;
                        }
                        if (RewindHooks.consumeSelectorWakeup(sel)) {
                            return selectNowOutside(sel, action);
                        }
                        ready = selectTimedOutside(sel, action, 1L);
                        if (ready > 0) {
                            RewindHooks.consumeSelectorWakeup(sel);
                            return ready;
                        }
                        if (!sel.isOpen()) {
                            return ready;
                        }
                    }
                    if (aborted) {
                        checkAbortedFromOutside();
                    }
                    if (ready == 0 && !aborted && !finished && sel.isOpen()) {
                        RewindIoReactor.markReadySelectorChannelsDrifted(this, sel);
                    }
                }
                long remNs;
                if (timeoutMs > 0L) {
                    remNs = virtualDeadlineNs - getVirtualTimeNs();
                    if (remNs <= 0L) {
                        return 0;
                    }
                } else {
                    remNs = 0L;
                }
                boolean ok;
                try {
                    ok = awaitIoReadyImpl(
                            RewindIoReactor.SELECTORS_KEY,
                            selReady,
                            remNs,
                            "selector.select",
                            loc,
                            true,
                            waitState
                    );
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                    return 0;
                }
                if (aborted || finished || !sel.isOpen()) {
                    if (aborted && !finished) {
                        checkAbortedFromOutside();
                    }
                    return 0;
                }
                if (waitState.probeRequested) {
                    waitState.probeRequested = false;
                    boolean untracked = RewindIoReactor.hasUntrackedSelectorChannels(this, sel);
                    ready = untracked
                            ? selectTimedOutside(sel, action, 20L)
                            : selectNowOutside(sel, action);
                    if (ready > 0) {
                        RewindHooks.consumeSelectorWakeup(sel);
                        bumpIoRescueEpoch();
                        return ready;
                    }
                    if (!sel.isOpen()) {
                        bumpIoRescueEpoch();
                        return ready;
                    }
                    if (RewindHooks.consumeSelectorWakeup(sel)) {
                        bumpIoRescueEpoch();
                        return selectNowOutside(sel, action);
                    }
                    waitState.probedAtEpoch = currentIoRescueEpoch();
                    continue;
                }
                ready = selectNowOutside(sel, action);
                if (ready > 0) {
                    RewindHooks.consumeSelectorWakeup(sel);
                    return ready;
                }
                if (!sel.isOpen()) {
                    return ready;
                }
                if (RewindHooks.consumeSelectorWakeup(sel)) {
                    return selectNowOutside(sel, action);
                }
                if (!ok) {
                    return 0;
                }
            }
            if (aborted && !finished) {
                checkAbortedFromOutside();
            }
            return 0;
        } finally {
            RewindIoReactor.onSelectorWaitEnd(this);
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
            if (st == null) {
                st = exitedThreadMap.get(target);
            }
            if (st != null) {
                if (st.exited || st.status == ThreadStatus.EXITED) {
                    ThreadState me = threadMap.get(Thread.currentThread());
                    if (me != null && st.exitHb != null) {
                        me.hbClock = vcMerge(me.hbClock, st.exitHb);
                    }
                    return false;
                }
                return true;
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
        wakeCfWaiter(waiter, null);
    }

    public void wakeCfWaiter(Thread waiter, java.util.concurrent.CompletableFuture<?> cf) {
        if (!active || waiter == null) return;
        schedLock.lock();
        try {
            if (aborted || finished) return;
            ThreadState ts = threadMap.get(waiter);
            if (ts != null && !ts.exited && ts.status == ThreadStatus.BLOCKED
                    && "cf.wait".equals(ts.waitingForResource)
                    && (cf == null || ts.waitingCf == cf)) {
                ts.status = ThreadStatus.RUNNABLE;
                ts.hasTimeout = false;
                ts.waitingForResource = null;
                ts.waitingCf = null;
                ts.ioWaitKey = null;
                ts.ioReadyPredicate = null;
                ts.selectorWaitState = null;
                ts.tinyPollCount = 0;
                recordWakeupTargetLocked(ts);
                if (activeTid == ts.id) {
                    ts.turnCond.signal();
                }
                externalIoCond.signalAll();
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void wakeCfWaiters(List<Thread> waiters, java.util.concurrent.CompletableFuture<?> cf) {
        if (!active || waiters == null || waiters.isEmpty()) return;
        schedLock.lock();
        try {
            if (aborted || finished) return;
            List<ThreadState> woken = null;
            for (int i = 0; i < waiters.size(); i++) {
                Thread waiter = waiters.get(i);
                if (waiter == null) continue;
                ThreadState ts = threadMap.get(waiter);
                if (ts != null && !ts.exited && ts.status == ThreadStatus.BLOCKED
                        && "cf.wait".equals(ts.waitingForResource)
                        && (cf == null || ts.waitingCf == cf)) {
                    ts.status = ThreadStatus.RUNNABLE;
                    ts.hasTimeout = false;
                    ts.waitingForResource = null;
                    ts.waitingCf = null;
                    ts.ioWaitKey = null;
                    ts.ioReadyPredicate = null;
                    ts.selectorWaitState = null;
                    ts.tinyPollCount = 0;
                    if (woken == null) {
                        woken = new ArrayList<>(waiters.size());
                    }
                    woken.add(ts);
                    if (activeTid == ts.id) {
                        ts.turnCond.signal();
                    }
                }
            }
            if (woken != null) {
                if (woken.size() > 1) {
                    woken.sort((a, b) -> Integer.compare(a.id, b.id));
                }
                recordWakeupTargetsLocked(woken);
                externalIoCond.signalAll();
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void markHttpBridgeUsed() {
        httpBridgeUsed = true;
    }

    public boolean hasActiveHttpServers() {
        return active && hasActiveHttpServersFlag;
    }

    public void registerHttpServer(Object server) {
        if (!active || server == null) return;
        schedLock.lock();
        try {
            httpBridgeUsed = true;
            activeHttpServers.add(server);
            hasActiveHttpServersFlag = !activeHttpServers.isEmpty();
        } finally {
            schedLock.unlock();
        }
    }

    public void unregisterHttpServer(Object server) {
        if (server == null) return;
        schedLock.lock();
        try {
            activeHttpServers.remove(server);
            hasActiveHttpServersFlag = !activeHttpServers.isEmpty();
            externalIoCond.signalAll();
        } finally {
            schedLock.unlock();
        }
    }

    public boolean awaitHttpExchange(java.util.concurrent.atomic.AtomicLong enqueueSeq, long seenSeq, String loc) {
        if (!active) return false;
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return false;
            checkAbortedLocked();
            if (!httpBridgeWorkers.contains(me)) {
                httpBridgeWorkers.add(me);
            }
            if (enqueueSeq.get() != seenSeq || aborted || finished) {
                return false;
            }
            me.status = ThreadStatus.BLOCKED;
            me.hasTimeout = false;
            me.waitingForResource = "httpserver.accept";
            try {
                yieldPointLocked(me, EventKind.SYNC_BLOCK, "httpserver.accept", loc, "", "", ScheduleCodec.KIND_YIELD);
            } finally {
                me.waitingForResource = null;
            }
            return true;
        } finally {
            schedLock.unlock();
        }
    }

    public void recordHttpExchangeAcceptStep(String loc) {
        if (!active) return;
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) return;
            checkAbortedLocked();
            if (!httpBridgeWorkers.contains(me)) {
                httpBridgeWorkers.add(me);
            }
            yieldPointLocked(me, EventKind.SYNC_BLOCK, "httpserver.accept", loc, "", "", ScheduleCodec.KIND_YIELD);
        } finally {
            schedLock.unlock();
        }
    }

    public void onHttpExchangeEnqueued(Thread workerThread) {
        if (!active || workerThread == null) return;
        schedLock.lock();
        try {
            if (aborted || finished) return;
            ThreadState ts = threadMap.get(workerThread);
            if (ts != null && !ts.exited && ts.status == ThreadStatus.BLOCKED
                    && "httpserver.accept".equals(ts.waitingForResource)) {
                ts.status = ThreadStatus.RUNNABLE;
                ts.hasTimeout = false;
                ts.waitingForResource = null;
                ts.ioWaitKey = null;
                ts.ioReadyPredicate = null;
                ts.selectorWaitState = null;
                ts.tinyPollCount = 0;
                recordWakeupTargetLocked(ts);
                externalIoCond.signalAll();
                if (activeTid == ts.id) {
                    ts.turnCond.signal();
                }
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void onHttpExchangeStarted() {
        if (!active) return;
        schedLock.lock();
        try {
            if (!aborted && !finished) {
                FAST_SINGLE_THREAD = null;
                inFlightHttpExchanges++;
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void onHttpExchangeFinished() {
        if (!active) return;
        schedLock.lock();
        try {
            if (inFlightHttpExchanges > 0) {
                inFlightHttpExchanges--;
            }
            if (inFlightHttpExchanges == 0
                    && deferredHttpClientWaiters.isEmpty()
                    && hasBlockedExternalIoWaiterLocked()
                    && !aborted
                    && !finished) {
                long deadlineNs = System.nanoTime() + 200_000_000L;
                while (inFlightHttpExchanges == 0
                        && deferredHttpClientWaiters.isEmpty()
                        && hasBlockedExternalIoWaiterLocked()
                        && !aborted
                        && !finished) {
                    long remainingNs = deadlineNs - System.nanoTime();
                    if (remainingNs <= 0L) {
                        break;
                    }
                    try {
                        awaitSchedulerConditionNanos(externalIoCond, Math.min(remainingNs, 2_000_000L));
                    } catch (InterruptedException ignored) {
                        break;
                    }
                }
            }
            flushCooperativeHttpClientWaitersLocked();
        } finally {
            schedLock.unlock();
        }
    }

    private boolean hasBlockedExternalIoWaiterLocked() {
        for (ThreadState ts : threadsById.values()) {
            if (!ts.exited && ts.status == ThreadStatus.BLOCKED && "external.io".equals(ts.waitingForResource)) {
                return true;
            }
        }
        return false;
    }

    public void flushCooperativeHttpClientWaiters() {
        if (!active) return;
        schedLock.lock();
        try {
            flushCooperativeHttpClientWaitersLocked();
        } finally {
            schedLock.unlock();
        }
    }

    private void flushCooperativeHttpClientWaitersLocked() {
        if (inFlightHttpExchanges > 0) {
            return;
        }
        if (!deferredHttpClientWaiters.isEmpty()) {
            Iterator<ExternalIoWaiter> it = deferredHttpClientWaiters.iterator();
            while (it.hasNext()) {
                ExternalIoWaiter w = it.next();
                if (w.ioCompleted) {
                    it.remove();
                    wakeExternalIoWaiterLocked(w);
                }
            }
        }
        externalIoCond.signalAll();
    }

    private void wakeExternalIoWaiterLocked(ExternalIoWaiter w) {
        if (w == null || w.woken) {
            return;
        }
        w.woken = true;
        ThreadState ts = w.threadState;
        if (ts != null && !ts.exited && ts.status == ThreadStatus.BLOCKED
                && "external.io".equals(ts.waitingForResource)) {
            ts.status = ThreadStatus.RUNNABLE;
            ts.hasTimeout = false;
            ts.waitingForResource = null;
            ts.tinyPollCount = 0;
            recordWakeupTargetLocked(ts);
            externalIoCond.signalAll();
            if (activeTid == ts.id) {
                ts.turnCond.signal();
            }
        }
    }

    ExternalIoWaiter awaitCooperativeExternalIo(
            String op,
            String loc,
            java.util.function.Consumer<ExternalIoWaiter> startIoTask
    ) {
        if (!active) {
            return null;
        }
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null || me.clinitDepth > 0) {
                return null;
            }
            checkAbortedLocked();
            final ExternalIoWaiter waiter = new ExternalIoWaiter(me);
            me.status = ThreadStatus.BLOCKED;
            me.hasTimeout = false;
            me.waitingForResource = "external.io";
            FAST_SINGLE_THREAD = null;
            pendingExternalIoCount++;
            pendingExternalIoTasks.add(() -> startIoTask.accept(waiter));
            try {
                yieldPointLocked(me, EventKind.SYNC_BLOCK, op, loc, "", "", ScheduleCodec.KIND_YIELD);
            } finally {
                pendingExternalIoCount = Math.max(0, pendingExternalIoCount - 1);
                me.waitingForResource = null;
            }
            return waiter;
        } finally {
            schedLock.unlock();
        }
    }

    void completeCooperativeExternalIo(ExternalIoWaiter waiter) {
        if (waiter == null) return;
        schedLock.lock();
        try {
            if (!active || finished || aborted) {
                return;
            }
            waiter.ioCompleted = true;
            if (inFlightHttpExchanges > 0) {
                if (!deferredHttpClientWaiters.contains(waiter)) {
                    deferredHttpClientWaiters.add(waiter);
                }
            } else {
                wakeExternalIoWaiterLocked(waiter);
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void onAsyncHttpIoStarted() {
        if (!active) return;
        schedLock.lock();
        try {
            if (!aborted && !finished) {
                FAST_SINGLE_THREAD = null;
                pendingExternalIoCount++;
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void onAsyncHttpIoFinished() {
        schedLock.lock();
        try {
            pendingExternalIoCount = Math.max(0, pendingExternalIoCount - 1);
            externalIoCond.signalAll();
        } finally {
            schedLock.unlock();
        }
    }

    private boolean hasPendingExternalIoWaitersLocked() {
        return pendingExternalIoCount > 0 || inFlightHttpExchanges > 0;
    }

    private boolean allHttpBridgeWorkersParkedLocked() {
        for (int i = 0; i < httpBridgeWorkers.size(); i++) {
            ThreadState bw = httpBridgeWorkers.get(i);
            if (!bw.exited && bw.status == ThreadStatus.RUNNABLE) {
                return false;
            }
        }
        return true;
    }

    private void startPendingExternalIoTasksLocked() {
        if (pendingExternalIoTasks.isEmpty() || !allHttpBridgeWorkersParkedLocked()) {
            return;
        }
        List<Runnable> toStart = new ArrayList<>(pendingExternalIoTasks);
        pendingExternalIoTasks.clear();
        for (int i = 0; i < toStart.size(); i++) {
            toStart.get(i).run();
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
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (interruptible && consumeThreadInterruptedLocked(me)) {
                throw new InterruptedException();
            }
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
            long scaledTimeoutNs = (timed && timeoutNs > 0L) ? scaleDurationNsForSite(timeoutNs, loc) : timeoutNs;
            if (timed && timeoutNs > 0L && scaledTimeoutNs == 0L) {
                me.tinyPollCount = 0;
                yieldPointLocked(me, EventKind.STEP, "cf.await.expired", loc, "", "scale=0x", ScheduleCodec.KIND_YIELD);
                return cf.isDone();
            }
            if (timed && timeoutNs > 0L && shouldInjectTimeoutChaosLocked(me, "cf", loc)) {
                return false;
            }
            long deadline = (timed && scaledTimeoutNs != SCALE_NEVER)
                    ? satAdd(virtualTimeNs, scaledTimeoutNs)
                    : Long.MAX_VALUE;
            long outerDeadline = (timed && scaledTimeoutNs > 0L && scaledTimeoutNs <= 100_000L)
                    ? Long.MAX_VALUE
                    : deadline;
            boolean interruptedWhileWaiting = false;
            while (!cf.isDone()) {
                if (timed && scaledTimeoutNs != SCALE_NEVER && virtualTimeNs >= deadline) {
                    return false;
                }
                if (interruptible && consumeThreadInterruptedLocked(me)) {
                    throw new InterruptedException();
                }
                me.status = ThreadStatus.BLOCKED;
                me.interruptibleWait = interruptible;
                me.waitingForResource = "cf.wait";
                me.waitingCf = cf;
                if (timed) {
                    me.hasTimeout = true;
                    if (scaledTimeoutNs == SCALE_NEVER) {
                        me.tinyPollCount = 0;
                        me.wakeTimeNs = Math.max(satAdd(virtualTimeNs, 1L), satAdd(config.timeoutVirtualNs, 1L));
                    } else {
                        long rem = Math.max(1L, deadline - virtualTimeNs);
                        me.wakeTimeNs = computeTinyPollWakeTimeLocked(me, rem, outerDeadline);
                    }
                } else {
                    me.tinyPollCount = 0;
                }
                try {
                    yieldPointLocked(me, EventKind.SYNC_BLOCK, "cf.await", loc, "", "", ScheduleCodec.KIND_YIELD);
                } finally {
                    me.interruptibleWait = false;
                    me.hasTimeout = false;
                    me.waitingForResource = null;
                    me.waitingCf = null;
                }
                if (interruptible) {
                    if (consumeThreadInterruptedLocked(me)) {
                        throw new InterruptedException();
                    }
                } else if (Thread.interrupted()) {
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
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (interruptible && consumeThreadInterruptedLocked(me)) {
                throw new InterruptedException();
            }
            if (me == null) return future.isDone();
            checkAbortedLocked();
            if (future.isDone()) {
                return true;
            }
            if (timed && timeoutNs <= 0L) {
                yieldPointLocked(me, EventKind.STEP, "future.await.expired", loc, "", "", ScheduleCodec.KIND_YIELD);
                return future.isDone();
            }
            long scaledTimeoutNs = (timed && timeoutNs > 0L) ? scaleDurationNsForSite(timeoutNs, loc) : timeoutNs;
            if (timed && timeoutNs > 0L && scaledTimeoutNs == 0L) {
                me.tinyPollCount = 0;
                yieldPointLocked(me, EventKind.STEP, "future.await.expired", loc, "", "scale=0x", ScheduleCodec.KIND_YIELD);
                return future.isDone();
            }
            if (timed && timeoutNs > 0L && shouldInjectTimeoutChaosLocked(me, "future", loc)) {
                return false;
            }
            long deadline = (timed && scaledTimeoutNs != SCALE_NEVER)
                    ? satAdd(virtualTimeNs, scaledTimeoutNs)
                    : Long.MAX_VALUE;
            boolean interruptedWhileWaiting = false;
            while (!future.isDone()) {
                if (timed && scaledTimeoutNs != SCALE_NEVER && virtualTimeNs >= deadline) {
                    return false;
                }
                if (interruptible && consumeThreadInterruptedLocked(me)) {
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
                } else if ((timed && scaledTimeoutNs != SCALE_NEVER) || hasAnyTimedWaitersLocked()) {
                    long stepNs = (timed && scaledTimeoutNs != SCALE_NEVER)
                            ? Math.max(1L, deadline - virtualTimeNs)
                            : Long.MAX_VALUE;
                    if (hasAnyTimedWaitersLocked()) {
                        long untilWake = Math.max(1L, findMinWakeTimeLocked() - virtualTimeNs);
                        stepNs = Math.min(stepNs, untilWake);
                    }
                    me.status = ThreadStatus.BLOCKED;
                    me.interruptibleWait = interruptible;
                    me.waitingForResource = "future.wait";
                    me.hasTimeout = true;
                    if (timed && scaledTimeoutNs > 0L && scaledTimeoutNs <= 100_000L) {
                        me.wakeTimeNs = computeTinyPollWakeTimeLocked(me, stepNs, Long.MAX_VALUE);
                    } else if (stepNs < Long.MAX_VALUE) {
                        me.wakeTimeNs = computeTinyPollWakeTimeLocked(
                                me,
                                stepNs,
                                (timed && scaledTimeoutNs != SCALE_NEVER) ? deadline : Long.MAX_VALUE);
                    } else {
                        me.tinyPollCount = 0;
                        me.wakeTimeNs = Long.MAX_VALUE;
                    }
                    try {
                        yieldPointLocked(me, EventKind.SYNC_BLOCK, "future.await", loc, "", "", ScheduleCodec.KIND_YIELD);
                    } finally {
                        me.interruptibleWait = false;
                        me.hasTimeout = false;
                        me.waitingForResource = null;
                    }
                } else if (timed && scaledTimeoutNs == SCALE_NEVER) {
                    me.tinyPollCount = 0;
                    me.status = ThreadStatus.BLOCKED;
                    me.interruptibleWait = interruptible;
                    me.waitingForResource = "future.wait";
                    me.hasTimeout = true;
                    me.wakeTimeNs = Math.max(satAdd(virtualTimeNs, 1L), satAdd(config.timeoutVirtualNs, 1L));
                    try {
                        yieldPointLocked(me, EventKind.SYNC_BLOCK, "future.await", loc, "", "", ScheduleCodec.KIND_YIELD);
                    } finally {
                        me.interruptibleWait = false;
                        me.hasTimeout = false;
                        me.waitingForResource = null;
                    }
                } else {
                    me.tinyPollCount = 0;
                    me.status = ThreadStatus.BLOCKED;
                    me.interruptibleWait = interruptible;
                    me.waitingForResource = "future.wait";
                    me.hasTimeout = false;
                    try {
                        yieldPointLocked(me, EventKind.SYNC_BLOCK, "future.await", loc, "", "", ScheduleCodec.KIND_YIELD);
                    } finally {
                        me.interruptibleWait = false;
                        me.waitingForResource = null;
                    }
                }
                if (interruptible) {
                    if (consumeThreadInterruptedLocked(me)) {
                        throw new InterruptedException();
                    }
                } else if (Thread.interrupted()) {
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

    public float nextUserFloat() {
        if (!active) return (float) Math.random();
        schedLock.lock();
        try {
            int bits = (int) (userRng.nextU64() >>> 40);
            return bits * 0x1.0p-24f;
        } finally {
            schedLock.unlock();
        }
    }

    public double nextUserGaussian() {
        schedLock.lock();
        try {
            double v1;
            double v2;
            double s;
            do {
                v1 = 2.0 * ((userRng.nextU64() >>> 11) * 0x1.0p-53d) - 1.0;
                v2 = 2.0 * ((userRng.nextU64() >>> 11) * 0x1.0p-53d) - 1.0;
                s = v1 * v1 + v2 * v2;
            } while (s >= 1.0 || s == 0.0);
            double multiplier = StrictMath.sqrt(-2.0 * StrictMath.log(s) / s);
            return v1 * multiplier;
        } finally {
            schedLock.unlock();
        }
    }

    public int nextUserInt(int bound) {
        if (bound <= 0) {
            throw new IllegalArgumentException("bound must be positive");
        }
        schedLock.lock();
        try {
            return userRng.nextIntBound(bound);
        } finally {
            schedLock.unlock();
        }
    }

    public int nextUserIntRange(int origin, int bound) {
        if (origin >= bound) {
            throw new IllegalArgumentException("bound must be greater than origin");
        }
        schedLock.lock();
        try {
            return userRng.nextIntRange(origin, bound);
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
        if (bound <= 0L) {
            throw new IllegalArgumentException("bound must be positive");
        }
        schedLock.lock();
        try {
            return userRng.nextBound(bound);
        } finally {
            schedLock.unlock();
        }
    }

    public long nextUserLongRange(long origin, long bound) {
        if (origin >= bound) {
            throw new IllegalArgumentException("bound must be greater than origin");
        }
        schedLock.lock();
        try {
            return userRng.nextLongRange(origin, bound);
        } finally {
            schedLock.unlock();
        }
    }

    public void nextUserBytes(byte[] bytes) {
        if (bytes == null) {
            throw new NullPointerException();
        }
        schedLock.lock();
        try {
            for (int i = 0; i < bytes.length; ) {
                long rnd = userRng.nextU64();
                for (int n = Math.min(bytes.length - i, 8); n > 0; n--) {
                    bytes[i++] = (byte) rnd;
                    rnd >>= 8;
                }
            }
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

    /** Returns the deterministic identity hash already assigned to {@code obj}, or 0 if not yet assigned. */
    public int peekIdentityHashCode(Object obj) {
        if (obj == null || !active) return 0;
        schedLock.lock();
        try {
            Integer existing = identityHashes.get(obj);
            return existing != null ? existing.intValue() : 0;
        } finally {
            schedLock.unlock();
        }
    }

    /** Returns the current managed thread's own HB clock epoch (0 if unmanaged/inactive). */
    public long currentThreadHbEpoch() {
        if (!active) return 0L;
        schedLock.lock();
        try {
            if (!active) return 0L;
            ThreadState me = threadMap.get(Thread.currentThread());
            return (me == null || me.exited) ? 0L : vcGet(me.hbClock, me.id);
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
                : Paths.get("").toAbsolutePath();
        addAllowedRoot(projectRoot);
        addAllowedRoot(Paths.get("").toAbsolutePath());
        if (config.runDir != null) {
            addAllowedRoot(config.runDir);
        }
        String tmpDir = System.getProperty("java.io.tmpdir");
        if (!RewindCompat.isBlank(tmpDir)) {
            addAllowedRoot(Paths.get(tmpDir));
        }
        addAllowedRoot(Paths.get("/tmp"));
        addAllowedRoot(Paths.get("/private/tmp"));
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
            resolvedBase = abs.getRoot() != null ? abs.getRoot() : Paths.get("/");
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
            if (ts == null) {
                ts = exitedThreadMap.get(t);
            }
            return ts != null && ts.exited;
        } finally {
            schedLock.unlock();
        }
    }

    /** True when t is a live managed thread inside its outermost (scheduler-started) body frame. */
    boolean isInOutermostManagedBody(Thread t) {
        if (!active || t == null) return false;
        schedLock.lock();
        try {
            ThreadState ts = threadMap.get(t);
            return ts != null && !ts.exited && ts.bodyDepth == 1 && !aborted && !finished;
        } finally {
            schedLock.unlock();
        }
    }

    boolean isThreadWaitingInScheduler(Thread t) {
        if (t == null) return false;
        schedLock.lock();
        try {
            ThreadState ts = threadMap.get(t);
            return ts != null && ts.waitingInScheduler;
        } finally {
            schedLock.unlock();
        }
    }

    void collectLiveNonDaemonManagedThreads(Map<Long, String> out) {
        schedLock.lock();
        try {
            for (ThreadState ts : threadsById.values()) {
                if (!ts.exited
                        && ts.javaThread != null
                        && ts.javaThread.isAlive()
                        && !(ts.javaThread instanceof RewindThread && ((RewindThread) ts.javaThread).isExiting())
                        && !ts.javaThread.isDaemon()) {
                    String name = ts.javaThread.getName();
                    if (!isRewindInternalBypassThread(ts.javaThread)
                            && !isJvmInternalThreadObj(ts.javaThread)
                            && !RewindExecutor.isIdleWorker(ts.javaThread)
                            && !RewindAsyncBoundary.isIdleExternalWorker(ts.javaThread)
                            && !ts.idleInExternalPool) {
                        out.putIfAbsent(RewindHooks.realThreadId(ts.javaThread), name != null ? name : "");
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
        SocketAddress logicalAddr = networkBoundary != null ? networkBoundary.toLogicalEndpoint(addr) : addr;
        int logicalPort = networkBoundary != null ? networkBoundary.toLogicalPort(port) : port;
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            String tid = me != null ? me.tid : "T" + activeTid;
            checkAbortedLocked();
            String detail = "addr=" + logicalAddr + " hardcoded_port=" + logicalPort;
            emitEventLocked(step, tid, EventKind.EXTERNAL_IO, "socket.bind",
                    loc != null ? loc : "", "net", detail);
            if (config.failOnExternalIo) {
                throw new IOException("rewind: unexpected external network I/O hardcoded bind port "
                        + logicalPort + " at " + loc + " (" + logicalAddr + ")");
            }
        } finally {
            schedLock.unlock();
        }
    }

    private static boolean isLoopbackHost(String host) {
        if (host == null || host.isEmpty()) {
            return false;
        }
        String low = host.trim().toLowerCase(Locale.ROOT);
        return "localhost".equals(low)
                || "127.0.0.1".equals(low)
                || "::1".equals(low)
                || "0:0:0:0:0:0:0:1".equals(low)
                || "[::1]".equals(low);
    }

    public void registerServerSocketChannelForLeakCheck(ServerSocketChannel channel, String loc) {
        if (channel == null || !active || (!config.checkResourceLeaks && !config.detectPortLeaks)) {
            return;
        }
        int localPort = -1;
        try {
            SocketAddress local = channel.getLocalAddress();
            if (local instanceof InetSocketAddress) {
                localPort = ((InetSocketAddress) local).getPort();
            }
        } catch (Throwable ignored) {
        }
        schedLock.lock();
        try {
            if (active && !finished && (config.checkResourceLeaks || config.detectPortLeaks)) {
                boolean alreadyTracked = false;
                for (TrackedServerSocketChannel tc : trackedServerSocketChannels) {
                    if (tc.ref.get() == channel) {
                        alreadyTracked = true;
                        break;
                    }
                }
                if (!alreadyTracked) {
                    trackedServerSocketChannels.add(new TrackedServerSocketChannel(channel, loc));
                }
                if (localPort > 0) {
                    boundPorts.add(localPort);
                    ownedPortCache.put(localPort, Boolean.TRUE);
                    if (networkBoundary != null && networkBoundary.isPortIsolationActive()) {
                        int logicalPort = networkBoundary.toLogicalPort(localPort);
                        if (logicalPort > 0 && logicalPort != localPort) {
                            boundPorts.add(logicalPort);
                            ownedPortCache.put(logicalPort, Boolean.TRUE);
                        }
                    }
                }
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void onPortBind(Object sockOrChannel, SocketAddress addr, int port, String loc) {
        if (!active || (!config.detectPortLeaks && manifest == null)) {
            return;
        }
        boolean isolationActive = networkBoundary != null && networkBoundary.isPortIsolationActive();
        SocketAddress logicalAddr = isolationActive ? networkBoundary.toLogicalEndpoint(addr) : addr;
        String host = "";
        int physicalPort = 0;
        if (addr instanceof InetSocketAddress) {
            InetSocketAddress isa = (InetSocketAddress) addr;
            physicalPort = isa.getPort();
            host = isa.getHostString() != null ? isa.getHostString() : "";
        }
        if (physicalPort <= 0 && sockOrChannel instanceof ServerSocket) {
            int lp = ((ServerSocket) sockOrChannel).getLocalPort();
            if (lp > 0) {
                physicalPort = lp;
            }
        } else if (physicalPort <= 0 && sockOrChannel instanceof ServerSocketChannel) {
            try {
                SocketAddress local = ((ServerSocketChannel) sockOrChannel).getLocalAddress();
                if (local instanceof InetSocketAddress) {
                    int lp = ((InetSocketAddress) local).getPort();
                    if (lp > 0) {
                        physicalPort = lp;
                    }
                    if (host.isEmpty() && ((InetSocketAddress) local).getHostString() != null) {
                        host = ((InetSocketAddress) local).getHostString();
                    }
                }
            } catch (Throwable ignored) {
            }
        }
        if (logicalAddr instanceof InetSocketAddress) {
            String lh = ((InetSocketAddress) logicalAddr).getHostString();
            if (lh != null && !lh.isEmpty()) {
                host = lh;
            }
        }
        int resolvedPort = port > 0 ? port : physicalPort;
        int logicalPort = isolationActive && resolvedPort > 0
                ? networkBoundary.toLogicalPort(resolvedPort)
                : resolvedPort;

        schedLock.lock();
        try {
            if (!active || finished) {
                return;
            }
            if (sockOrChannel instanceof ServerSocket) {
                ServerSocket ss = (ServerSocket) sockOrChannel;
                boolean found = false;
                for (TrackedServerSocket ts : trackedServerSockets) {
                    if (ts.ref.get() == ss) {
                        found = true;
                        break;
                    }
                }
                if (!found) {
                    trackedServerSockets.add(new TrackedServerSocket(ss, loc));
                }
            } else if (sockOrChannel instanceof ServerSocketChannel) {
                ServerSocketChannel ch = (ServerSocketChannel) sockOrChannel;
                boolean found = false;
                for (TrackedServerSocketChannel tc : trackedServerSocketChannels) {
                    if (tc.ref.get() == ch) {
                        found = true;
                        break;
                    }
                }
                if (!found) {
                    trackedServerSocketChannels.add(new TrackedServerSocketChannel(ch, loc));
                }
            }

            if (physicalPort > 0) {
                boundPorts.add(physicalPort);
                ownedPortCache.put(physicalPort, Boolean.TRUE);
            }
            if (resolvedPort > 0) {
                boundPorts.add(resolvedPort);
                ownedPortCache.put(resolvedPort, Boolean.TRUE);
            }
            if (logicalPort > 0) {
                boundPorts.add(logicalPort);
                ownedPortCache.put(logicalPort, Boolean.TRUE);
            }
            if (manifest != null) {
                manifest.recordNetworkEndpoint(host, logicalPort > 0 ? logicalPort : null, "bind", true);
            }
            if (config.detectPortLeaks && port > 0) {
                ThreadState me = threadMap.get(Thread.currentThread());
                String tid = me != null ? me.tid : "T" + activeTid;
                String safeLoc = loc != null ? loc : "";
                int reportedPort = isolationActive
                        ? networkBoundary.toLogicalPort(port > 0 ? port : resolvedPort)
                        : port;
                String detail = "port=" + reportedPort + (logicalAddr != null ? " addr=" + logicalAddr : "");
                emitEventLocked(step, tid, EventKind.STEP, "diag.port_leak", safeLoc, "hardcoded_bind", detail);
                recordedPortLeakIssues.add(new ResourceLeakRecord(
                        safeLoc,
                        "hardcoded_bind",
                        "hardcoded bind port=" + reportedPort + (safeLoc.isEmpty() ? "" : " at " + safeLoc)));
            }
        } finally {
            schedLock.unlock();
        }
    }

    private boolean isLoopbackListenerOwned(String host, int port) {
        if (port <= 0) {
            return false;
        }
        if (networkBoundary != null && networkBoundary.isOwnedPhysicalOrLogicalPort(port)) {
            return true;
        }
        Set<Long> childPids = new LinkedHashSet<>();
        long selfPid = RewindProcessSupport.currentPid();
        schedLock.lock();
        try {
            for (TrackedServerSocket ts : trackedServerSockets) {
                ServerSocket sock = ts.ref.get();
                if (sock != null && !sock.isClosed() && sock.getLocalPort() == port) {
                    return true;
                }
            }
            for (TrackedServerSocketChannel tc : trackedServerSocketChannels) {
                ServerSocketChannel ch = tc.ref.get();
                if (ch != null && ch.isOpen()) {
                    try {
                        SocketAddress local = ch.getLocalAddress();
                        if (local instanceof InetSocketAddress && ((InetSocketAddress) local).getPort() == port) {
                            return true;
                        }
                    } catch (Throwable ignored) {
                    }
                }
            }
            if (boundPorts.contains(port)) {
                return true;
            }
            Boolean cached = ownedPortCache.get(port);
            if (cached != null) {
                return cached;
            }
            for (TrackedProcess tp : trackedProcesses) {
                RewindProcessSupport.collectAliveDescendantPids(tp.process, childPids);
            }
        } finally {
            schedLock.unlock();
        }

        RewindProcessSupport.collectCurrentAliveDescendantPids(childPids);

        boolean owned = false;
        if (!childPids.isEmpty() || selfPid > 0L) {
            Process proc = null;
            try {
                ProcessBuilder pb = new ProcessBuilder(
                        "lsof", "-nP", "-iTCP:" + port, "-sTCP:LISTEN", "-F", "p");
                pb.redirectErrorStream(true);
                proc = pb.start();
                try (BufferedReader reader = new BufferedReader(
                        new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {
                    String line;
                    while ((line = reader.readLine()) != null) {
                        if (line.length() > 1 && line.charAt(0) == 'p') {
                            try {
                                long pid = Long.parseLong(line.substring(1).trim());
                                if (pid == selfPid || childPids.contains(pid)) {
                                    owned = true;
                                    break;
                                }
                            } catch (NumberFormatException ignored) {
                            }
                        }
                    }
                }
                proc.waitFor(2L, TimeUnit.SECONDS);
            } catch (Throwable ignored) {
            } finally {
                if (proc != null && proc.isAlive()) {
                    proc.destroyForcibly();
                }
            }
        }

        schedLock.lock();
        try {
            ownedPortCache.put(port, owned);
        } finally {
            schedLock.unlock();
        }
        return owned;
    }

    public void onSocketConnectAudit(SocketAddress endpoint, String loc) {
        if (!active || (!config.detectPortLeaks && manifest == null) || endpoint == null) {
            return;
        }
        SocketAddress logicalEndpoint = networkBoundary != null
                ? networkBoundary.toLogicalEndpoint(endpoint)
                : endpoint;
        if (!(logicalEndpoint instanceof InetSocketAddress)) {
            return;
        }
        InetSocketAddress isa = (InetSocketAddress) logicalEndpoint;
        String host = isa.getHostString() != null ? isa.getHostString() : "";
        int logicalPort = isa.getPort();
        int rawPort = (endpoint instanceof InetSocketAddress) ? ((InetSocketAddress) endpoint).getPort() : logicalPort;
        InetAddress addr = isa.getAddress();
        boolean isLoopback = (addr != null && addr.isLoopbackAddress()) || isLoopbackHost(host);
        boolean owned = isLoopback && logicalPort > 0
                && ((networkBoundary != null && (networkBoundary.isOwnedPhysicalOrLogicalPort(rawPort)
                        || networkBoundary.isOwnedPhysicalOrLogicalPort(logicalPort)))
                    || isLoopbackListenerOwned(host, rawPort > 0 ? rawPort : logicalPort));

        schedLock.lock();
        try {
            if (!active || finished) {
                return;
            }
            if (manifest != null) {
                manifest.recordNetworkEndpoint(host, logicalPort > 0 ? logicalPort : null, "connect", owned);
            }
            if (config.detectPortLeaks && isLoopback && logicalPort > 0 && !owned) {
                ThreadState me = threadMap.get(Thread.currentThread());
                String tid = me != null ? me.tid : "T" + activeTid;
                String safeLoc = loc != null ? loc : "";
                String detail = "host=" + host + " port=" + logicalPort;
                emitEventLocked(step, tid, EventKind.STEP, "diag.port_leak", safeLoc,
                        "external_loopback_listener", detail);
                recordedPortLeakIssues.add(new ResourceLeakRecord(
                        safeLoc,
                        "external_loopback_listener",
                        "connect to external loopback listener " + host + ":" + logicalPort));
            }
        } finally {
            schedLock.unlock();
        }
    }

    public <T> void shuffleCollection(List<T> items, String typeName, String loc) {
        if (!active || !config.collectionShuffle || items == null || items.size() <= 1) {
            return;
        }
        schedLock.lock();
        try {
            if (!active || !config.collectionShuffle || finished || aborted) {
                return;
            }
            for (int i = items.size() - 1; i > 0; i--) {
                int j = collectionRng.nextIntBound(i + 1);
                if (i != j) {
                    Collections.swap(items, i, j);
                }
            }
            ThreadState me = threadMap.get(Thread.currentThread());
            String tid = me != null ? me.tid : "T" + activeTid;
            emitEventLocked(step, tid, EventKind.RANDOM, "collection.shuffle",
                    loc != null ? loc : "",
                    typeName != null ? typeName : "",
                    "count=" + items.size());
        } finally {
            schedLock.unlock();
        }
    }

    public void shuffleCompletionCallbacks(List<Runnable> callbacks) {
        if (!active || callbacks == null || callbacks.size() <= 1) {
            return;
        }
        schedLock.lock();
        try {
            if (!active || finished || aborted || completionRng == null) {
                return;
            }
            for (int i = callbacks.size() - 1; i > 0; i--) {
                int j = completionRng.nextIntBound(i + 1);
                if (i != j) {
                    Collections.swap(callbacks, i, j);
                }
            }
        } finally {
            schedLock.unlock();
        }
    }

    public int nextCompletionIntBound(int bound) {
        if (!active || bound <= 1) {
            return 0;
        }
        schedLock.lock();
        try {
            if (!active || completionRng == null) {
                return 0;
            }
            return completionRng.nextIntBound(bound);
        } finally {
            schedLock.unlock();
        }
    }

    public void recordClockReadForFragileAndManifest(String api, long val, boolean isNano, boolean isMillis) {
        if (!active) {
            return;
        }
        if (manifest != null) {
            manifest.recordClockRead(api);
        }
        if (!config.detectFragileAsserts) {
            return;
        }
        schedLock.lock();
        try {
            if (!active || finished || !config.detectFragileAsserts) {
                return;
            }
            ThreadState me = threadMap.get(Thread.currentThread());
            if (me == null) {
                return;
            }
            if (isNano) {
                if (me.hasNanoRead) {
                    long delta = val - me.lastNanoRead;
                    if (delta > 0L) {
                        me.recentClockDeltas[me.recentClockDeltaCursor] = delta;
                        me.recentClockDeltaCursor = (me.recentClockDeltaCursor + 1) & 7;
                    }
                }
                me.lastNanoRead = val;
                me.hasNanoRead = true;
            }
            if (isMillis) {
                if (me.hasMillisRead) {
                    long delta = val - me.lastMillisRead;
                    if (delta > 0L) {
                        me.recentClockDeltas[me.recentClockDeltaCursor] = delta;
                        me.recentClockDeltaCursor = (me.recentClockDeltaCursor + 1) & 7;
                    }
                }
                me.lastMillisRead = val;
                me.hasMillisRead = true;
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void recordFragileTimingCompare(long lhs, long rhs, String loc) {
        if (!active || !config.detectFragileAsserts || lhs <= 0L || rhs <= 0L) {
            return;
        }
        long max = Math.max(lhs, rhs);
        long diff = Math.abs(lhs - rhs);
        if (diff > (max - 1L) / 10L) {
            return;
        }
        schedLock.lock();
        try {
            if (!active || finished || !config.detectFragileAsserts) {
                return;
            }
            ThreadState me = threadMap.get(Thread.currentThread());
            if (me == null) {
                return;
            }
            boolean matchesDelta = false;
            for (int i = 0; i < me.recentClockDeltas.length; i++) {
                long d = me.recentClockDeltas[i];
                if (d > 0L && (d == lhs || d == rhs)) {
                    matchesDelta = true;
                    break;
                }
            }
            if (!matchesDelta) {
                return;
            }
            String safeLoc = loc != null ? loc : "";
            if (!fragileAsserts.containsKey(safeLoc)) {
                fragileAsserts.put(safeLoc, "margin_lt_10pct lhs=" + lhs + " rhs=" + rhs + " diff=" + diff);
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void recordMtimeReadAfterJump(long mtimeMs, String loc) {
        if (!active || !virtualClockJumped || mtimeMs <= 0L) {
            return;
        }
        schedLock.lock();
        try {
            if (!active || finished || aborted || !virtualClockJumped) {
                return;
            }
            String safeLoc = loc != null ? loc : "";
            if (reportedMtimeDriftLocs.add(safeLoc)) {
                ThreadState me = threadMap.get(Thread.currentThread());
                String tid = me != null ? me.tid : "T" + activeTid;
                String detail = "native_mtime_vs_virtual_clock mtimeMs=" + mtimeMs
                        + " virtualTimeNs=" + virtualTimeNs
                        + " wallClockSkewNs=" + wallClockSkewNs;
                emitEventLocked(step, tid, EventKind.STEP, "diag.mtime_drift", safeLoc, "mtime", detail);
                System.err.println("[rewind] WARNING mtime drift at "
                        + (safeLoc.isEmpty() ? "<unknown>" : safeLoc) + ": " + detail);
            }
        } finally {
            schedLock.unlock();
        }
    }

    public RewindStaticMutationTracker.Snapshot getSessionStaticSnapshot() {
        return sessionStaticSnapshot;
    }

    public void setSessionStaticSnapshot(RewindStaticMutationTracker.Snapshot snapshot) {
        this.sessionStaticSnapshot = snapshot;
    }

    public void recordStaticMutation(String testId, List<String> mutations) {
        if (!active || mutations == null || mutations.isEmpty()) {
            return;
        }
        schedLock.lock();
        try {
            if (!active) {
                return;
            }
            recordStaticMutationLocked(testId, mutations, null);
        } finally {
            schedLock.unlock();
        }
    }

    private void recordStaticMutationLocked(String testId, List<String> mutations, Throwable testFailure) {
        if (mutations == null || mutations.isEmpty()) {
            return;
        }
        String res = (testId != null && !testId.isEmpty())
                ? testId
                : (config.currentTestId != null && !config.currentTestId.isEmpty() ? config.currentTestId : "session");
        int limit = Math.min(mutations.size(), 5);
        StringBuilder summary = new StringBuilder();
        for (int i = 0; i < limit; i++) {
            if (i > 0) summary.append("; ");
            summary.append(mutations.get(i));
        }
        if (mutations.size() > limit) {
            summary.append(" (+").append(mutations.size() - limit).append(" more)");
        }
        String detail = RewindStaticMutationTracker.normalizeMutationDetail(summary.toString());
        emitEventLocked(step, "T0", EventKind.STEP, "diag.static_mutation", "", res, detail);
        if (abortFailure == null && testFailure == null) {
            FailureInfo info = new FailureInfo();
            info.kind = "static_mutation";
            info.message = "static mutation detected: " + detail;
            info.step = step;
            info.thread = "T0";
            abortStatus = "fail";
            abortFailure = info;
        }
    }

    public void setCurrentTestId(String testId) {
        schedLock.lock();
        try {
            config.currentTestId = testId;
        } finally {
            schedLock.unlock();
        }
    }

    public void setTargetName(String targetName) {
        schedLock.lock();
        try {
            this.targetName = targetName;
        } finally {
            schedLock.unlock();
        }
    }

    public String getTargetName() {
        schedLock.lock();
        try {
            return this.targetName != null ? this.targetName : config.targetName;
        } finally {
            schedLock.unlock();
        }
    }

    public void markTargetLaunch(String target) {
        schedLock.lock();
        try {
            commitPendingLeaseLocked(activeThreadState);
            if (active && !finished) {
                if (target != null && !target.isEmpty() && (this.targetName == null || this.targetName.isEmpty())) {
                    this.targetName = target;
                }
                emitEventLocked(
                        step,
                        "T0",
                        EventKind.STEP,
                        "TARGET_LAUNCH",
                        "",
                        target != null ? target : "",
                        ""
                );
                flushEventLogEagerlyLocked();
            }
        } finally {
            schedLock.unlock();
        }
    }

    /** System property RewindAgent.premain sets (to the cause) when installation failed. */
    public static final String AGENT_DISABLED_PROPERTY = "rewind.agent.disabled";

    static {
        RewindInstrumentationCoverage.setPhaseSource(new java.util.concurrent.Callable<String>() {
            @Override
            public String call() {
                return coveragePhase();
            }
        });
    }

    /** Session phase for the instrumentation coverage ledger: pre_session, setup or target. */
    static String coveragePhase() {
        RewindScheduler sched = currentInstance;
        if (sched == null || !active) {
            return "pre_session";
        }
        return sched.targetReached ? "target" : "setup";
    }

    public static void recordClassTransformEvent(String className, Throwable error) {
        RewindScheduler sched = currentInstance;
        if (sched == null || !active) {
            return;
        }
        if (error != null) {
            System.err.println("Rewind class transform failed for " + className + ": " + error);
            sched.recordClassTransformEventInternal(className, error);
        }
    }

    private void recordClassTransformEventInternal(String className, Throwable error) {
        schedLock.lock();
        try {
            if (!active || finished) {
                return;
            }
            String safeClass = className != null ? className : "";
            if (!targetReached) recordFirstBlockerLocked("class_transform", safeClass, error);
        } finally {
            schedLock.unlock();
        }
    }

    public void markClassInitStart(String className) {
        schedLock.lock();
        try {
            commitPendingLeaseLocked(activeThreadState);
            if (active && !finished) {
                emitEventLocked(
                        step,
                        currentTidLocked(),
                        EventKind.STEP,
                        "CLASS_INIT_START",
                        "",
                        className != null ? className : "",
                        ""
                );
                flushEventLogEagerlyLocked();
            }
        } finally {
            schedLock.unlock();
        }
    }

    public void markClassInitFail(String className, Throwable error) {
        schedLock.lock();
        try {
            commitPendingLeaseLocked(activeThreadState);
            if (active && !finished) {
                String safeClass = className != null ? className : "";
                emitEventLocked(
                        step,
                        currentTidLocked(),
                        EventKind.STEP,
                        "CLASS_INIT_FAIL",
                        "",
                        safeClass,
                        error != null ? error.toString() : ""
                );
                recordFirstBlockerLocked("class_init", safeClass, error);
                materializeAndFlushEventLogLocked();
            }
        } finally {
            schedLock.unlock();
        }
    }

    public boolean markTargetStart(String name, String targetKind) {
        schedLock.lock();
        try {
            commitPendingLeaseLocked(activeThreadState);
            this.targetReached = true;
            this.targetEntry = true;
            if (name != null && !name.isEmpty()) {
                this.targetName = name;
            }
            if (!this.targetStartEmitted && active && !finished) {
                this.targetStartEmitted = true;
                emitEventLocked(
                        step,
                        "T0",
                        EventKind.STEP,
                        "TARGET_START",
                        "",
                        this.targetName != null ? this.targetName : "",
                        (targetKind != null && !targetKind.isEmpty()) ? ("targetKind=" + targetKind) : ""
                );
                flushEventLogEagerlyLocked();
                if (!snapshotTargetStartEmitted) {
                    snapshotTargetStartEmitted = true;
                    signalSnapshotReadyLocked(step);
                    lastStepWallNs = System.nanoTime();
                }
                return true;
            }
            return false;
        } finally {
            schedLock.unlock();
        }
    }

    public void markAssertionEntry(String testId, Throwable t) {
        schedLock.lock();
        try {
            commitPendingLeaseLocked(activeThreadState);
            if (!active || finished) {
                return;
            }
            this.assertionEntry = true;
            emitEventLocked(
                    step,
                    currentTidLocked(),
                    EventKind.STEP,
                    "ASSERTION_ENTRY",
                    "",
                    testId != null ? testId : "",
                    t != null ? t.getClass().getName() : ""
            );
            flushEventLogEagerlyLocked();
        } finally {
            schedLock.unlock();
        }
    }

    public void markCausalBoundary(String reason) {
        schedLock.lock();
        try {
            commitPendingLeaseLocked(activeThreadState);
            if (active && !finished) {
                markCausalBoundaryLocked(reason);
            }
        } finally {
            schedLock.unlock();
        }
    }

    private void markCausalBoundaryLocked(String reason) {
        if (!this.causalBoundaryReached) {
            this.causalBoundaryReached = true;
            emitEventLocked(
                    step,
                    currentTidLocked(),
                    EventKind.STEP,
                    "CAUSAL_BOUNDARY",
                    "",
                    reason != null ? reason : "",
                    ""
            );
        }
    }

    public void recordFirstBlocker(String phase, String className, Throwable error) {
        schedLock.lock();
        try {
            recordFirstBlockerLocked(phase, className, error);
        } finally {
            schedLock.unlock();
        }
    }

    private void recordFirstBlockerLocked(String phase, String className, Throwable error) {
        if (this.firstBlocker != null) {
            return;
        }
        FirstBlockerInfo info = new FirstBlockerInfo();
        info.phase = phase != null ? phase : "setup";
        info.className = className;
        if (error != null) {
            info.exceptionType = error.getClass().getName();
            info.message = error.getMessage() != null ? error.getMessage() : error.toString();
            info.stackTop = formatFirstFrame(error);
        }
        if (info.message != null) info.message = info.message.replaceAll("@[0-9a-fA-F]+", "@...");
        if (info.className != null) info.className = info.className.replaceAll("@[0-9a-fA-F]+", "@...");
        this.firstBlocker = info;
        // Class loading depends on JVM warmup. Keep diagnostics outside the replay hash.
        if ("class_transform".equals(phase)) return;
        String detail = (info.className != null && !info.className.isEmpty() ? info.className + ": " : "")
                + (info.exceptionType != null ? info.exceptionType : "")
                + (info.message != null && !info.message.isEmpty() ? ": " + info.message : "");
        emitEventLocked(
                step,
                currentTidLocked(),
                EventKind.STEP,
                "FIRST_BLOCKER",
                info.stackTop != null ? info.stackTop : "",
                info.phase,
                detail
        );
        materializeAndFlushEventLogLocked();
    }

    private void recordFirstBlockerFromAbortLocked() {
        if (this.firstBlocker != null || this.abortFailure == null) {
            return;
        }
        FirstBlockerInfo fb = new FirstBlockerInfo();
        fb.phase = this.targetReached ? "target" : "setup";
        fb.className = this.targetName;
        fb.exceptionType = abortFailure.kind;
        fb.message = abortFailure.message;
        if (abortFailure.locFunction != null && !abortFailure.locFunction.isEmpty()) {
            fb.stackTop = abortFailure.locFunction
                    + (abortFailure.locLine != null ? (":" + abortFailure.locLine) : "");
        }
        this.firstBlocker = fb;
        String detail = (fb.exceptionType != null ? fb.exceptionType : "")
                + (fb.message != null && !fb.message.isEmpty() ? ": " + fb.message : "");
        emitEventLocked(
                step,
                "T0", // F-RTSOUND-20: a session-end record, whichever thread (T0 or the abort finalizer) ends it
                EventKind.STEP,
                "FIRST_BLOCKER",
                fb.stackTop != null ? fb.stackTop : "",
                fb.phase,
                detail
        );
        materializeAndFlushEventLogLocked();
    }

    private String currentTidLocked() {
        ThreadState cur = threadMap.get(Thread.currentThread());
        return cur != null ? cur.tid : ("T" + activeTid);
    }

    private void flushEventLogEagerlyLocked() {
        if (eventLog != null) {
            eventLog.flushIfOpen();
        }
    }

    private void materializeAndFlushEventLogLocked() {
        if (eventLog != null) {
            try {
                eventLog.materializeIfDeferred();
            } catch (IOException e) {
                noteArtifactErrorLocked("events.jsonl", e);
            }
            eventLog.flushIfOpen();
        }
    }

    public void markTargetEnd(String name, boolean success) {
        schedLock.lock();
        try {
            commitPendingLeaseLocked(activeThreadState);
            if (this.targetStartEmitted && !this.targetEndEmitted && active && !finished) {
                this.targetEndEmitted = true;
                String resolvedName = (name != null && !name.isEmpty())
                        ? name
                        : (this.targetName != null ? this.targetName : "");
                emitEventLocked(
                        step,
                        "T0",
                        EventKind.STEP,
                        "TARGET_END",
                        "",
                        resolvedName,
                        success ? "outcome=ok" : "outcome=error"
                );
            }
        } finally {
            schedLock.unlock();
        }
    }

    public static SessionResult harnessErrorResult(
            Path runDir,
            String targetName,
            String conflictCause,
            String message,
            int exitCode
    ) {
        SessionResult r = new SessionResult();
        r.status = "harness_error";
        r.exitCode = exitCode;
        r.steps = 0L;
        r.virtualTimeNs = 0L;
        r.eventCount = 0L;
        r.eventHash = "";
        r.runDir = runDir;
        r.replayable = true;
        r.agentProtocolVersion = 1;
        r.targetReached = false;
        r.targetName = targetName;
        r.conflictCause = conflictCause;
        FailureInfo f = new FailureInfo();
        f.kind = conflictCause;
        f.message = message != null ? message : conflictCause;
        f.thread = "T0";
        r.failure = f;
        return r;
    }

    private void checkTempCollisionForManifestLocked(
            Path path,
            String op,
            String loc,
            String scopeId,
            String processScope
    ) {
        String sessionCollision = sessionTempTracker.recordAccess(scopeId, path, op, config.runDir);
        if (sessionCollision != null) {
            if (manifest != null) {
                manifest.recordTempCollision(sessionCollision);
            }
            if (active && !finished && reportedTempCollisions.add(sessionCollision)) {
                ThreadState me = threadMap.get(Thread.currentThread());
                String tid = me != null ? me.tid : "T" + activeTid;
                emitEventLocked(step, tid, EventKind.STEP, "diag.temp_collision",
                        loc != null ? loc : "", "temp_collision", sessionCollision);
            }
        }
        String procCollision = RewindManifestRecorder.PROCESS_TEMP_TRACKER.recordAccess(
                processScope, path, op, config.runDir);
        if (procCollision != null && manifest != null) {
            manifest.recordTempCollision(procCollision);
        }
    }

    public void recordFileReadForManifest(Path path, String loc) {
        if (!active || path == null || manifest == null) {
            return;
        }
        manifest.recordFileRead(path);
        boolean undeclared = manifest.hasDeclaredTestInputs() && !manifest.isDeclaredTestInput(path);
        String scopeId = (config.currentTestId != null && !config.currentTestId.isEmpty())
                ? config.currentTestId
                : "session";
        String processScope = (config.runId != null && !config.runId.isEmpty() ? config.runId : "run")
                + "#" + config.seed + ":" + scopeId;
        schedLock.lock();
        try {
            if (!active || finished) {
                return;
            }
            if (undeclared) {
                String norm = path.toAbsolutePath().normalize().toString();
                if (reportedUndeclaredInputs.add(norm)) {
                    ThreadState me = threadMap.get(Thread.currentThread());
                    String tid = me != null ? me.tid : "T" + activeTid;
                    emitEventLocked(step, tid, EventKind.STEP, "diag.undeclared_test_input",
                            loc != null ? loc : "", "undeclared_test_input", "path=" + norm);
                }
            }
            checkTempCollisionForManifestLocked(path, "read", loc, scopeId, processScope);
        } finally {
            schedLock.unlock();
        }
    }

    public void recordFileWriteForManifest(Path path, String op, String loc) {
        if (!active || path == null || manifest == null) {
            return;
        }
        Thread curr = Thread.currentThread();
        manifest.recordFileWrite(path, op, loc, curr.getName(), curr.getStackTrace());
        String scopeId = (config.currentTestId != null && !config.currentTestId.isEmpty())
                ? config.currentTestId
                : "session";
        String processScope = (config.runId != null && !config.runId.isEmpty() ? config.runId : "run")
                + "#" + config.seed + ":" + scopeId;
        schedLock.lock();
        try {
            if (!active || finished) {
                return;
            }
            checkTempCollisionForManifestLocked(
                    path, op != null && !op.isEmpty() ? op : "write", loc, scopeId, processScope);
        } finally {
            schedLock.unlock();
        }
    }

    public void recordEnvReadForManifest(String key, String value) {
        if (!active || manifest == null) {
            return;
        }
        manifest.recordEnvRead(key, value);
    }

    public void recordSysPropReadForManifest(String key, String value) {
        if (!active || manifest == null) {
            return;
        }
        manifest.recordSysPropRead(key, value);
    }

    public void recordEntropyReadForManifest(long count) {
        if (!active || manifest == null) {
            return;
        }
        manifest.recordEntropyRead(count);
    }

    public void recordSubprocessForManifest(List<String> argv, String cwd, Process proc) {
        if (!active || manifest == null) {
            return;
        }
        Integer exitCode = null;
        if (proc != null && !proc.isAlive()) {
            try {
                exitCode = proc.exitValue();
            } catch (IllegalThreadStateException ignored) {
            }
        }
        RewindManifestRecorder.SubprocessEntry entry = manifest.recordSubprocess(argv, cwd, exitCode);
        if (proc != null && exitCode == null && entry != null) {
            schedLock.lock();
            try {
                if (!finished) {
                    manifestSubprocesses.add(new ManifestSubprocessLink(proc, entry));
                }
            } finally {
                schedLock.unlock();
            }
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

    public void sleepForNetworkFaultMs(long delayMs, String loc) throws IOException {
        if (delayMs <= 0L) {
            return;
        }
        if (Thread.interrupted()) {
            Thread.currentThread().interrupt();
            throw new InterruptedIOException("interrupted during network fault delay");
        }
        if (!active) {
            try {
                Thread.sleep(delayMs);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                InterruptedIOException iio = new InterruptedIOException("interrupted during network fault delay");
                iio.initCause(e);
                throw iio;
            }
            return;
        }
        long delayNs = satMul(delayMs, 1_000_000L);
        schedLock.lock();
        try {
            ThreadState me = requireManagedThreadLocked();
            if (me == null) {
                return;
            }
            checkAbortedLocked();
            me.status = ThreadStatus.BLOCKED;
            me.interruptibleWait = true;
            me.hasTimeout = true;
            me.wakeTimeNs = satAdd(virtualTimeNs, delayNs);
            me.waitingForResource = null;
            try {
                yieldPointLocked(
                        me,
                        EventKind.SLEEP,
                        "fault.delay",
                        loc != null ? loc : "",
                        "delta_ns=" + delayNs,
                        "",
                        ScheduleCodec.KIND_YIELD);
            } finally {
                me.interruptibleWait = false;
                me.hasTimeout = false;
            }
            if (Thread.interrupted() || me.schedulerClearedInterrupt) {
                setSchedulerClearedInterruptLocked(me, false);
                mergeInterruptHbWithoutClearLocked(me);
                Thread.currentThread().interrupt();
                throw new InterruptedIOException("interrupted during network fault delay");
            }
        } finally {
            schedLock.unlock();
        }
    }

    private static final class PsEntry {
        final long pid;
        final long ppid;
        final long pgid;
        final String comm;

        PsEntry(long pid, long ppid, long pgid, String comm) {
            this.pid = pid;
            this.ppid = ppid;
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
                        long ppid = Long.parseLong(parts[1]);
                        long pgid = Long.parseLong(parts[2]);
                        String comm = parts.length >= 4 ? parts[3] : "";
                        entries.add(new PsEntry(pid, ppid, pgid, comm));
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
            long selfPid = RewindProcessSupport.currentPid();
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

    /**
     * One {@code ps} snapshot (all processes, for ppid chains) when at least one process joined this JVM's
     * group after the pre-spawn snapshot; empty otherwise. Which of the new members may be destroyed is
     * decided in {@link #endSession} by {@link RewindPgidOwnership#classify} (A2:WARM-11).
     */
    private List<RewindPgidOwnership.Row> scanNewPgidProcesses() {
        if (!preSpawnSnapshotTaken || ourPgid <= 0L) {
            return Collections.emptyList();
        }
        long selfPid = RewindProcessSupport.currentPid();
        List<PsEntry> entries = queryPsEntries();
        List<RewindPgidOwnership.Row> rows = new ArrayList<>(entries.size());
        boolean anyNew = false;
        for (PsEntry e : entries) {
            rows.add(new RewindPgidOwnership.Row(e.pid, e.ppid, e.pgid, e.comm));
            if (e.pgid == ourPgid && e.pid != selfPid && !preSpawnPids.contains(e.pid)) {
                anyNew = true;
            }
        }
        return anyNew ? rows : Collections.<RewindPgidOwnership.Row>emptyList();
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
                || config.strategy == Strategy.STARVE
                || config.strategy == Strategy.EXHAUSTIVE
                || config.strategy == Strategy.GUIDED
                || config.strategy == Strategy.SURGICAL)
                && me.clinitDepth == 0) {
            lowestBand -= 1L;
            me.pctBand = lowestBand;
            me.pctSubprio = 0L;
            me.consecutiveSteps = 0;
            me.consecutiveSyncSteps = 0;
            me.nonProgressDemoteMark = me.nonProgress.steps();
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

    private static final int OP_CUSTOM = 0;
    private static final int OP_GETFIELD = 1;
    private static final int OP_PUTFIELD = 2;
    private static final int OP_MONITOR_TRY = 3;
    private static final int OP_MONITOR_BLOCK = 4;
    private static final int OP_MONITOR_REACQUIRE = 5;
    private static final int OP_MONITOR_YIELD = 6;
    private static final int OP_OBJECT_WAIT = 7;
    private static final int OP_OBJECT_NOTIFY = 8;
    private static final int OP_OBJECT_NOTIFY_ALL = 9;
    private static final int OP_LOCK_TRY = 10;
    private static final int OP_LOCK_BLOCK = 11;
    private static final int OP_LOCK_YIELD = 12;
    private static final int OP_COND_AWAIT = 13;
    private static final int OP_COND_REACQUIRE = 14;
    private static final int OP_COND_AWAIT_EXPIRED = 15;
    private static final int OP_COND_SIGNAL = 16;
    private static final int OP_COND_SIGNAL_ALL = 17;
    private static final int OP_THREAD_START = 18;
    private static final int OP_THREAD_JOIN = 19;
    private static final int OP_THREAD_JOIN_EXTERNAL = 20;
    private static final int OP_THREAD_JOIN_UNSTARTED = 21;
    private static final int OP_THREAD_YIELD = 22;
    private static final int OP_THREAD_ON_SPIN_WAIT = 23;
    private static final int OP_SLEEP = 24;
    private static final int OP_PARK = 25;
    private static final int OP_PARK_PERMIT = 26;
    private static final int OP_PARK_EXPIRED = 27;
    private static final int OP_PARK_INTERRUPTED = 28;
    private static final int OP_UNPARK = 29;
    private static final int OP_CLOCK_POLL_YIELD = 30;
    private static final int OP_SELECTOR_YIELD = 31;
    private static final int OP_SELECTOR_SLEEP = 32;
    private static final int OP_SOCKET_ACCEPT_YIELD = 33;
    private static final int OP_CF_AWAIT = 34;
    private static final int OP_CF_AWAIT_EXPIRED = 35;
    private static final int OP_FUTURE_AWAIT = 36;
    private static final int OP_FUTURE_AWAIT_EXPIRED = 37;
    private static final int OP_CHAOS_SPURIOUS_WAKEUP = 38;
    private static final int OP_CHAOS_TIMEOUT = 39;
    private static final int OP_CHAOS_INTERRUPT = 40;
    private static final int OP_ATOMIC_GET = 41;
    private static final int OP_ATOMIC_SET = 42;
    private static final int OP_ATOMIC_CAS = 43;
    private static final int OP_ATOMIC_OTHER_READ = 44;
    private static final int OP_ATOMIC_OTHER_WRITE = 45;
    private static final int OP_OBSERVE = 46;
    private static final int OP_ADOPT = 47;
    private static final int OP_ASYNC_ENQUEUE = 48;
    private static final int OP_ASYNC_DEQUEUE = 49;
    private static final int OP_QUEUE_DELAY = 50;
    private static final int OP_CF_REGISTER = 51;
    private static final int OP_CF_COMPLETE = 52;
    private static final int OP_CF_CALLBACK_START = 53;
    private static final int OP_CF_CALLBACK_END = 54;
    private static final int OP_FAULT_INJECT = 55;
    private static final int OP_NET_CHECKOUT = 56;
    private static final int OP_NET_RETURN = 57;
    private static final int OP_NET_EVICT = 58;
    private static final int OP_NET_IDLE_TIMEOUT = 59;
    private static final int OP_NET_CLEANER = 60;
    private static final int OP_FAULT_DELAY = 61;
    private static final int OP_LINE = 62;

    private static final int OP_FLAG_SYNC_YIELD = 1 << 0;
    private static final int OP_FLAG_RESET_TINY_POLL = 1 << 1;
    private static final int OP_FLAG_SPIN = 1 << 2;
    private static final int OP_FLAG_ATOMIC_READ = 1 << 3;

    private static final String[] OP_STRINGS = {
            null,                    // OP_CUSTOM
            "getfield",              // OP_GETFIELD
            "putfield",              // OP_PUTFIELD
            "monitor.try",           // OP_MONITOR_TRY
            "monitor.block",         // OP_MONITOR_BLOCK
            "monitor.reacquire",     // OP_MONITOR_REACQUIRE
            "monitor.yield",         // OP_MONITOR_YIELD
            "object.wait",           // OP_OBJECT_WAIT
            "object.notify",         // OP_OBJECT_NOTIFY
            "object.notifyAll",      // OP_OBJECT_NOTIFY_ALL
            "lock.try",              // OP_LOCK_TRY
            "lock.block",            // OP_LOCK_BLOCK
            "lock.yield",            // OP_LOCK_YIELD
            "cond.await",            // OP_COND_AWAIT
            "cond.reacquire",        // OP_COND_REACQUIRE
            "cond.await.expired",    // OP_COND_AWAIT_EXPIRED
            "cond.signal",           // OP_COND_SIGNAL
            "cond.signalAll",        // OP_COND_SIGNAL_ALL
            "thread.start",          // OP_THREAD_START
            "thread.join",           // OP_THREAD_JOIN
            "thread.join.external",  // OP_THREAD_JOIN_EXTERNAL
            "thread.join.unstarted", // OP_THREAD_JOIN_UNSTARTED
            "thread.yield",          // OP_THREAD_YIELD
            "thread.onSpinWait",     // OP_THREAD_ON_SPIN_WAIT
            "sleep",                 // OP_SLEEP
            "park",                  // OP_PARK
            "park.permit",           // OP_PARK_PERMIT
            "park.expired",          // OP_PARK_EXPIRED
            "park.interrupted",      // OP_PARK_INTERRUPTED
            "unpark",                // OP_UNPARK
            "clock.poll.yield",      // OP_CLOCK_POLL_YIELD
            "selector.yield",        // OP_SELECTOR_YIELD
            "selector.sleep",        // OP_SELECTOR_SLEEP
            "socket.accept.yield",   // OP_SOCKET_ACCEPT_YIELD
            "cf.await",              // OP_CF_AWAIT
            "cf.await.expired",      // OP_CF_AWAIT_EXPIRED
            "future.await",          // OP_FUTURE_AWAIT
            "future.await.expired",  // OP_FUTURE_AWAIT_EXPIRED
            "chaos.spurious_wakeup", // OP_CHAOS_SPURIOUS_WAKEUP
            "chaos.timeout",         // OP_CHAOS_TIMEOUT
            "chaos.interrupt",       // OP_CHAOS_INTERRUPT
            "atomic.get",            // OP_ATOMIC_GET
            "atomic.set",            // OP_ATOMIC_SET
            "atomic.compareAndSet",  // OP_ATOMIC_CAS
            null,                    // OP_ATOMIC_OTHER_READ
            null,                    // OP_ATOMIC_OTHER_WRITE
            "OBSERVE",               // OP_OBSERVE
            "ADOPT",                 // OP_ADOPT
            "ASYNC_ENQUEUE",         // OP_ASYNC_ENQUEUE
            "ASYNC_DEQUEUE",         // OP_ASYNC_DEQUEUE
            "QUEUE_DELAY",           // OP_QUEUE_DELAY
            "CF_REGISTER",           // OP_CF_REGISTER
            "CF_COMPLETE",           // OP_CF_COMPLETE
            "CF_CALLBACK_START",     // OP_CF_CALLBACK_START
            "CF_CALLBACK_END",       // OP_CF_CALLBACK_END
            "FAULT_INJECT",          // OP_FAULT_INJECT
            "NET_CHECKOUT",          // OP_NET_CHECKOUT
            "NET_RETURN",            // OP_NET_RETURN
            "NET_EVICT",             // OP_NET_EVICT
            "NET_IDLE_TIMEOUT",      // OP_NET_IDLE_TIMEOUT
            "NET_CLEANER",           // OP_NET_CLEANER
            "fault.delay",           // OP_FAULT_DELAY
            "line"                   // OP_LINE
    };

    private static final int[] OP_FLAGS = new int[OP_STRINGS.length];
    static {
        OP_FLAGS[OP_OBJECT_NOTIFY] = OP_FLAG_SYNC_YIELD | OP_FLAG_RESET_TINY_POLL;
        OP_FLAGS[OP_OBJECT_NOTIFY_ALL] = OP_FLAG_SYNC_YIELD | OP_FLAG_RESET_TINY_POLL;
        OP_FLAGS[OP_COND_AWAIT_EXPIRED] = OP_FLAG_SYNC_YIELD;
        OP_FLAGS[OP_COND_SIGNAL] = OP_FLAG_SYNC_YIELD | OP_FLAG_RESET_TINY_POLL;
        OP_FLAGS[OP_COND_SIGNAL_ALL] = OP_FLAG_SYNC_YIELD | OP_FLAG_RESET_TINY_POLL;
        OP_FLAGS[OP_THREAD_JOIN_EXTERNAL] = OP_FLAG_SYNC_YIELD;
        OP_FLAGS[OP_THREAD_JOIN_UNSTARTED] = OP_FLAG_SYNC_YIELD;
        OP_FLAGS[OP_THREAD_YIELD] = OP_FLAG_SPIN;
        OP_FLAGS[OP_THREAD_ON_SPIN_WAIT] = OP_FLAG_SPIN;
        OP_FLAGS[OP_PARK_PERMIT] = OP_FLAG_SYNC_YIELD;
        OP_FLAGS[OP_PARK_EXPIRED] = OP_FLAG_SYNC_YIELD;
        OP_FLAGS[OP_PARK_INTERRUPTED] = OP_FLAG_SYNC_YIELD;
        OP_FLAGS[OP_UNPARK] = OP_FLAG_SYNC_YIELD | OP_FLAG_RESET_TINY_POLL;
        OP_FLAGS[OP_CLOCK_POLL_YIELD] = OP_FLAG_SPIN;
        OP_FLAGS[OP_SELECTOR_YIELD] = OP_FLAG_SPIN;
        OP_FLAGS[OP_SOCKET_ACCEPT_YIELD] = OP_FLAG_SPIN;
        OP_FLAGS[OP_CF_AWAIT_EXPIRED] = OP_FLAG_SYNC_YIELD;
        OP_FLAGS[OP_FUTURE_AWAIT] = OP_FLAG_SPIN;
        OP_FLAGS[OP_FUTURE_AWAIT_EXPIRED] = OP_FLAG_SYNC_YIELD;
        OP_FLAGS[OP_CHAOS_SPURIOUS_WAKEUP] = OP_FLAG_SYNC_YIELD;
        OP_FLAGS[OP_CHAOS_TIMEOUT] = OP_FLAG_SYNC_YIELD;
        OP_FLAGS[OP_CHAOS_INTERRUPT] = OP_FLAG_SYNC_YIELD;
        OP_FLAGS[OP_ATOMIC_GET] = OP_FLAG_ATOMIC_READ;
        OP_FLAGS[OP_ATOMIC_OTHER_READ] = OP_FLAG_ATOMIC_READ;
        OP_FLAGS[OP_OBSERVE] = OP_FLAG_SYNC_YIELD;
        OP_FLAGS[OP_ADOPT] = OP_FLAG_SYNC_YIELD;
        OP_FLAGS[OP_ASYNC_ENQUEUE] = OP_FLAG_SYNC_YIELD | OP_FLAG_RESET_TINY_POLL;
        OP_FLAGS[OP_ASYNC_DEQUEUE] = OP_FLAG_SYNC_YIELD | OP_FLAG_RESET_TINY_POLL;
        OP_FLAGS[OP_QUEUE_DELAY] = 0;
        OP_FLAGS[OP_CF_REGISTER] = 0;
        OP_FLAGS[OP_CF_COMPLETE] = OP_FLAG_RESET_TINY_POLL;
        OP_FLAGS[OP_CF_CALLBACK_START] = OP_FLAG_SYNC_YIELD;
        OP_FLAGS[OP_CF_CALLBACK_END] = 0;
    }

    private static int resolveOpCode(String op) {
        if (op == null) {
            return OP_CUSTOM;
        }
        switch (op) {
            case "getfield": return OP_GETFIELD;
            case "putfield": return OP_PUTFIELD;
            case "monitor.try": return OP_MONITOR_TRY;
            case "monitor.block": return OP_MONITOR_BLOCK;
            case "monitor.reacquire": return OP_MONITOR_REACQUIRE;
            case "monitor.yield": return OP_MONITOR_YIELD;
            case "object.wait": return OP_OBJECT_WAIT;
            case "object.notify": return OP_OBJECT_NOTIFY;
            case "object.notifyAll": return OP_OBJECT_NOTIFY_ALL;
            case "lock.try": return OP_LOCK_TRY;
            case "lock.block": return OP_LOCK_BLOCK;
            case "lock.yield": return OP_LOCK_YIELD;
            case "cond.await": return OP_COND_AWAIT;
            case "cond.reacquire": return OP_COND_REACQUIRE;
            case "cond.await.expired": return OP_COND_AWAIT_EXPIRED;
            case "cond.signal": return OP_COND_SIGNAL;
            case "cond.signalAll": return OP_COND_SIGNAL_ALL;
            case "thread.start": return OP_THREAD_START;
            case "thread.join": return OP_THREAD_JOIN;
            case "thread.join.external": return OP_THREAD_JOIN_EXTERNAL;
            case "thread.join.unstarted": return OP_THREAD_JOIN_UNSTARTED;
            case "thread.yield": return OP_THREAD_YIELD;
            case "thread.onSpinWait": return OP_THREAD_ON_SPIN_WAIT;
            case "sleep": return OP_SLEEP;
            case "park": return OP_PARK;
            case "park.permit": return OP_PARK_PERMIT;
            case "park.expired": return OP_PARK_EXPIRED;
            case "park.interrupted": return OP_PARK_INTERRUPTED;
            case "unpark": return OP_UNPARK;
            case "clock.poll.yield": return OP_CLOCK_POLL_YIELD;
            case "selector.yield": return OP_SELECTOR_YIELD;
            case "selector.sleep": return OP_SELECTOR_SLEEP;
            case "socket.accept.yield": return OP_SOCKET_ACCEPT_YIELD;
            case "cf.await": return OP_CF_AWAIT;
            case "cf.await.expired": return OP_CF_AWAIT_EXPIRED;
            case "future.await": return OP_FUTURE_AWAIT;
            case "future.await.expired": return OP_FUTURE_AWAIT_EXPIRED;
            case "chaos.spurious_wakeup": return OP_CHAOS_SPURIOUS_WAKEUP;
            case "chaos.timeout": return OP_CHAOS_TIMEOUT;
            case "chaos.interrupt": return OP_CHAOS_INTERRUPT;
            case "atomic.get": return OP_ATOMIC_GET;
            case "atomic.set": return OP_ATOMIC_SET;
            case "atomic.compareAndSet": return OP_ATOMIC_CAS;
            case "OBSERVE": return OP_OBSERVE;
            case "ADOPT": return OP_ADOPT;
            case "ASYNC_ENQUEUE": return OP_ASYNC_ENQUEUE;
            case "ASYNC_DEQUEUE": return OP_ASYNC_DEQUEUE;
            case "QUEUE_DELAY": return OP_QUEUE_DELAY;
            case "CF_REGISTER": return OP_CF_REGISTER;
            case "CF_COMPLETE": return OP_CF_COMPLETE;
            case "CF_CALLBACK_START": return OP_CF_CALLBACK_START;
            case "CF_CALLBACK_END": return OP_CF_CALLBACK_END;
            case "FAULT_INJECT": return OP_FAULT_INJECT;
            case "NET_CHECKOUT": return OP_NET_CHECKOUT;
            case "NET_RETURN": return OP_NET_RETURN;
            case "NET_EVICT": return OP_NET_EVICT;
            case "NET_IDLE_TIMEOUT": return OP_NET_IDLE_TIMEOUT;
            case "NET_CLEANER": return OP_NET_CLEANER;
            case "fault.delay": return OP_FAULT_DELAY;
            case "line": return OP_LINE;
            default:
                return op.startsWith("atomic.") ? OP_ATOMIC_OTHER_READ : OP_CUSTOM;
        }
    }

    static boolean isSyncOrSharedMemYield(EventKind kind, int opCode) {
        if (kind == EventKind.SYNC_TRY
                || kind == EventKind.SYNC_BLOCK
                || kind == EventKind.SYNC_ACQUIRE
                || kind == EventKind.SYNC_RELEASE
                || kind == EventKind.MEM_WRITE
                || kind == EventKind.MEM_READ
                || kind == EventKind.THREAD_CREATE) {
            return true;
        }
        return kind == EventKind.STEP && (OP_FLAGS[opCode] & OP_FLAG_SYNC_YIELD) != 0;
    }

    static boolean isSyncOrSharedMemYield(EventKind kind, String op) {
        return isSyncOrSharedMemYield(kind, resolveOpCode(op));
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
        yieldPointLocked(me, kind, resolveOpCode(op), op, loc, res, detail, defaultDecisionKind, false);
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
        yieldPointLocked(me, kind, resolveOpCode(op), op, loc, res, detail, defaultDecisionKind, releasedSyncResource);
    }

    private void yieldPointLocked(
            ThreadState me,
            EventKind kind,
            int opCode,
            String customOp,
            String loc,
            String res,
            String detail,
            byte defaultDecisionKind,
            boolean releasedSyncResource
    ) {
        commitPendingLeaseLocked(activeThreadState);
        if (me.status == ThreadStatus.BLOCKED) FAST_SINGLE_THREAD = null;
        step++;
        if (step > config.maxSteps) {
            FailureInfo info = new FailureInfo();
            info.kind = "step_budget_exhausted";
            info.message = "max_steps exceeded (" + config.maxSteps + ")"
                    + RewindNonProgress.livelockDiagnosis(liveThreadsById.values(), virtualTimeNs, config.timeoutVirtualNs);
            info.step = step;
            info.thread = me.tid;
            emitEventLocked(step, me.tid, EventKind.TIMEOUT, "max_steps", loc, "", info.message);
            abortLocked("timeout", info);
            throw new RewindAbortError("timeout", info.message);
        }

        String op = OP_STRINGS[opCode] != null ? OP_STRINGS[opCode] : (customOp != null ? customOp : "");
        int opFlags = OP_FLAGS[opCode];

        boolean syncStepEvent = isSyncOrSharedMemYield(kind, opCode);
        boolean isSyncYield = syncStepEvent || releasedSyncResource;
        if (syncStepEvent) {
            syncStep++;
        }

        emitEventLocked(step, me.tid, kind, op, loc, res, detail);
        if (config.snapshotKeypointStep > 0L
                && !snapshotKeypointEmitted
                && step == config.snapshotKeypointStep) {
            snapshotKeypointEmitted = true;
            signalSnapshotReadyLocked(step);
            lastStepWallNs = System.nanoTime();
        }

        if ((kind == EventKind.MEM_WRITE && liveThreadCount > 1)
                || kind == EventKind.THREAD_CREATE
                || kind == EventKind.EXTERNAL_IO
                || (kind == EventKind.STEP && (opFlags & OP_FLAG_RESET_TINY_POLL) != 0)) {
            me.tinyPollCount = 0;
        }

        boolean isSpinOp = kind == EventKind.STEP && (opFlags & OP_FLAG_SPIN) != 0;
        boolean isAtomicRead = kind == EventKind.MEM_READ && (opFlags & OP_FLAG_ATOMIC_READ) != 0;
        Object readTarget = me.pendingReadTarget;
        me.pendingReadTarget = null;
        noteNonProgressLocked(me, kind, opCode, op, loc, res, readTarget);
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
            } else if (isSpinOp || isAtomicRead) {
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
                    || config.strategy == Strategy.STARVE
                    || config.strategy == Strategy.EXHAUSTIVE
                    || config.strategy == Strategy.GUIDED
                    || config.strategy == Strategy.SURGICAL)
                    && me.clinitDepth == 0
                    && countRunnableLocked() > 1
                    && (nonProgressSinceDemote(me) >= PCT_NON_PROGRESS_DEMOTE_STEPS
                    || me.consecutiveSteps >= pctFallbackDemoteBound)) {
                me.consecutiveSteps = 0;
                me.nonProgressDemoteMark = me.nonProgress.steps();
                lowestBand -= 1L;
                me.pctBand = lowestBand;
                me.pctSubprio = 0L;
            } else if (config.strategy == Strategy.PCT_SYNC
                    && isSyncYield
                    && me.clinitDepth == 0
                    && countRunnableLocked() > 1
                    && (nonProgressSinceDemote(me) >= PCT_NON_PROGRESS_DEMOTE_STEPS
                    || me.consecutiveSyncSteps >= pctFallbackDemoteBound)) {
                me.consecutiveSyncSteps = 0;
                me.nonProgressDemoteMark = me.nonProgress.steps();
                lowestBand -= 1L;
                me.pctBand = lowestBand;
                me.pctSubprio = 0L;
            } else if (config.strategy == Strategy.WAKEUP
                    && me.clinitDepth == 0
                    && countRunnableLocked() > 1
                    && (nonProgressSinceDemote(me) >= PCT_NON_PROGRESS_DEMOTE_STEPS
                    || me.consecutiveSteps >= pctFallbackDemoteBound)) {
                me.consecutiveSteps = 0;
                me.nonProgressDemoteMark = me.nonProgress.steps();
                wakeupQueue.remove(me.id);
                wakeupDeferRemaining = 0;
                lowestBand -= 1L;
                me.pctBand = lowestBand;
                me.pctSubprio = 0L;
            }
        }

        if (config.stepCostNs > 0L && me.status != ThreadStatus.BLOCKED) {
            advanceVirtualClockForStepCostLocked(config.stepCostNs, me, loc);
        }

        boolean isHandoff = pendingWakeupHandoff;
        pendingWakeupHandoff = false;
        ThreadState chosen;
        if (liveThreadCount == 1
                && me.status == ThreadStatus.RUNNABLE
                && config.mode == Mode.RUN
                && !hasAnyTimedWaitersLocked()) {
            chosen = selectSingleRunnableFastLocked(me, defaultDecisionKind, isSyncYield);
        } else {
            chosen = selectAndRecordDecisionLocked(defaultDecisionKind, isSyncYield, isHandoff, loc, res, op);
        }
        if (chosen != me) {
            me.consecutiveSteps = 0;
            me.consecutiveSyncSteps = 0;
        }
        activeTid = chosen.id;
        activeJavaThread = chosen.javaThread;
        activeThreadState = chosen;
        heartbeatSeq++;
        if (chosen != me) {
            chosen.turnCond.signal();
        }

        waitForTurnLocked(me);
    }

    private void advancePctChangePointsSingleLocked(ThreadState me, long currentStep) {
        while (cpCursor < changePoints.length && changePoints[cpCursor] <= currentStep) {
            lowestBand -= 1L;
            me.pctBand = lowestBand;
            me.pctSubprio = 0L;
            cpCursor++;
        }
    }

    private ThreadState selectSingleRunnableFastLocked(
            ThreadState me,
            byte defaultDecisionKind,
            boolean isSyncYield
    ) {
        if (me.clinitDepth <= 0) {
            if (config.strategy == Strategy.WAKEUP) {
                initPctIfNeededLocked(false);
                advancePctChangePointsSingleLocked(me, step);
                pruneWakeupQueueLocked();
                wakeupDeferRemaining = 0;
            } else if (config.strategy == Strategy.PCT_SYNC) {
                initPctIfNeededLocked(true);
                if (isSyncYield) {
                    advancePctChangePointsSingleLocked(me, syncStep);
                }
            } else if (config.strategy == Strategy.CONFLICT) {
                initPctIfNeededLocked(false);
                if (!conflictInitialized) {
                    conflictInitialized = true;
                    conflictBudgetRemaining = Math.max(1, config.depth - 1);
                    conflictSkipRemaining = (effectiveSeed == 0L ? 0 : strategyRng.nextIntBound(3));
                }
                boolean usePctFallback = (config.conflictSites == null || config.conflictSites.isEmpty())
                        || (config.pctHorizon != null && step > config.pctHorizon)
                        || (config.pctHorizon == null && step > 4096L);
                if (usePctFallback) {
                    advancePctChangePointsSingleLocked(me, step);
                }
            } else if (config.strategy == Strategy.STARVE) {
                initPctIfNeededLocked(false);
                starveStepsRemaining = 0;
                advancePctChangePointsSingleLocked(me, step);
            } else if (config.strategy != Strategy.RANDOM) {
                initPctIfNeededLocked(false);
                advancePctChangePointsSingleLocked(me, step);
            }
        }
        writeScheduleRecord(me.id, defaultDecisionKind, 0L);
        return me;
    }

    private void waitForTurnLocked(ThreadState me) {
        boolean wasInterrupted = false;
        while ((activeTid != me.id || me.status != ThreadStatus.RUNNABLE) && !aborted && !finished) {
            me.waitingInScheduler = true;
            try {
                if (config.unmanagedBlockMs <= 0 && !adoptedThreads.isEmpty()) {
                    awaitSchedulerCondition(me.turnCond, 5L, TimeUnit.MILLISECONDS);
                    reapDeadAdoptedThreadsLocked();
                } else {
                    awaitSchedulerCondition(me.turnCond);
                }
            } catch (InterruptedException e) {
                if (aborted || finished) {
                    break;
                }
                // A raw Thread.interrupt can bypass the instrumented interrupt hook.
                if (me.waitQueue != null && me.interruptibleWait && me.waitQueue.remove(me)) {
                    wakeWaiterLocked(me, false);
                }
                wasInterrupted = true;
                setSchedulerClearedInterruptLocked(me, true);
            } finally {
                me.waitingInScheduler = false;
            }
        }
        if (wasInterrupted) {
            if (!aborted && !finished) {
                Thread.currentThread().interrupt();
            }
            setSchedulerClearedInterruptLocked(me, false);
        } else {
            setSchedulerClearedInterruptLocked(me, false);
        }
        if (me.adopted && finished && cleanSessionEnd) {
            return;
        }
        checkAbortedLocked();
        activeJavaThread = Thread.currentThread();
        activeThreadState = me;
        heartbeatSeq++;
        maybeGrantPctLeaseLocked(me);
    }

    private void scheduleNextOnExitLocked(ThreadState exiting) {
        commitPendingLeaseLocked(activeThreadState);
        List<ThreadState> runnable = collectRunnableLocked();
        if (runnable.isEmpty()
                && !hasAnyTimedWaitersLocked()
                && !hasPendingExternalIoWaitersLocked()
                && (pendingExternalAsyncTasks <= 0 || !hasAnyLiveThreadsLocked())) {
            // Check if any non-exited threads remain (deadlock!)
            if (!hasAnyLiveThreadsLocked()) {
                activeJavaThread = null;
                activeThreadState = null;
                return;
            }
            if (!rescueIoWaitersLocked()
                    && !awaitRealLockContentionLocked(false)
                    && !awaitLiveIgnoredParkWaitersLocked(false)) {
                detectAndAbortDeadlockLocked(exiting.tid);
                return;
            }
        }
        step++;
        boolean isHandoff = pendingWakeupHandoff;
        pendingWakeupHandoff = false;
        ThreadState chosen = selectAndRecordDecisionLocked(
                ScheduleCodec.KIND_THREAD_EXIT, true, isHandoff, "", "", "thread.exit");
        activeTid = chosen.id;
        activeJavaThread = chosen.javaThread;
        activeThreadState = chosen;
        heartbeatSeq++;
        chosen.turnCond.signal();
    }

    private void boostForcedThreadPctLocked(ThreadState forced) {
        initPctIfNeededLocked(false);
        while (cpCursor < changePoints.length && changePoints[cpCursor] <= step) {
            cpCursor++;
        }
        long maxBand = forced.pctBand;
        for (ThreadState ts : threadsById.values()) {
            if (ts.pctBand > maxBand) {
                maxBand = ts.pctBand;
            }
        }
        forced.pctBand = maxBand + 1L;
        forced.pctSubprio = Long.MAX_VALUE;
    }

    /** A2:CON-10: pending-task count at which a bounded wait for an external arrival last expired (-1 = never). */
    private int asyncArrivalGiveUpPending = -1;

    private ThreadState selectAndRecordDecisionLocked(byte defaultDecisionKind, boolean isSyncYield, boolean isHandoff) {
        return selectAndRecordDecisionLocked(defaultDecisionKind, isSyncYield, isHandoff, "", "", "");
    }

    private ThreadState selectAndRecordDecisionLocked(
            byte defaultDecisionKind,
            boolean isSyncYield,
            boolean isHandoff,
            String eventLoc,
            String eventRes,
            String eventOp
    ) {
        // Handle FORK transition right before step K + 1
        if (config.mode == Mode.FORK && !forkSwitched && config.forkFromStep != null && step > config.forkFromStep) {
            if (prefixValidator != null) {
                FailureInfo mismatch = prefixValidator.verifyPrefixComplete();
                prefixValidator.close();
                prefixValidator = null;
                if (mismatch != null) {
                    abortLocked("divergence", mismatch);
                    throw new RewindAbortError("divergence", mismatch.message);
                }
            }
            forkSwitched = true;
            reseedSessionRngsLocked(config.seed);
            forkBaseSyncStep = isSyncYield ? Math.max(0L, syncStep - 1L) : syncStep;
        }
        // F-SYNC-49 (A2:REP-03): when replaying a forked child, reseed RNGs at the fork boundary
        // with the child's own seed so post-fork Math.random()/stale-read/entropy match the child run.
        if (config.mode == Mode.REPLAY && !replayReseeded && config.replayReseedAfterStep != null
                && step > config.replayReseedAfterStep) {
            replayReseeded = true;
            reseedSessionRngsLocked(config.seed);
        }
        // A2:REP-01 (F-SYNC-48): the recorded prefix executed a different operation -> stop at this decision.
        if (prefixValidator != null && prefixValidator.getMismatch() != null) {
            FailureInfo mismatch = prefixValidator.getMismatch();
            abortLocked("divergence", mismatch);
            throw new RewindAbortError("divergence", mismatch.message);
        }

        boolean inReplayPrefix = config.mode == Mode.REPLAY
                || (config.mode == Mode.FORK && config.forkFromStep != null && step <= config.forkFromStep);
        boolean isForcedStep = config.forcedStep != null
                && config.forcedTid != null
                && step == config.forcedStep.longValue();
        boolean turboPrefix = isInTurboPrefixLocked();
        ThreadState activeState = threadsById.get(activeTid);
        boolean clinitLocked = activeState != null
                && activeState.clinitDepth > 0
                && activeState.status == ThreadStatus.RUNNABLE;
        // Collection hooks wrap JDK callbacks in shadow monitors without entering the print/sort hooks.
        boolean jdkMonitorLocked = !clinitLocked
                && (!turboPrefix || isForcedStep)
                && activeState != null
                && activeState.status == ThreadStatus.RUNNABLE
                && (activeState.jdkMonitorCallbackDepth > 0 || activeState.shadowLockDepth > 0)
                && countRunnableLocked() > 1
                && RewindStackWalker.isInsideUnshadowedJdkCallback()
                && hasRawJdkMonitorLocked(activeState.javaThread);
        boolean pinActiveThread = clinitLocked || jdkMonitorLocked;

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
            replayRecordsConsumed = idx + 1L;
            long deltaNs = 0L;
            if (rec.decisionKind == ScheduleCodec.KIND_CLOCK_JUMP) {
                deltaNs = rec.clockAdvanceNs;
                advanceVirtualClockForDecisionLocked(deltaNs);
                emitEventLocked(step, "T" + activeTid, EventKind.CLOCK_JUMP, "advance", "",
                        "delta_ns=" + deltaNs, "vtime_ns=" + virtualTimeNs);
            }
            startPendingExternalIoTasksLocked();
            List<ThreadState> runnable = (isForcedStep || (!turboPrefix && config.runDir != null && countRunnableLocked() > 1))
                    ? collectRunnableLocked()
                    : null;
            ThreadState target = null;
            if (!pinActiveThread) {
                if (isForcedStep) {
                    ThreadState forced = threadsById.get(config.forcedTid);
                    if (forced != null && !forced.exited && forced.status == ThreadStatus.RUNNABLE) {
                        target = forced;
                        forcedBoostTid = forced.id;
                        boostForcedThreadPctLocked(forced);
                        if (config.forcedHoldSteps > 1) {
                            forcedHoldTid = forced.id;
                            forcedHoldRemaining = config.forcedHoldSteps - 1;
                        } else {
                            forcedHoldTid = -1;
                            forcedHoldRemaining = 0;
                        }
                    } else {
                        forcedHoldTid = -1;
                        forcedHoldRemaining = 0;
                    }
                } else if (forcedHoldRemaining > 0 && forcedHoldTid >= 0) {
                    ThreadState forced = threadsById.get(forcedHoldTid);
                    if (forced != null && !forced.exited && forced.status == ThreadStatus.RUNNABLE) {
                        target = forced;
                        forcedHoldRemaining--;
                        boostForcedThreadPctLocked(forced);
                    } else {
                        forcedHoldRemaining = 0;
                        forcedHoldTid = -1;
                    }
                }
            } else if (forcedHoldRemaining > 0 && activeState != null && activeState.id != forcedHoldTid) {
                forcedHoldRemaining = 0;
                forcedHoldTid = -1;
            }
            if (target == null) {
                target = threadsById.get(rec.threadId);
            }
            if ((target == null && (pendingExternalAsyncTasks > 0 || hasActiveHttpServers()))
                    || (target != null
                    && !target.exited
                    && target.status == ThreadStatus.BLOCKED
                    && !target.hasTimeout
                    && ("external.io".equals(target.waitingForResource)
                    || "httpserver.accept".equals(target.waitingForResource)
                    || "pool.idle".equals(target.waitingForResource)))) {
                long waitStartNs = System.nanoTime();
                long maxWaitNs = Math.max(5_000L, config.unmanagedBlockMs > 0L ? config.unmanagedBlockMs : 10_000L)
                        * 1_000_000L;
                while ((target == null || target.status == ThreadStatus.BLOCKED) && !aborted && !finished) {
                    startPendingExternalIoTasksLocked();
                    try {
                        awaitSchedulerCondition(externalIoCond, 1L, TimeUnit.MILLISECONDS);
                    } catch (InterruptedException ignored) {
                        if (aborted || finished) {
                            break;
                        }
                    }
                    lastStepWallNs = System.nanoTime();
                    target = threadsById.get(rec.threadId);
                    if (target != null && target.status == ThreadStatus.RUNNABLE) {
                        break;
                    }
                    if ((System.nanoTime() - waitStartNs) > maxWaitNs) {
                        break;
                    }
                }
            }
            if (target != null && target.status == ThreadStatus.BLOCKED && target.ioWaitKey != null
                    && collectRunnableLocked().isEmpty()) {
                rescueIoWaitersLocked();
            }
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
            if (!pinActiveThread && runnable != null && runnable.size() >= 2 && config.runDir != null) {
                recordBranchPointLocked(step, target.id, runnable, eventLoc, eventOp);
            }
            writeScheduleRecord(target.id, rec.decisionKind, deltaNs);
            return target;
        }

        byte decisionKind = defaultDecisionKind;
        long deltaNs = 0L;

        startPendingExternalIoTasksLocked();
        List<ThreadState> runnable = collectRunnableLocked();
        // Never let a virtual socket timeout fire while the real socket is ready (NET D-01 probe).
        if (runnable.isEmpty() && ioTimeoutIsNextLocked() && rescueIoWaitersLocked()) {
            runnable = collectRunnableLocked();
        }
        // A2:CON-10: an accepted external task normally arrives within milliseconds of real time; an instantaneous
        // jump to a virtual deadline must not beat it. Bounded wait; whichever wins is what gets recorded. Skipped
        // again after a wait expired with the same pending count (cancelled/discarded tasks never arrive: A2:CON-09).
        if (runnable.isEmpty() && pendingExternalAsyncTasks > 0 && hasAnyTimedWaitersLocked()
                && pendingExternalAsyncTasks != asyncArrivalGiveUpPending) {
            long untilNs = System.nanoTime() + Math.min(config.unmanagedBlockMs > 0L ? config.unmanagedBlockMs : 250L, 250L) * 1_000_000L;
            while (runnable.isEmpty() && pendingExternalAsyncTasks > 0 && !aborted && !finished && System.nanoTime() - untilNs < 0L) {
                try {
                    awaitSchedulerCondition(externalIoCond, 1L, TimeUnit.MILLISECONDS);
                } catch (InterruptedException ignored) {
                    if (aborted || finished) {
                        break;
                    }
                }
                lastStepWallNs = System.nanoTime();
                runnable = collectRunnableLocked();
            }
            checkAbortedLocked();
            if (runnable.isEmpty() && pendingExternalAsyncTasks > 0) {
                asyncArrivalGiveUpPending = pendingExternalAsyncTasks;
            }
        }
        if (runnable.isEmpty()) {
            if (awaitRealLockContentionLocked(hasAnyTimedWaitersLocked())
                    || awaitLiveIgnoredParkWaitersLocked(hasAnyTimedWaitersLocked())) {
                runnable = collectRunnableLocked();
            }
        }
        if (runnable.isEmpty()) {
            if (hasAnyTimedWaitersLocked()) {
                long minWake = findCoalescedWakeTimeLocked();
                deltaNs = Math.max(0L, minWake - virtualTimeNs);
                advanceVirtualClockForDecisionLocked(deltaNs);
                decisionKind = ScheduleCodec.KIND_CLOCK_JUMP;
                emitEventLocked(step, "T" + activeTid, EventKind.CLOCK_JUMP, "advance", "",
                        "delta_ns=" + deltaNs, "vtime_ns=" + virtualTimeNs);
                runnable = collectRunnableLocked();
            } else if (hasPendingExternalIoWaitersLocked() || pendingExternalAsyncTasks > 0) {
                long waitStartNs = System.nanoTime();
                boolean asyncOnly = !hasPendingExternalIoWaitersLocked() && pendingExternalAsyncTasks > 0;
                long maxWaitNs = (config.unmanagedBlockMs > 0L
                        ? (asyncOnly ? Math.min(config.unmanagedBlockMs, 250L) : config.unmanagedBlockMs)
                        : (asyncOnly ? 250L : 10_000L)) * 1_000_000L;
                int externalIoProbeIter = 0;
                while (runnable.isEmpty()
                        && !hasAnyTimedWaitersLocked()
                        && (hasPendingExternalIoWaitersLocked() || pendingExternalAsyncTasks > 0)
                        && !aborted
                        && !finished) {
                    startPendingExternalIoTasksLocked();
                    try {
                        awaitSchedulerCondition(externalIoCond, 1L, TimeUnit.MILLISECONDS);
                    } catch (InterruptedException ignored) {
                        if (aborted || finished) {
                            break;
                        }
                    }
                    lastStepWallNs = System.nanoTime();
                    runnable = collectRunnableLocked();
                    if (runnable.isEmpty() && (externalIoProbeIter++ % 25 == 0) && rescueIoWaitersLocked()) {
                        runnable = collectRunnableLocked();
                    }
                    if (runnable.isEmpty() && (System.nanoTime() - waitStartNs) > maxWaitNs) {
                        break;
                    }
                }
                checkAbortedLocked();
                if (runnable.isEmpty() && hasAnyTimedWaitersLocked()) {
                    long minWake = findCoalescedWakeTimeLocked();
                    deltaNs = Math.max(0L, minWake - virtualTimeNs);
                    advanceVirtualClockForDecisionLocked(deltaNs);
                    decisionKind = ScheduleCodec.KIND_CLOCK_JUMP;
                    emitEventLocked(step, "T" + activeTid, EventKind.CLOCK_JUMP, "advance", "",
                            "delta_ns=" + deltaNs, "vtime_ns=" + virtualTimeNs);
                    runnable = collectRunnableLocked();
                }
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
            long minWake = findCoalescedWakeTimeLocked();
            deltaNs = Math.min(Math.max(0L, minWake - virtualTimeNs), 10_000_000L);
            advanceVirtualClockForDecisionLocked(deltaNs);
            decisionKind = ScheduleCodec.KIND_CLOCK_JUMP;
            emitEventLocked(step, "T" + activeTid, EventKind.CLOCK_JUMP, "advance", "",
                    "delta_ns=" + deltaNs, "vtime_ns=" + virtualTimeNs);
            runnable = collectRunnableLocked();
        } else if (liveThreadCount > 1
                && RewindNonProgress.allNonProgressing(runnable)
                && hasAnyTimedWaitersLocked()
                && findMinWakeTimeLocked() <= config.timeoutVirtualNs) {
            // A2:TIME-01: every runnable thread has spent >= ESCAPE_STEPS of its own steps only re-reading memory or
            // looping while a timed waiter is pending: let virtual time pass while they compute, toward (never past)
            // the earliest deadline, at most 10ms per escape. Deadlines beyond the virtual-timeout horizon (idle pool
            // keep-alives) are never approached, so this cannot fabricate a virtual timeout. Recorded as KIND_CLOCK_JUMP.
            for (ThreadState ts : runnable) {
                ts.nonProgress.restartWindow();
                ts.nonProgressDemoteMark = 0;
            }
            long minWake = findCoalescedWakeTimeLocked();
            deltaNs = Math.min(Math.max(0L, minWake - virtualTimeNs), RewindNonProgress.ESCAPE_MAX_JUMP_NS);
            advanceVirtualClockForDecisionLocked(deltaNs);
            decisionKind = ScheduleCodec.KIND_CLOCK_JUMP;
            emitEventLocked(step, "T" + activeTid, EventKind.CLOCK_JUMP, "advance", "",
                    "delta_ns=" + deltaNs, "vtime_ns=" + virtualTimeNs);
            runnable = collectRunnableLocked();
        }

        if (runnable.isEmpty() && rescueIoWaitersLocked()) {
            runnable = collectRunnableLocked();
        }
        if (runnable.isEmpty()) {
            detectAndAbortDeadlockLocked("T" + activeTid);
            throw new RewindAbortError("deadlock", abortFailure.message);
        }

        activeState = threadsById.get(activeTid);
        clinitLocked = activeState != null
                && activeState.clinitDepth > 0
                && activeState.status == ThreadStatus.RUNNABLE;
        pinActiveThread = clinitLocked || jdkMonitorLocked;
        ThreadState chosen = null;
        if (pinActiveThread) {
            chosen = activeState;
            if (forcedHoldRemaining > 0 && activeState != null && activeState.id != forcedHoldTid) {
                forcedHoldRemaining = 0;
                forcedHoldTid = -1;
            }
        } else if (isForcedStep) {
            int targetId = config.forcedTid.intValue();
            for (int i = 0; i < runnable.size(); i++) {
                ThreadState ts = runnable.get(i);
                if (ts.id == targetId) {
                    chosen = ts;
                    break;
                }
            }
            if (chosen != null) {
                boostForcedThreadPctLocked(chosen);
                if (config.forcedHoldSteps > 1) {
                    forcedHoldTid = chosen.id;
                    forcedHoldRemaining = config.forcedHoldSteps - 1;
                } else {
                    forcedHoldTid = -1;
                    forcedHoldRemaining = 0;
                }
            } else {
                forcedHoldTid = -1;
                forcedHoldRemaining = 0;
            }
        } else if (forcedHoldRemaining > 0 && forcedHoldTid >= 0) {
            for (int i = 0; i < runnable.size(); i++) {
                ThreadState ts = runnable.get(i);
                if (ts.id == forcedHoldTid) {
                    chosen = ts;
                    break;
                }
            }
            if (chosen != null) {
                forcedHoldRemaining--;
                boostForcedThreadPctLocked(chosen);
            } else {
                forcedHoldRemaining = 0;
                forcedHoldTid = -1;
            }
        }
        if (chosen == null) {
            if (config.strategy == Strategy.RANDOM) {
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
            } else if (config.strategy == Strategy.SURGICAL) {
                chosen = selectSurgicalLocked(runnable, activeState);
            } else {
                chosen = selectPctLocked(runnable);
            }
        }

        if (!pinActiveThread && runnable.size() >= 2 && config.runDir != null) {
            recordBranchPointLocked(step, chosen.id, runnable, eventLoc, eventOp);
        }

        writeScheduleRecord(chosen.id, decisionKind, deltaNs);
        return chosen;
    }

    private void recordBranchPointLocked(
            long bpStep,
            int chosenTid,
            List<ThreadState> runnable,
            String loc,
            String op
    ) {
        int altCount = 0;
        for (int i = 0; i < runnable.size(); i++) {
            if (runnable.get(i).id != chosenTid) {
                altCount++;
            }
        }
        if (altCount == 0) {
            return;
        }
        int[] alternatives = new int[altCount];
        int pos = 0;
        for (int i = 0; i < runnable.size(); i++) {
            int tid = runnable.get(i).id;
            if (tid != chosenTid) {
                alternatives[pos++] = tid;
            }
        }
        if (branchPoints == null) {
            branchPoints = new ArrayDeque<>();
        }
        if (branchPoints.size() >= MAX_BRANCH_POINTS) {
            branchPoints.removeFirst();
        }
        branchPoints.addLast(new BranchPointEntry(bpStep, chosenTid, alternatives, loc, op));
        totalBranchPoints++;
    }

    private void initPctIfNeededLocked(boolean syncFocused) {
        if (pctInitialized) {
            return;
        }
        pctInitialized = true;
        long base = syncFocused
                ? ((config.mode == Mode.FORK && config.forkFromStep != null) ? forkBaseSyncStep : 0L)
                : ((config.mode == Mode.FORK && config.forkFromStep != null) ? config.forkFromStep : 0L);
        int numCp = Math.max(0, config.depth - 1);
        changePoints = new long[numCp];
        if (!syncFocused
                && config.firstConcurrentStep != null
                && config.lastConcurrentStep != null
                && (config.strategy == Strategy.PCT
                || config.strategy == Strategy.GUIDED
                || config.strategy == Strategy.EXHAUSTIVE)) {
            long winStart = Math.max(base + 1L, config.firstConcurrentStep);
            long winEnd = Math.max(winStart, config.lastConcurrentStep);
            if (config.pctHorizon != null && config.pctHorizon > 0L) {
                long maxEnd = satAdd(base, Math.max(1L, Math.min(config.maxSteps, config.pctHorizon)));
                winEnd = Math.min(winEnd, maxEnd);
                if (winStart > winEnd) {
                    winStart = winEnd;
                }
            }
            long span = Math.max(1L, satAdd(winEnd - winStart, 1L));
            for (int i = 0; i < numCp; i++) {
                changePoints[i] = winStart + schedRng.nextBound(span);
            }
        } else {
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
            for (int i = 0; i < numCp; i++) {
                changePoints[i] = base + 1L + schedRng.nextBound(h);
            }
        }
        Arrays.sort(changePoints);
        lowestBand = 0L;
        cpCursor = 0;
        if (forcedBoostTid >= 0) {
            ThreadState boosted = threadsById.get(forcedBoostTid);
            if (boosted != null) {
                long maxBand = boosted.pctBand;
                for (ThreadState ts : threadsById.values()) {
                    if (ts.pctBand > maxBand) {
                        maxBand = ts.pctBand;
                    }
                }
                boosted.pctBand = maxBand + 1L;
                boosted.pctSubprio = Long.MAX_VALUE;
            }
            forcedBoostTid = -1;
        }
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
            conflictSkipRemaining = (effectiveSeed == 0L ? 0 : strategyRng.nextIntBound(3));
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

    private ThreadState selectSurgicalLocked(List<ThreadState> runnable, ThreadState activeState) {
        initPctIfNeededLocked(false);
        while (cpCursor < changePoints.length && changePoints[cpCursor] <= step) {
            ThreadState top = maxPctThread(runnable);
            lowestBand -= 1L;
            top.pctBand = lowestBand;
            top.pctSubprio = 0L;
            cpCursor++;
        }
        if (surgicalStrategy != null) {
            int[] tids = new int[runnable.size()];
            for (int i = 0; i < runnable.size(); i++) {
                tids[i] = runnable.get(i).id;
            }
            int activeId = activeState != null ? activeState.id : -1;
            int preferred = surgicalStrategy.selectPreferredTid(tids, activeId);
            if (preferred >= 0) {
                for (int i = 0; i < runnable.size(); i++) {
                    ThreadState ts = runnable.get(i);
                    if (ts.id == preferred) {
                        return ts;
                    }
                }
            }
        }
        return maxPctThread(runnable);
    }

    private boolean allLiveThreadsStartedLocked() {
        for (ThreadState ts : liveThreadsById.values()) {
            if (!ts.exited && (!ts.started || ts.adopted || ts.externalTaskDepth > 0)) {
                return false;
            }
        }
        return true;
    }

    private boolean canGrantPctLeaseLocked(ThreadState chosen) {
        return config.mode == Mode.RUN
                && config.strategy == Strategy.PCT
                && !config.recordBranchPoints
                && pctInitialized
                && active && !aborted && !finished
                && chosen != null
                && chosen.status == ThreadStatus.RUNNABLE
                && chosen.clinitDepth == 0
                && chosen.externalTaskDepth == 0
                && !chosen.adopted
                && !chosen.yieldedByWatchdog
                && config.forcedStep == null
                && forcedHoldRemaining == 0
                && liveThreadCount > 1
                && pendingVirtualTimers.get() == 0
                && !hasAnyTimedWaitersLocked()
                && !hasExternalIoWaitersFast()
                && !hasPendingExternalIoWaitersLocked()
                && pendingExternalAsyncTasks == 0
                && !externalIoActive
                && !isExternalBoundaryActive()
                && !hasActiveHttpServers()
                && adoptedThreads.isEmpty()
                && commonPool == null
                && delayPool == null
                && allLiveThreadsStartedLocked()
                && !config.gcChaos
                && !config.staleReads
                && !config.detectRaces
                && !config.detectCheckThenAct
                && !config.timeoutChaos
                && !config.interruptChaos
                && !config.spuriousWakeups
                && config.stepCostNs <= 0L
                && chosen.jdkMonitorCallbackDepth == 0
                && chosen.shadowLockDepth == 0
                && chosen.leasedCount == 0
                && isStrictlyHighestPriorityRunnableLocked(chosen);
    }

    private boolean isStrictlyHighestPriorityRunnableLocked(ThreadState chosen) {
        for (ThreadState ts : liveThreadsById.values()) {
            if (ts != chosen && !ts.exited && ts.status == ThreadStatus.RUNNABLE) {
                if (comparePct(chosen, ts) <= 0) {
                    return false;
                }
            }
        }
        return true;
    }

    private static int nonProgressSinceDemote(ThreadState ts) {
        int cur = ts.nonProgress.steps();
        if (cur < ts.nonProgressDemoteMark) {
            ts.nonProgressDemoteMark = 0;
        }
        return cur - ts.nonProgressDemoteMark;
    }

    private int computePctLeaseLocked(ThreadState chosen) {
        long untilNonProgress = (countRunnableLocked() > 1)
                ? ((PCT_NON_PROGRESS_DEMOTE_STEPS - 1L) - nonProgressSinceDemote(chosen))
                : 64L;
        long untilFallback = (countRunnableLocked() > 1)
                ? ((pctFallbackDemoteBound - 1L) - chosen.consecutiveSteps)
                : 64L;
        long untilQuota = Math.min(untilNonProgress, untilFallback);
        long untilCp = (cpCursor < changePoints.length) ? (changePoints[cpCursor] - step - 1L) : 64L;
        long untilMax = config.maxSteps > 0L ? (config.maxSteps - step) : 64L;
        long untilSnap = (config.snapshotKeypointStep > 0L && !snapshotKeypointEmitted)
                ? (config.snapshotKeypointStep - step - 1L)
                : 64L;
        long raw = Math.min(Math.min(untilQuota, untilCp), Math.min(untilMax, untilSnap));
        return (int) Math.min(63L, Math.max(0L, raw));
    }

    private void maybeGrantPctLeaseLocked(ThreadState chosen) {
        if (canGrantPctLeaseLocked(chosen)) {
            chosen.stepLease = computePctLeaseLocked(chosen);
        } else if (chosen != null) {
            chosen.stepLease = 0;
        }
    }

    private void commitPendingLeaseLocked(ThreadState ts) {
        if (ts == null) {
            return;
        }
        ts.stepLease = 0;
        int count = ts.leasedCount;
        if (count <= 0 || committingLease) {
            return;
        }
        ts.leasedCount = 0;
        totalLeasedSteps += count;
        committingLease = true;
        try {
            List<ThreadState> runnable = (config.runDir != null && countRunnableLocked() >= 2)
                    ? collectRunnableLocked()
                    : null;
            for (int i = 0; i < count; i++) {
                EventKind kind = ts.leaseKinds[i];
                int opCode = ts.leaseOpCodes[i];
                String op = ts.leaseOps[i];
                String loc = ts.leaseLocs[i];
                String res = ts.leaseRes[i];
                Object readTarget = ts.leaseReadTargets[i];
                ts.leaseKinds[i] = null;
                ts.leaseOps[i] = null;
                ts.leaseLocs[i] = null;
                ts.leaseRes[i] = null;
                ts.leaseReadTargets[i] = null;
                step++;
                if (isSyncOrSharedMemYield(kind, opCode)) {
                    syncStep++;
                }
                emitEventLocked(step, ts.tid, kind, op, loc, res, "");
                if (kind == EventKind.MEM_WRITE && liveThreadCount > 1) {
                    ts.tinyPollCount = 0;
                }
                noteNonProgressLocked(ts, kind, opCode, op, loc, res, readTarget);
                ts.nonSpinSteps++;
                if (ts.nonSpinSteps >= 8) {
                    ts.spinStepCount = 0;
                    consecutiveClockPolls = 0;
                }
                ts.consecutiveSteps++;
                if (runnable != null) {
                    recordBranchPointLocked(step, ts.id, runnable, loc, op);
                }
                writeScheduleRecord(ts.id, ScheduleCodec.KIND_YIELD, 0L);
            }
        } finally {
            committingLease = false;
        }
    }

    private void reseedSessionRngsLocked(long seed) {
        this.effectiveSeed = seed;
        schedRng = new SplitMix64(seed ^ SplitMix64.SCHED_XOR);
        strategyRng = new SplitMix64(seed ^ 0x524557494E445354L);
        userRng = new SplitMix64(seed ^ SplitMix64.USER_XOR);
        clockRng = new SplitMix64(seed ^ 0x524557494E44434CL);
        wallChaosRng = new SplitMix64(seed ^ 0x524557494E445743L);
        fsRng = new SplitMix64(seed ^ 0x524557494E444653L);
        gcRng = new SplitMix64(seed ^ 0x524557494E444743L);
        entropyRng = new SplitMix64(seed ^ 0x524557494E44454EL);
        spuriousWakeupRng = new SplitMix64(seed ^ 0x524557494E445357L);
        staleReadRng = new SplitMix64(seed ^ 0x524557494E445352L);
        timeoutChaosRng = new SplitMix64(seed ^ 0x524557494E44544FL);
        interruptChaosRng = new SplitMix64(seed ^ 0x524557494E44494EL);
        collectionRng = new SplitMix64(seed ^ 0x524557494E444353L);
        completionRng = new SplitMix64(seed ^ 0x524557494E444346L);
        cleanerRng = new SplitMix64(seed ^ 0x524557494E44434CL);
        long qdSeed = (config.queueDelaySeed != null ? config.queueDelaySeed : seed) ^ 0x524557494E445144L;
        queueDelayRng = new SplitMix64(qdSeed);
        pctFallbackDemoteBound = PCT_FALLBACK_DEMOTE_MIN
                + new SplitMix64(seed ^ 0x524557494E444642L)
                        .nextIntBound(PCT_FALLBACK_DEMOTE_MAX - PCT_FALLBACK_DEMOTE_MIN + 1);
        starveVictimTid = -1;
        starveStepsRemaining = 0;
        pctInitialized = false;
        conflictInitialized = false;
        wakeupQueue.clear();
        wakeupDeferRemaining = 0;
        if (config.strategy == Strategy.SURGICAL && surgicalStrategy != null) {
            surgicalStrategy = new RewindSurgicalStrategy(surgicalStrategy.getSpec(), seed);
        }
        for (ThreadState ts : liveThreadsById.values()) {
            if (!ts.exited) {
                ts.pctBand = 0L;
                ts.pctSubprio = schedRng.nextU64();
            }
        }
    }

    private void signalSnapshotReadyLocked(long atStep) {
        if (RewindCompat.isBlank(config.snapshotControlPipe)) {
            return;
        }
        flushLogsQuietly();
        try {
            Path pipePath = Paths.get(config.snapshotControlPipe);
            Path parent = pipePath.getParent();
            if (parent != null && !Files.exists(parent)) {
                Files.createDirectories(parent);
            }
            try (OutputStream out = new FileOutputStream(pipePath.toFile(), true)) {
                out.write(("SNAPSHOT_READY " + atStep + "\n").getBytes(StandardCharsets.UTF_8));
                out.flush();
            }
        } catch (IOException ignored) {
        }
        if (!RewindCompat.isBlank(config.snapshotRestorePipe)) {
            try (BufferedReader reader = new BufferedReader(new InputStreamReader(
                    new FileInputStream(Paths.get(config.snapshotRestorePipe).toFile()),
                    StandardCharsets.UTF_8))) {
                String line = reader.readLine();
                if (!RewindCompat.isBlank(line)) {
                    applySnapshotRestoreCommandLocked(line.trim(), atStep);
                }
            } catch (IOException ignored) {
            }
        }
    }

    private void applySnapshotRestoreCommandLocked(String cmd, long atStep) {
        if (!cmd.startsWith("RESTORE")) {
            return;
        }
        String[] parts = cmd.split("\\s+");
        if (parts.length < 2) {
            return;
        }
        long newSeed;
        try {
            newSeed = parts[1].startsWith("-")
                    ? Long.parseLong(parts[1])
                    : Long.parseUnsignedLong(parts[1]);
        } catch (NumberFormatException ignored) {
            return;
        }
        config.seed = newSeed;
        reseedSessionRngsLocked(newSeed);
        if (parts.length >= 3 && !"none".equalsIgnoreCase(parts[2]) && !"-".equals(parts[2])) {
            try {
                int tid = parseTidInt(parts[2]);
                config.forcedStep = Long.valueOf(atStep + 1L);
                config.forcedTid = Integer.valueOf(tid);
            } catch (NumberFormatException ignored) {
            }
        }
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
                if (effectiveSeed == 0L) {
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

        if (effectiveSeed != 0L && strategyRng.nextIntBound(16) == 0) {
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

    /**
     * A2:TIME-03: the single rule for every virtual clock advance. A proposed advance whose saturated target
     * lies strictly beyond the {@code timeoutVirtualNs} horizon ends the run AT the horizon (no overshoot);
     * reaching the horizon exactly ({@code ==}) is not a timeout.
     */
    private boolean clockAdvanceCrossesHorizonLocked(long deltaNs) {
        return satAdd(virtualTimeNs, Math.max(0L, deltaNs)) > config.timeoutVirtualNs;
    }

    private RewindAbortError abortVirtualTimeoutAtHorizonLocked(long requestedDeltaNs, String tid) {
        long fromNs = virtualTimeNs;
        if (virtualTimeNs < config.timeoutVirtualNs) {
            virtualTimeNs = config.timeoutVirtualNs;
        }
        virtualClockJumped = true;
        FailureInfo info = new FailureInfo();
        info.kind = "timeout";
        info.message = "virtual timeout exceeded (" + config.timeoutVirtualNs + "ns)";
        info.step = step;
        info.thread = tid;
        info.detail = "requested_delta_ns=" + requestedDeltaNs + " from_vtime_ns=" + fromNs
                + " clamped_vtime_ns=" + virtualTimeNs;
        emitEventLocked(step, info.thread, EventKind.TIMEOUT, "virtual_timeout",
                "requested_delta_ns=" + requestedDeltaNs, "", info.message);
        abortLocked("timeout", info);
        return new RewindAbortError("timeout", info.message);
    }

    /**
     * A2:TIME-04: a clock jump chosen as a scheduling decision. If it ends the run at the horizon, the decision
     * is persisted to schedule.bin BEFORE the abort is thrown, so REPLAY/FORK consume the same terminal jump and
     * reach the identical timeout instead of reporting "replay schedule exhausted".
     */
    private void advanceVirtualClockForDecisionLocked(long deltaNs) {
        if (clockAdvanceCrossesHorizonLocked(deltaNs)) {
            writeScheduleRecord(activeTid, ScheduleCodec.KIND_CLOCK_JUMP, deltaNs);
        }
        advanceVirtualClockLocked(deltaNs);
    }

    private void advanceVirtualClockLocked(long deltaNs) {
        if (deltaNs > 0L || wallClockSkewNs != 0L) {
            virtualClockJumped = true;
        }
        if (clockAdvanceCrossesHorizonLocked(deltaNs)) {
            throw abortVirtualTimeoutAtHorizonLocked(deltaNs, "T" + activeTid);
        }
        virtualTimeNs = satAdd(virtualTimeNs, deltaNs);
        for (ThreadState ts : liveThreadsById.values()) {
            if (ts.status == ThreadStatus.BLOCKED && ts.hasTimeout && ts.wakeTimeNs <= virtualTimeNs) {
                ts.status = ThreadStatus.RUNNABLE;
                ts.hasTimeout = false;
            }
        }
        if (networkBoundary != null) {
            networkBoundary.onVirtualTimeAdvancedLocked(virtualTimeNs);
        }
    }

    private void advanceVirtualClockForStepCostLocked(long deltaNs, ThreadState activeStepThread, String loc) {
        if (deltaNs <= 0L) {
            return;
        }
        if (clockAdvanceCrossesHorizonLocked(deltaNs)) {
            throw abortVirtualTimeoutAtHorizonLocked(deltaNs,
                    activeStepThread != null ? activeStepThread.tid : ("T" + activeTid));
        }
        virtualTimeNs = satAdd(virtualTimeNs, deltaNs);
        for (ThreadState ts : liveThreadsById.values()) {
            if (ts.status == ThreadStatus.BLOCKED && ts.hasTimeout && ts.wakeTimeNs <= virtualTimeNs) {
                boolean otherRunnable = false;
                for (ThreadState cand : liveThreadsById.values()) {
                    if (cand != ts && !cand.exited && cand.status == ThreadStatus.RUNNABLE) {
                        otherRunnable = true;
                        break;
                    }
                }
                ts.status = ThreadStatus.RUNNABLE;
                ts.hasTimeout = false;
                if (otherRunnable) {
                    stepCostExpiredWhileRunnable = true;
                    stepCostExpiredTid = ts.tid;
                    stepCostExpiredLoc = loc != null ? loc : "";
                    stepCostExpiredDetail = "timing_margin stepCostNs=" + deltaNs
                            + " vtime_ns=" + virtualTimeNs
                            + " active_tid=" + (activeStepThread != null ? activeStepThread.tid : ("T" + activeTid));
                    recordWakeupTargetLocked(ts);
                }
            }
        }
        if (networkBoundary != null) {
            networkBoundary.onVirtualTimeAdvancedLocked(virtualTimeNs);
        }
    }

    private int countRunnableLocked() {
        reapDeadAdoptedThreadsLocked();
        int count = 0;
        for (ThreadState ts : liveThreadsById.values()) {
            if (ts.status == ThreadStatus.RUNNABLE && !ts.exited) {
                count++;
                if (count > 1) {
                    return count;
                }
            }
        }
        return count;
    }

    private List<ThreadState> collectRunnableLocked() {
        reapDeadAdoptedThreadsLocked();
        List<ThreadState> list = new ArrayList<>();
        for (ThreadState ts : liveThreadsById.values()) {
            if (ts.status == ThreadStatus.RUNNABLE && !ts.exited) {
                list.add(ts);
            }
        }
        return list;
    }

    /** A2:TIME-01/06: classify one of {@code me}'s steps for its per-thread non-progress window. */
    private static void noteNonProgressLocked(
            ThreadState me, EventKind kind, int opCode, String op, String loc, String res, Object readTarget) {
        if (me.status == ThreadStatus.BLOCKED) {
            me.nonProgress.noteProgress();
        } else if (kind == EventKind.MEM_READ) {
            me.nonProgress.noteRead(res, loc, readTarget);
        } else if (kind == EventKind.STEP
                && ((OP_FLAGS[opCode] & OP_FLAG_SPIN) != 0 || opCode == OP_LINE || "loop.backedge".equals(op) || "loop".equals(op))) {
            me.nonProgress.noteNeutral(loc);
        } else {
            me.nonProgress.noteProgress();
        }
        if (me.nonProgress.steps() == 0) {
            me.nonProgressDemoteMark = 0;
        }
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
        for (ThreadState ts : liveThreadsById.values()) {
            if (ts.status == ThreadStatus.BLOCKED && ts.hasTimeout && !ts.exited) {
                return true;
            }
        }
        return false;
    }

    private boolean hasPendingTimerLocked(ThreadState exclude) {
        for (ThreadState ts : liveThreadsById.values()) {
            if (ts != exclude && !ts.exited && ts.status == ThreadStatus.BLOCKED && ts.hasTimeout
                    && ts.wakeTimeNs <= config.timeoutVirtualNs) {
                return true;
            }
        }
        return false;
    }

    private boolean hasAnyLiveThreadsLocked() {
        reapDeadAdoptedThreadsLocked();
        for (ThreadState ts : liveThreadsById.values()) {
            if (!ts.exited && !ts.idleInExternalPool) {
                return true;
            }
        }
        return false;
    }

    int liveThreadIndexSizeForTest() {
        schedLock.lock();
        try {
            return liveThreadsById.size();
        } finally {
            schedLock.unlock();
        }
    }

    private long findMinWakeTimeLocked() {
        long min = Long.MAX_VALUE;
        for (ThreadState ts : liveThreadsById.values()) {
            if (ts.status == ThreadStatus.BLOCKED && ts.hasTimeout && !ts.exited) {
                if (ts.wakeTimeNs < min) {
                    min = ts.wakeTimeNs;
                }
            }
        }
        return min;
    }

    /** Coalescing window (1 us) for same-instant timers whose wake times drifted by per-read nanoReadOffset (F-SYNC-74). */
    private static final long SAME_INSTANT_COALESCE_WINDOW_NS = 1_000L;

    private long findCoalescedWakeTimeLocked() {
        long min = findMinWakeTimeLocked();
        if (min == Long.MAX_VALUE) {
            return min;
        }
        long limit = satAdd(min, SAME_INSTANT_COALESCE_WINDOW_NS);
        if (config.timeoutVirtualNs > 0L && min <= config.timeoutVirtualNs && limit > config.timeoutVirtualNs) {
            limit = config.timeoutVirtualNs;
        }
        long coalesced = min;
        for (ThreadState ts : liveThreadsById.values()) {
            if (ts.status == ThreadStatus.BLOCKED && ts.hasTimeout && !ts.exited) {
                if (ts.wakeTimeNs <= limit && ts.wakeTimeNs > coalesced) {
                    coalesced = ts.wakeTimeNs;
                }
            }
        }
        return coalesced;
    }

    private long findMinOtherTimedWakeTimeLocked(ThreadState me) {
        long min = Long.MAX_VALUE;
        for (ThreadState ts : liveThreadsById.values()) {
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
        // A2:TIME-07: acceleration may replace a tiny wait's deadline only (a) never past the virtual-timeout horizon
        // (it must not fabricate a timeout), and (b) when the poller read the clock since its previous tiny wait (so it
        // is checking its own deadline), only by a bounded stretch: at most 1/4 of the time it has already spent
        // polling and at most 10ms, so its own deadline is overshot by no more than that. Polls that never read the
        // clock keep the coalescing jump to the next other deadline (unobservable through the clock).
        boolean clockObserved = me.clockReadsSinceTinyPoll > 0;
        me.clockReadsSinceTinyPoll = 0;
        long plainWake = Math.min(satAdd(virtualTimeNs, waitNs), outerDeadlineNs);
        if (waitNs > 0L && waitNs <= 100_000L) {
            me.tinyPollCount++;
            if (me.tinyPollCount == 1) {
                me.tinyPollStartNs = virtualTimeNs;
            }
            if (me.tinyPollCount >= 8) {
                long nextOther = findMinOtherTimedWakeTimeLocked(me);
                if (clockObserved) {
                    long polledNs = Math.max(0L, virtualTimeNs - me.tinyPollStartNs);
                    long stretchNs = Math.max(waitNs, Math.min(polledNs / 4L, 10_000_000L));
                    long targetWake = Math.min(satAdd(virtualTimeNs, stretchNs), outerDeadlineNs);
                    if (nextOther < Long.MAX_VALUE && nextOther > virtualTimeNs) {
                        targetWake = Math.min(targetWake, nextOther);
                    }
                    targetWake = Math.min(targetWake, Math.max(plainWake, config.timeoutVirtualNs));
                    if (targetWake > plainWake) {
                        return targetWake;
                    }
                } else if (nextOther < Long.MAX_VALUE && nextOther > virtualTimeNs
                        && nextOther <= config.timeoutVirtualNs) {
                    long targetWake = Math.min(nextOther, outerDeadlineNs);
                    if (targetWake > satAdd(virtualTimeNs, waitNs)) {
                        me.tinyPollCount = 0;
                        return targetWake;
                    }
                }
            }
            return plainWake;
        } else {
            me.tinyPollCount = 0;
            return plainWake;
        }
    }

    private void detectAndAbortDeadlockLocked(String reporterTid) {
        Map<String, ThreadState> resourceOwners = new LinkedHashMap<>();
        for (VirtualMonitor mon : monitors.values()) {
            if (mon.owner != null) {
                resourceOwners.put(mon.id, mon.owner);
            }
        }
        for (VirtualMonitor mon : shadowMonitors.values()) {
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
                if (!ts.exited && !ts.idleInExternalPool) {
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
        externalIoCond.signalAll();
    }

    private void abortLocked(String status, FailureInfo failure) {
        commitPendingLeaseLocked(activeThreadState);
        if (!aborted) {
            FAST_SINGLE_THREAD = null;
            aborted = true;
            abortStatus = status;
            abortFailure = failure;
            wakeAllThreadsLocked();
            closeIoCancelHandlesLocked();
            startAbortSupervisorLocked();
        }
    }

    // F-RTSOUND-02 (A2:WARM-01): abort supervisor. Waking scheduler participants only unwinds threads that reach
    // a hook; a thread blocked in a wait the scheduler does not own (native I/O, a real j.u.c. wait reached by
    // reflection, class init, third-party cleanup) never does, and the session (usually its T0) never ends.
    // Phases after the first failure is published and participants are woken: (3) after a grace period,
    // interrupt session-owned threads that have not exited; (4) at the unwind deadline, finalize the session
    // with the ORIGINAL failure (endSession on a helper thread, emergency flush as fallback) and, only in a JVM
    // the rewind runner owns, halt it. The supervisor waits on sessionEndedLatch without holding schedLock and
    // does nothing when the session ends (or endSession starts) within the grace period.
    private static final long ABORT_UNWIND_GRACE_MAX_MS = 500L;
    private static final long ABORT_FINALIZE_WAIT_MS = 2_000L;
    private static volatile boolean runnerOwnedProcess = false;
    private volatile int abortSupervisorPhase = 0;
    /** F-RTSOUND-17 (R2): threads whose interrupt flag the supervisor set (they had none of their own). */
    private final ConcurrentWeakIdentitySet<Thread> abortInterruptedThreads = new ConcurrentWeakIdentitySet<>();
    private volatile Thread abortFinalizerThread = null;
    private volatile SessionResult abortFinalizedResult = null;
    private final java.util.concurrent.CountDownLatch abortFinalizedLatch = new java.util.concurrent.CountDownLatch(1);

    /** Test seam, null in production: named points of the abort/teardown races; throwing from it skips a halt. */
    static volatile java.util.function.Consumer<String> testSeam = null;

    private static void testSeam(String point) {
        java.util.function.Consumer<String> seam = testSeam;
        if (seam != null) {
            seam.accept(point);
        }
    }

    // F-RTSOUND-16: endSession sets `finished` long before it writes the worker result (logs, branch points and
    // the network boundary come first, outside schedLock), so `finished` does not mean "the result is on disk".
    // A path that would halt the worker after seeing `finished` waits (bounded) on this latch first. Counted down
    // after each result write and when endSession ends; never awaited while holding schedLock or workerResultLock.
    private final java.util.concurrent.CountDownLatch resultPublishedLatch = new java.util.concurrent.CountDownLatch(1);
    /** The scheduler whose endSession set `finished` and has not returned yet (it is no longer current()). */
    private static volatile RewindScheduler finishingInstance = null;

    /** Waits at most {@code maxMs} while endSession is between {@code finished = true} and its result write. */
    private void awaitFinishingResultQuietly(long maxMs) {
        if (!finished || workerResultWritten || maxMs <= 0L) {
            return;
        }
        testSeam("finishing_wait");
        try {
            resultPublishedLatch.await(maxMs, TimeUnit.MILLISECONDS);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }
    }

    /** For halt paths that find no current session: lets a finishing session publish its own result first. */
    public static void awaitFinishingSessionResult(long maxMs) {
        RewindScheduler s = finishingInstance;
        if (s != null) {
            s.awaitFinishingResultQuietly(maxMs);
        }
    }

    /** The finalizer's endSession joins leftover threads for the whole teardown budget: wait longer than that. */
    private static long abortFinalizeWaitMs() {
        return teardownJoinBudgetMs() + ABORT_FINALIZE_WAIT_MS;
    }

    /** Called by the rewind runner's own JVM entry point: an abort that cannot unwind may halt this process. */
    public static void markRunnerOwnedProcess() {
        runnerOwnedProcess = true;
    }

    private void startAbortSupervisorLocked() {
        if (finished || config.abortUnwindMs <= 0L) {
            return;
        }
        try {
            Thread supervisor = new Thread(this::abortSupervisorLoop, "rewind-abort-supervisor");
            supervisor.setDaemon(true);
            registerRuntimeInternalThread(supervisor);
            supervisor.start();
        } catch (Throwable ignored) {
            // Never let supervision break the abort itself (e.g. thread creation refused during JVM shutdown).
        }
    }

    private boolean awaitSessionEndedQuietly(long ms) {
        try {
            return sessionEndedLatch.await(Math.max(0L, ms), TimeUnit.MILLISECONDS);
        } catch (InterruptedException e) {
            return true;
        }
    }

    private void abortSupervisorLoop() {
        long deadlineMs = config.abortUnwindMs;
        long graceMs = Math.min(ABORT_UNWIND_GRACE_MAX_MS, deadlineMs / 2L);
        if (awaitSessionEndedQuietly(graceMs) || finished) {
            return;
        }
        List<Thread> owned = new ArrayList<>();
        testSeam("before_supervisor_interrupt");
        try {
            if (schedLock.tryLock(100L, TimeUnit.MILLISECONDS)) {
                try {
                    // F-RTSOUND-17 (R6): endSession sets `finished` under schedLock; delivering under it after the
                    // re-check means no interrupt lands once endSession began (it would hit the next test or seed).
                    if (!finished) {
                        for (ThreadState ts : threadsById.values()) {
                            if (!ts.exited && !ts.adopted && ts.javaThread != null && ts.javaThread.isAlive()) {
                                owned.add(ts.javaThread);
                            }
                        }
                        abortSupervisorPhase = 3;
                        for (Thread t : owned) {
                            boolean wasInterrupted = rawIsInterrupted(t);
                            if (!wasInterrupted) {
                                abortInterruptedThreads.add(t); // R2: endSession clears only a flag we set
                            }
                            t.interrupt();
                        }
                    }
                } finally {
                    schedLock.unlock();
                }
            }
        } catch (InterruptedException ignored) {
        }
        if (finished) {
            return;
        }
        abortSupervisorPhase = 3;
        if (awaitSessionEndedQuietly(deadlineMs - graceMs) || finished) {
            return;
        }
        abortSupervisorPhase = 4;
        FailureInfo original = abortFailure;
        StringBuilder stuck = new StringBuilder();
        for (Thread t : owned) {
            if (!t.isAlive()) {
                continue;
            }
            StackTraceElement[] st = t.getStackTrace();
            if (stuck.length() > 0) stuck.append(", ");
            stuck.append(t.getName()).append(" (").append(RewindHooks.rawThreadState(t));
            if (st.length > 0) stuck.append(" at ").append(st[0]);
            stuck.append(')');
        }
        System.err.println("[rewind] abort (" + (original != null ? original.kind + ": " + original.message : abortStatus)
                + ") did not unwind within " + deadlineMs + "ms (rewind.abortUnwindMs); finalizing the session with"
                + " the original failure" + (runnerOwnedProcess ? " and halting the worker" : "")
                + (stuck.length() > 0 ? "; still running: " + stuck : ""));
        Thread finalizer = new Thread(() -> {
            try {
                abortFinalizedResult = endSession(null);
            } catch (Throwable ignored) {
            } finally {
                abortFinalizedLatch.countDown();
            }
        }, "rewind-abort-finalizer");
        finalizer.setDaemon(true);
        registerRuntimeInternalThread(finalizer);
        abortFinalizerThread = finalizer;
        finalizer.start();
        try {
            abortFinalizedLatch.await(abortFinalizeWaitMs(), TimeUnit.MILLISECONDS);
        } catch (InterruptedException ignored) {
        }
        awaitFinishingResultQuietly(ABORT_FINALIZE_WAIT_MS);
        if (!workerResultWritten) {
            emergencyShutdownFlush(null);
        }
        SessionResult r = abortFinalizedResult;
        int haltCode = r != null && r.exitCode != 0 ? r.exitCode : 1;
        testSeam("abort_halt:" + haltCode);
        if (runnerOwnedProcess) {
            System.out.flush();
            System.err.flush();
            Runtime.getRuntime().halt(haltCode);
        }
    }

    /** Result of a session the abort supervisor finalized, for a later endSession call from a stuck thread. */
    private SessionResult awaitAbortFinalizedResult() {
        Thread finalizer = abortFinalizerThread;
        if (finalizer == null || finalizer == Thread.currentThread()) {
            return null;
        }
        clearSupervisorInterruptOfCaller(); // phase 3 is over once a finalizer exists
        testSeam("await_finalized_result");
        try {
            abortFinalizedLatch.await(abortFinalizeWaitMs(), TimeUnit.MILLISECONDS);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }
        return abortFinalizedResult;
    }

    /**
     * F-RTSOUND-17 (R2): clears the calling thread's interrupt flag only when the abort supervisor set it; an
     * interrupt the thread already had stays. Called once the supervisor can no longer deliver (after
     * {@code finished} is set under schedLock, or once the finalizer exists).
     */
    private void clearSupervisorInterruptOfCaller() {
        if (!abortInterruptedThreads.isEmpty() && abortInterruptedThreads.remove(Thread.currentThread())) {
            Thread.interrupted();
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
            } catch (IOException e) {
                noteArtifactErrorLocked("schedule.bin", e);
            }
        }
    }

    // A2:REP-08 (F-SYNC-47): the first failed write of a replay artifact. A truncated schedule.bin or events.jsonl
    // cannot reproduce the run, so the run is reported not replayable and the error is named in the worker result.
    private String artifactError = null;

    private void noteArtifactErrorLocked(String artifact, IOException e) {
        if (artifactError != null) {
            return;
        }
        Path dir = config != null ? config.runDir : null;
        artifactError = "failed to write " + (dir != null ? dir.resolve(artifact).toString() : artifact) + ": " + e;
        replayable = false;
        System.err.println("[rewind] ERROR " + artifactError + " (run is not replayable)");
    }

    /** Applied once the logs are flushed and closed: errors found then happen after the result was built. */
    private void applyArtifactErrorLocked(SessionResult result) {
        IOException eventErr = eventLog != null ? eventLog.getFirstIoError() : null;
        if (eventErr != null) {
            noteArtifactErrorLocked("events.jsonl", eventErr);
        }
        if (artifactError != null && result != null) {
            result.replayable = false;
            result.artifactError = artifactError;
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
        String causalReason = null;
        if (liveThreadCount >= 2 && kind != EventKind.RUN_END) {
            if (firstConcurrentStep == null) {
                firstConcurrentStep = eventStep;
                if (!finished && !causalBoundaryReached) {
                    causalReason = "concurrent_step";
                }
            }
            lastConcurrentStep = eventStep;
        }
        if (causalReason == null && !causalBoundaryReached && !finished) {
            if (kind == EventKind.THREAD_CREATE || kind == EventKind.THREAD_START) {
                causalReason = "thread";
            } else if (kind == EventKind.SYNC_ACQUIRE || kind == EventKind.SYNC_BLOCK) {
                causalReason = "sync";
            } else if (kind == EventKind.SLEEP || kind == EventKind.CLOCK_JUMP) {
                causalReason = "clock";
            } else if (kind == EventKind.EXTERNAL_IO) {
                causalReason = "external_io";
            }
        }
        if (kind == EventKind.UNMANAGED) {
            hadUnmanaged = true;
            replayable = false;
        } else if (kind == EventKind.EXTERNAL_IO) {
            hadExternalIo = true;
            ThreadState cur = threadMap.get(Thread.currentThread());
            if (cur != null) {
                cur.tinyPollCount = 0;
            }
        }
        if (!isInTurboPrefixLocked() && config.strategy == Strategy.CONFLICT && res != null && !res.isEmpty() && isConflictTrackableEvent(kind)) {
            recordDynamicConflictResourceLocked(tid, res);
        }
        if (prefixValidator != null) {
            prefixValidator.onEvent(eventStep, tid, kind, op, loc, res);
        }
        if (eventLog != null) {
            try {
                eventLog.append(eventStep, virtualTimeNs, tid, kind, op, loc, res, detail);
            } catch (IOException e) {
                noteArtifactErrorLocked("events.jsonl", e);
            }
        }
        if (causalReason != null && !causalBoundaryReached) {
            markCausalBoundaryLocked(causalReason);
        }
    }

    private void flushLogsQuietly() {
        try {
            if (scheduleWriter != null) scheduleWriter.flush();
        } catch (IOException e) {
            noteArtifactErrorLocked("schedule.bin", e);
        }
        try {
            if (eventLog != null) {
                if (abortFailure != null) {
                    eventLog.materializeIfDeferred();
                }
                eventLog.flush();
            }
        } catch (IOException e) {
            noteArtifactErrorLocked("events.jsonl", e);
        }
    }

    public void registerServerSocketForLeakCheck(ServerSocket sock, String loc) {
        if (sock == null || !active || (!config.checkResourceLeaks && !config.detectPortLeaks)) {
            return;
        }
        int localPort = sock.isBound() ? sock.getLocalPort() : -1;
        schedLock.lock();
        try {
            if (active && !finished && (config.checkResourceLeaks || config.detectPortLeaks)) {
                boolean alreadyTracked = false;
                for (TrackedServerSocket ts : trackedServerSockets) {
                    if (ts.ref.get() == sock) {
                        alreadyTracked = true;
                        break;
                    }
                }
                if (!alreadyTracked) {
                    trackedServerSockets.add(new TrackedServerSocket(sock, loc));
                }
                if (localPort > 0) {
                    boundPorts.add(localPort);
                    ownedPortCache.put(localPort, Boolean.TRUE);
                    if (networkBoundary != null && networkBoundary.isPortIsolationActive()) {
                        int logicalPort = networkBoundary.toLogicalPort(localPort);
                        if (logicalPort > 0 && logicalPort != localPort) {
                            boundPorts.add(logicalPort);
                            ownedPortCache.put(logicalPort, Boolean.TRUE);
                        }
                    }
                }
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

    private boolean isExemptThreadAtSessionEnd(Thread t) {
        return isExemptThreadAtSessionEnd(t, null);
    }

    private boolean isExemptThreadAtSessionEnd(Thread t, StackTraceElement[] stack) {
        if (t == null) {
            return true;
        }
        if (isRewindInternalBypassThread(t)) {
            return true;
        }
        if (RewindExecutor.isIdleWorker(t)
                || RewindAsyncBoundary.isIdleExternalWorker(t)) {
            return true;
        }
        if (isJvmInternalThreadObj(t, stack)) {
            return true;
        }
        return httpBridgeUsed && isBridgedHttpThread(t.getName());
    }

    private void scanUnmanagedThreadsAtSessionEndLocked(List<Thread> outUnmanaged) {
        for (Map.Entry<Thread, StackTraceElement[]> entry : Thread.getAllStackTraces().entrySet()) {
            Thread t = entry.getKey();
            if (t == null || !t.isAlive()) {
                continue;
            }
            if (baselineThreadIds.contains(RewindHooks.realThreadId(t)) || threadMap.containsKey(t)) {
                continue;
            }
            if (isExemptThreadAtSessionEnd(t, entry.getValue())) {
                continue;
            }
            if (!ignoredThreads.containsKey(t)) {
                recordUnmanagedThreadLocked(t.getName());
            }
            if (outUnmanaged != null) {
                outUnmanaged.add(t);
            }
        }
    }

    public SessionResult endSession(Throwable testFailure) {
        noteDetachedLockEnder(); // F-RTSOUND-19
        if (abortFinalizerThread != null) {
            SessionResult finalized = awaitAbortFinalizedResult();
            if (finalized != null) {
                return finalized;
            }
        }
        List<Thread> threadsToInterrupt = new ArrayList<>();
        List<ThreadState> adoptedInTask = new ArrayList<>();
        List<Thread> unmanagedThreads = new ArrayList<>();
        String retireReason = null;
        List<Process> processesToDestroy = new ArrayList<>();
        List<Runnable> orphanDestroyers = new ArrayList<>();
        List<ServerSocket> serverSocketsToClose = new ArrayList<>();
        List<ServerSocketChannel> serverSocketChannelsToClose = new ArrayList<>();
        RewindExecutor poolToShutdown = null;
        RewindExecutor delayPoolToShutdown = null;
        RewindManifestRecorder manifestToWrite = null;
        List<ManifestSubprocessLink> subprocLinks = null;
        List<BranchPointEntry> branchPointsToWrite = null;
        long branchPointsTotal = 0L;
        boolean wasAbortedBeforeEnd = false;
        boolean unmanagedBlockingAbort = false;

        if (config.checkStateLeak && sessionStartSnapshot != null) {
            StateSnapshot.drainExitingPoolWorkers(this, sessionStartSnapshot, 50L);
        }
        StateSnapshot endSnapshot = (config.checkStateLeak && sessionStartSnapshot != null)
                ? StateSnapshot.capture(this)
                : null;
        RewindStaticMutationTracker.Snapshot endStaticSnapshot =
                (config.checkStaticMutation && sessionStaticSnapshot != null)
                        ? RewindStaticMutationTracker.captureSnapshot()
                        : null;
        List<RewindPgidOwnership.Row> pgidNewPids = (config.detectSubprocess && preSpawnSnapshotTaken)
                ? scanNewPgidProcesses()
                : Collections.<RewindPgidOwnership.Row>emptyList();
        List<String> unclosedExecutorLocs = new ArrayList<>();
        if (config.checkResourceLeaks) {
            RewindExecutor.collectUnclosedForLeakCheck(unclosedExecutorLocs);
            RewindThreadPoolExecutor.collectUnclosedForLeakCheck(unclosedExecutorLocs);
        }

        SessionResult result;
        schedLock.lock();
        try {
            commitPendingLeaseLocked(activeThreadState);
            poolToShutdown = this.commonPool;
            this.commonPool = null;
            delayPoolToShutdown = this.delayPool;
            this.delayPool = null;
            if (!finished) {
                scanUnmanagedThreadsAtSessionEndLocked(unmanagedThreads);
                FAST_SINGLE_THREAD = null;
                finished = true;
                finishingInstance = this;
                wasAbortedBeforeEnd = aborted;
                unmanagedBlockingAbort = aborted && abortFailure != null
                        && "unmanaged_blocking".equals(abortFailure.kind);
                if (aborted || testFailure instanceof RewindAbortError) {
                    // Threads were force-unwound mid-operation; JVM-global state may be inconsistent.
                    String kind = abortFailure != null ? abortFailure.kind
                            : (testFailure instanceof RewindAbortError
                                    ? ((RewindAbortError) testFailure).getFailureKind() : abortStatus);
                    retireReason = "scheduler_abort:" + kind;
                }
                aborted = true;
                closeIoCancelHandlesLocked();

                // Ensure any leftover non-adopted threads wake up and exit cleanly
                for (ThreadState ts : threadsById.values()) {
                    if (ts.id != 0 && !ts.exited && !ts.adopted) {
                        threadsToInterrupt.add(ts.javaThread);
                    } else if (ts.id != 0 && !ts.exited && ts.externalTaskDepth > 0) {
                        adoptedInTask.add(ts); // external pool thread still running a task of this session
                    } else if (ts.id != 0 && !ts.exited && ts.adopted && !ts.idleInExternalPool
                            && ts.javaThread != null && ts.javaThread.isAlive()
                            && !isExemptThreadAtSessionEnd(ts.javaThread)) {
                        unmanagedThreads.add(ts.javaThread);
                    }
                }

                if ((config.detectExternalIo || config.detectSubprocess)
                        && (!trackedProcesses.isEmpty() || !pgidNewPids.isEmpty())) {
                    int leakedCount = 0;
                    int orphanCount = 0;
                    String firstLeakedLoc = "";
                    String firstLeakedCmd = "";
                    long selfPid = RewindProcessSupport.currentPid();
                    Set<Long> directPids = new LinkedHashSet<>();
                    Map<Long, Runnable> orphanMap = new LinkedHashMap<>();
                    Map<Long, String> orphanDetails = new LinkedHashMap<>();

                    for (TrackedProcess tp : trackedProcesses) {
                        if (config.detectSubprocess) {
                            RewindProcessSupport.collectTrackedProcessOrphans(
                                    tp.process, selfPid, tp.cmd, directPids, orphanDetails, orphanMap);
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

                    int notKilledCount = 0;
                    String notKilledWhy = "";
                    if (config.detectSubprocess) {
                        // A2:WARM-11: a process found only by the group scan is destroyed only when ownership
                        // is proven (descendant of this JVM, or this JVM leads a dedicated group); the rest
                        // is reported, never killed.
                        Set<Long> handled = new HashSet<>(directPids);
                        handled.addAll(orphanMap.keySet());
                        RewindPgidOwnership.Decision owned = RewindPgidOwnership.classify(
                                selfPid, ourPgid, pgidNewPids, preSpawnPids, handled);
                        RewindProcessSupport.collectPgidOrphans(
                                owned.destroy, selfPid, directPids, orphanDetails, orphanMap);
                        Map<Long, String> notKilled = new LinkedHashMap<>();
                        for (Map.Entry<Long, String> e : owned.reportOnly.entrySet()) {
                            notKilled.put(e.getKey(), e.getValue() + " [not killed: not a descendant of this JVM"
                                    + " (pid " + selfPid + ") and process group " + ourPgid
                                    + " is shared, so ownership is unproven]");
                        }
                        for (Map.Entry<Long, String> e : owned.destroy.entrySet()) {
                            if (!orphanMap.containsKey(e.getKey())
                                    && RewindProcessSupport.isProcessAlive(e.getKey())) {
                                notKilled.put(e.getKey(), e.getValue()
                                        + " [not killed: no process handle on this JVM]");
                            }
                        }
                        for (Map.Entry<Long, String> e : notKilled.entrySet()) {
                            orphanCount++;
                            notKilledCount++;
                            if (notKilledWhy.isEmpty()) {
                                notKilledWhy = e.getValue();
                            }
                            if (firstLeakedCmd.isEmpty()) {
                                firstLeakedCmd = e.getValue();
                            }
                            emitEventLocked(step, "T0", EventKind.EXTERNAL_IO, "subprocess.orphan",
                                    "", "pid=" + e.getKey(), e.getValue());
                        }
                        for (Map.Entry<Long, Runnable> entry : orphanMap.entrySet()) {
                            long pid = entry.getKey();
                            if (directPids.contains(pid)) {
                                continue;
                            }
                            orphanCount++;
                            String detail = orphanDetails.getOrDefault(pid, "");
                            if (firstLeakedCmd.isEmpty()) {
                                firstLeakedCmd = detail.isEmpty() ? ("pid=" + pid) : detail;
                            }
                            emitEventLocked(step, "T0", EventKind.EXTERNAL_IO, "subprocess.orphan",
                                    "", "pid=" + pid, detail);
                            orphanDestroyers.add(entry.getValue());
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
                        if (notKilledCount > 0) {
                            info.message += "; " + notKilledCount + " of the orphan(s) left running, e.g. "
                                    + notKilledWhy;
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

                if (config.checkStaticMutation && sessionStaticSnapshot != null && endStaticSnapshot != null) {
                    List<String> staticDiffs = RewindStaticMutationTracker.diff(
                            sessionStaticSnapshot, endStaticSnapshot, config.currentTestId);
                    if (!staticDiffs.isEmpty()) {
                        recordStaticMutationLocked(config.currentTestId, staticDiffs, testFailure);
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
                        ServerSocket sock = ts.ref.get();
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

                if (config.detectPortLeaks) {
                    List<ResourceLeakRecord> portLeaks = new ArrayList<>(recordedPortLeakIssues);
                    for (TrackedServerSocket ts : trackedServerSockets) {
                        ServerSocket sock = ts.ref.get();
                        if (sock != null && !sock.isClosed()) {
                            if (!serverSocketsToClose.contains(sock)) {
                                serverSocketsToClose.add(sock);
                            }
                            int sockPort = networkBoundary != null
                                    ? networkBoundary.toLogicalPort(sock.getLocalPort())
                                    : sock.getLocalPort();
                            String detail = "unclosed ServerSocket port=" + sockPort;
                            emitEventLocked(step, "T0", EventKind.STEP, "diag.port_leak",
                                    ts.createdLoc, "unclosed_listener", detail);
                            portLeaks.add(new ResourceLeakRecord(ts.createdLoc, "unclosed_listener", detail));
                        }
                    }
                    for (TrackedServerSocketChannel tc : trackedServerSocketChannels) {
                        ServerSocketChannel ch = tc.ref.get();
                        if (ch != null && ch.isOpen()) {
                            serverSocketChannelsToClose.add(ch);
                            int lp = -1;
                            try {
                                SocketAddress local = ch.getLocalAddress();
                                if (local instanceof InetSocketAddress) {
                                    lp = ((InetSocketAddress) local).getPort();
                                }
                            } catch (Throwable ignored) {
                            }
                            int chPort = (lp > 0 && networkBoundary != null)
                                    ? networkBoundary.toLogicalPort(lp)
                                    : lp;
                            String detail = "unclosed ServerSocketChannel port=" + chPort;
                            emitEventLocked(step, "T0", EventKind.STEP, "diag.port_leak",
                                    tc.createdLoc, "unclosed_listener", detail);
                            portLeaks.add(new ResourceLeakRecord(tc.createdLoc, "unclosed_listener", detail));
                        }
                    }
                    if (!portLeaks.isEmpty() && abortFailure == null && testFailure == null) {
                        ResourceLeakRecord first = portLeaks.get(0);
                        StringBuilder summary = new StringBuilder();
                        int limit = Math.min(portLeaks.size(), 3);
                        for (int i = 0; i < limit; i++) {
                            if (i > 0) summary.append("; ");
                            summary.append(portLeaks.get(i).detail);
                        }
                        if (portLeaks.size() > limit) {
                            summary.append(" (+").append(portLeaks.size() - limit).append(" more)");
                        }
                        FailureInfo info = new FailureInfo();
                        info.kind = "port_leak";
                        info.message = "port leak detected: " + summary;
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

                if (config.detectFragileAsserts && !fragileAsserts.isEmpty()) {
                    for (Map.Entry<String, String> entry : fragileAsserts.entrySet()) {
                        String fLoc = entry.getKey();
                        String fSummary = entry.getValue();
                        emitEventLocked(step, "T0", EventKind.STEP, "diag.fragile_assert",
                                fLoc, "timing_margin", fSummary);
                        System.err.println("[rewind] WARNING fragile timing assertion at "
                                + (fLoc.isEmpty() ? "<unknown>" : fLoc) + ": " + fSummary);
                    }
                }

                // F-RTSOUND-20: after an abort the session thread's failure is real-time behaviour, and the abort
                // finalizer (testFailure null) may end the session instead of it: not part of the event log.
                if (testFailure != null && isAssertionThrowable(testFailure) && !this.assertionEntry && !abortedBeforeEnd) {
                    this.assertionEntry = true;
                    emitEventLocked(
                            step,
                            "T0",
                            EventKind.STEP,
                            "ASSERTION_ENTRY",
                            "",
                            config.currentTestId != null
                                    ? config.currentTestId
                                    : (this.targetName != null ? this.targetName : ""),
                            testFailure.getClass().getName()
                    );
                }

                String preValidatorStatus = (testFailure != null && abortFailure == null)
                        ? classifyThrowableStatus(testFailure)
                        : (abortFailure != null ? abortStatus : "pass");
                boolean emittedTimingMargin = false;
                if (!"pass".equals(preValidatorStatus) && stepCostExpiredWhileRunnable) {
                    emittedTimingMargin = true;
                    emitEventLocked(step, stepCostExpiredTid, EventKind.STEP, "diag.timing_margin",
                            stepCostExpiredLoc, "timing_margin", stepCostExpiredDetail);
                }

                // A2:REP-01 (F-SYNC-48): check in-prefix mismatch first, then A2:REP-02 unconsumed schedule coverage,
                // then unconsumed trailing parent events <= endStep (e.g. missing ASSERTION_ENTRY after last step).
                if (prefixValidator != null) {
                    FailureInfo mismatch = prefixValidator.getMismatch();
                    if (mismatch != null && !(abortFailure != null && "divergence".equals(abortFailure.kind))) {
                        abortStatus = "divergence";
                        abortFailure = mismatch;
                    }
                }
                // A2:REP-02 (F-SYNC-45): a replay (or required fork prefix) that ended early did not reproduce.
                long replayRequired = ReplayScheduleCoverage.requiredRecords(config, parentSchedule);
                if (replayRecordsConsumed < replayRequired
                        && !(abortFailure != null && "divergence".equals(abortFailure.kind))) {
                    FailureInfo unconsumed = ReplayScheduleCoverage.unconsumedDivergence(
                            parentSchedule.records, replayRecordsConsumed, replayRequired, step,
                            abortFailure != null ? abortStatus
                                    : (testFailure != null ? classifyThrowableStatus(testFailure) : "pass"),
                            abortFailure != null ? abortFailure
                                    : (testFailure != null ? failureFromThrowable(testFailure) : null));
                    if (unconsumed != null) {
                        abortStatus = "divergence";
                        abortFailure = unconsumed;
                    }
                }
                if (prefixValidator != null) {
                    FailureInfo trailingMismatch = prefixValidator.verifyPrefixComplete();
                    prefixValidator.close();
                    prefixValidator = null; // events emitted from here on (FIRST_BLOCKER, RUN_END, ...) are not validated
                    if (trailingMismatch != null && !(abortFailure != null && "divergence".equals(abortFailure.kind))) {
                        abortStatus = "divergence";
                        abortFailure = trailingMismatch;
                    }
                }

                String endStatus = (testFailure != null && abortFailure == null)
                        ? classifyThrowableStatus(testFailure)
                        : (abortFailure != null ? abortStatus : "pass");

                boolean isAbortThrowable = (testFailure instanceof RewindAbortError);
                boolean willBeValidCompletion = this.targetReached && this.abortFailure == null && !isAbortThrowable;
                if (!willBeValidCompletion && this.firstBlocker == null) {
                    if (testFailure != null && !abortedBeforeEnd) { // F-RTSOUND-20: an abort is its own blocker
                        recordFirstBlockerLocked(this.targetReached ? "target" : "setup", this.targetName, testFailure);
                    } else if (this.abortFailure != null) {
                        recordFirstBlockerFromAbortLocked();
                    }
                }

                if (!emittedTimingMargin && !"pass".equals(endStatus) && stepCostExpiredWhileRunnable) {
                    emitEventLocked(step, stepCostExpiredTid, EventKind.STEP, "diag.timing_margin",
                            stepCostExpiredLoc, "timing_margin", stepCostExpiredDetail);
                }
                String runEndDetail = "status=" + endStatus
                        + ((!"pass".equals(endStatus) && stepCostExpiredWhileRunnable) ? " timing_margin=true" : "");
                emitEventLocked(step, "T0", EventKind.RUN_END, "session.end", "", "", runEndDetail);
                result = buildResultLocked(testFailure);
                if ((!"pass".equals(result.status) || this.firstBlocker != null) && eventLog != null) {
                    materializeAndFlushEventLogLocked();
                }
                flushLogsQuietly();
                closeLogsQuietly();
                applyArtifactErrorLocked(result);
                if (config.runDir != null && (!"pass".equals(result.status) || config.recordBranchPoints)) {
                    branchPointsToWrite = this.branchPoints != null
                            ? new ArrayList<>(this.branchPoints)
                            : Collections.<BranchPointEntry>emptyList();
                    branchPointsTotal = this.totalBranchPoints;
                }
                manifestToWrite = this.manifest;
                if (manifestToWrite != null) {
                    subprocLinks = new ArrayList<>(this.manifestSubprocesses);
                }
                this.cleanSessionEnd = (abortFailure == null && testFailure == null);
                resetBoundaryFlagsLocked();
                wakeAllThreadsLocked();
            } else {
                wasAbortedBeforeEnd = abortedBeforeEnd || aborted;
                unmanagedBlockingAbort = aborted && abortFailure != null
                        && "unmanaged_blocking".equals(abortFailure.kind);
                result = buildResultLocked(testFailure);
                resetBoundaryFlagsLocked();
                retireReason = "session_already_finished";
            }
        } finally {
            schedLock.unlock();
        }
        clearSupervisorInterruptOfCaller(); // F-RTSOUND-17: `finished` is set; no supervisor interrupt follows

        try {
            testSeam("before_result_write");
            if (branchPointsToWrite != null && config.runDir != null) {
                writeBranchPointsQuietly(
                        config.runDir.resolve("branch_points.json"),
                        config.runId,
                        branchPointsTotal,
                        branchPointsToWrite);
            }
            synchronized (workerResultLock) {
                if (!workerResultWritten) {
                    if (networkBoundary != null && config.runDir != null) {
                        networkBoundary.finishRun(config.runDir.toFile());
                    }
                    RewindJniObserver.writeObservationsIfEnabled(config.runDir);
                    if (config.workerResultPath != null) {
                        writeWorkerResultQuietly(config.workerResultPath, result);
                    }
                    workerResultWritten = true;
                }
            }
            resultPublishedLatch.countDown();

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
            RewindHttpServerSupport.shutdownAllForSession();
            RewindCleaner.clearSession();
            RewindNetworkBoundary.setCurrentForSession(null);

            for (ServerSocket sock : serverSocketsToClose) {
                try {
                    sock.close();
                } catch (Throwable ignored) {
                }
            }
            for (ServerSocketChannel ch : serverSocketChannelsToClose) {
                try {
                    ch.close();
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

            for (Runnable destroyer : orphanDestroyers) {
                try {
                    destroyer.run();
                } catch (Throwable ignored) {
                }
            }

            if (wasAbortedBeforeEnd || unmanagedBlockingAbort) {
                RewindIoReactor.closeAllForAbort(this);
            }
            if (watchdogThread != null) {
                watchdogThread.interrupt();
            }
            for (Thread t : threadsToInterrupt) {
                t.interrupt();
            }
            for (ThreadState ts : adoptedInTask) {
                ts.javaThread.interrupt();
            }
            long joinBudgetMs = unmanagedBlockingAbort
                    ? Math.min(teardownJoinBudgetMs(), 250L)
                    : teardownJoinBudgetMs();
            List<String> survivors = awaitSessionThreadsBounded(
                    threadsToInterrupt, adoptedInTask, unmanagedThreads, joinBudgetMs);
            result.survivingThreads = survivors;
            if (retireReason == null && !survivors.isEmpty()) {
                retireReason = "surviving_threads";
            }
            if (retireReason == null && result.pendingAsyncTasksAtEnd > 0) {
                retireReason = "async_tasks_pending_at_end"; // A2:WARM-05: they would run during the next session
            }
            if (retireReason == null && result.lateForeignAsyncTasks > 0) {
                retireReason = "late_async_task_from_earlier_session"; // A2:WARM-05: more may still be queued
            }
            result.retireReason = retireReason;

            if (manifestToWrite != null && config.runDir != null) {
                try {
                    if (subprocLinks != null) {
                        for (ManifestSubprocessLink link : subprocLinks) {
                            if (!link.process.isAlive()) {
                                try {
                                    manifestToWrite.updateSubprocessExitCode(link.entry, link.process.exitValue());
                                } catch (IllegalThreadStateException ignored) {
                                }
                            }
                        }
                    }
                    RewindStaticMutationTracker.Snapshot classSnap = endStaticSnapshot != null
                            ? endStaticSnapshot
                            : RewindStaticMutationTracker.captureSnapshot();
                    for (String clsName : classSnap.initializedClasses) {
                        manifestToWrite.recordClassLoaded(clsName.replace('/', '.'));
                    }
                    manifestToWrite.writeToFile(config.runDir.resolve("manifest.json"));
                } catch (Throwable ignored) {
                }
            }
        } finally {
            pendingSchedulerInterruptThreads.clear();
            pendingSchedulerInterruptCount = 0;
            RewindAsyncBoundary.clearIdleExternalWorkers();
            RewindHooks.clearSession();
            RewindCollectionHooks.clearSession();
            releaseEndedSessionReferences();
            sessionEnded = true;
            resultPublishedLatch.countDown();
            if (finishingInstance == this) {
                finishingInstance = null;
            }
            sessionEndedLatch.countDown();
        }
        RewindAutoSession.onSessionEnded(result != null ? result.status : null);
        return result;
    }

    private void releaseEndedSessionReferences() {
        List<RewindReentrantLock> freeLocks = new ArrayList<>();
        schedLock.lock();
        try {
            activeJavaThread = null;
            activeThreadState = null;
            FAST_SINGLE_THREAD = null;

            Set<Thread> liveDetachedHolders = Collections.newSetFromMap(new IdentityHashMap<Thread, Boolean>());
            Set<Integer> liveDetachedTids = new HashSet<>();
            locks.removeIfValue(lock -> {
                if (lock.owner != null && (lock.owner.exited || isAbandonedDetachedHolder(lock.owner.javaThread))) {
                    lock.owner.heldResources.remove(lock.id);
                    lock.owner = null;
                    lock.holdCount = 0;
                }
                if (lock.unwindHolds != null) {
                    lock.unwindHolds.keySet().removeIf(this::isAbandonedDetachedHolder);
                }
                boolean hasLiveHolder = lock.owner != null
                        || (lock.unwindHolds != null && !lock.unwindHolds.isEmpty());
                if (!hasLiveHolder) {
                    lock.releaseHb = null;
                    lock.waiters.clear();
                    if (lock.realLockRef != null) {
                        RewindReentrantLock rl = lock.realLockRef.get();
                        if (rl != null) {
                            freeLocks.add(rl);
                        }
                    }
                    return true;
                }
                if (lock.owner != null && lock.owner.javaThread != null) {
                    liveDetachedHolders.add(lock.owner.javaThread);
                    liveDetachedTids.add(lock.owner.id);
                }
                if (lock.unwindHolds != null) {
                    for (Thread t : lock.unwindHolds.keySet()) {
                        if (t != null) {
                            liveDetachedHolders.add(t);
                        }
                    }
                }
                return false;
            });

            monitors.clear();
            shadowMonitors.clear();
            conditions.clear();
            identityHashes.clear();
            activeUnsafeMutations.clear();
            parallelUnsafeMutations.clear();
            atomicHb.clear();
            exitedThreadMap.clear();
            adoptedThreads.clear();
            httpBridgeWorkers.clear();
            ignoredThreads.clear();
            liveThreadsById.clear();
            if (liveDetachedHolders.isEmpty()) {
                threadMap.clear();
                threadsById.clear();
                detachedHoldEnders.clear();
                detachedWaitWarned.clear();
            } else {
                threadMap.keySet().removeIf(t -> !liveDetachedHolders.contains(t));
                threadsById.values().removeIf(ts -> !liveDetachedTids.contains(ts.id));
                detachedHoldEnders.removeIf(t -> t == null || !t.isAlive());
            }
        } finally {
            schedLock.unlock();
        }
        for (RewindReentrantLock rl : freeLocks) {
            rl.clearFinishedSessionIf(this);
        }
    }

    /** System property: total wall budget (ms) for joining leftover session threads in {@link #endSession}. */
    public static final String TEARDOWN_JOIN_MS_PROPERTY = "rewind.teardownJoinMs";
    static final long DEFAULT_TEARDOWN_JOIN_MS = 2000L;

    static long teardownJoinBudgetMs() {
        String raw = System.getProperty(TEARDOWN_JOIN_MS_PROPERTY);
        if (raw != null) {
            try {
                return Math.max(0L, Long.parseLong(raw.trim()));
            } catch (NumberFormatException ignored) {
            }
        }
        return DEFAULT_TEARDOWN_JOIN_MS;
    }

    /**
     * Waits for already-interrupted session threads against ONE absolute deadline (WARM-03) and returns the
     * names of those still alive, plus adopted external-pool threads still inside a task of this session
     * (WARM-04: they never exit, so they are polled for {@code externalTaskDepth == 0} instead of joined).
     */
    private List<String> awaitSessionThreadsBounded(List<Thread> managed, List<ThreadState> adoptedInTask) {
        return awaitSessionThreadsBounded(managed, adoptedInTask, null, teardownJoinBudgetMs());
    }

    private List<String> awaitSessionThreadsBounded(
            List<Thread> managed,
            List<ThreadState> adoptedInTask,
            List<Thread> unmanaged,
            long budgetMs
    ) {
        long deadlineNs = System.nanoTime() + Math.max(0L, budgetMs) * 1_000_000L;
        boolean callerInterrupted = Thread.interrupted();
        try {
            for (Thread t : managed) {
                long remainingMs = (deadlineNs - System.nanoTime()) / 1_000_000L;
                if (remainingMs <= 0L) {
                    break;
                }
                try {
                    t.join(remainingMs);
                } catch (InterruptedException e) {
                    callerInterrupted = true;
                    break;
                }
            }
            List<String> busyAdopted = adoptedStillInTask(adoptedInTask);
            while (!busyAdopted.isEmpty() && System.nanoTime() < deadlineNs && !rawIsInterrupted(Thread.currentThread())) {
                java.util.concurrent.locks.LockSupport.parkNanos(Math.min(2_000_000L, Math.max(0L, deadlineNs - System.nanoTime())));
                busyAdopted = adoptedStillInTask(adoptedInTask);
            }
            List<String> survivors = new ArrayList<>();
            IdentityHashMap<Thread, Boolean> seen = new IdentityHashMap<>();
            for (Thread t : managed) {
                if (t.isAlive()) {
                    seen.put(t, Boolean.TRUE);
                    survivors.add(t.getName());
                }
            }
            survivors.addAll(busyAdopted);
            if (unmanaged != null) {
                for (Thread t : unmanaged) {
                    if (t != null
                            && !seen.containsKey(t)
                            && t.isAlive()
                            && !isExemptThreadAtSessionEnd(t)) {
                        seen.put(t, Boolean.TRUE);
                        String name = t.getName();
                        survivors.add((name != null && !name.isEmpty()) ? name : "<unnamed>");
                    }
                }
            }
            return survivors.isEmpty() ? Collections.<String>emptyList() : Collections.unmodifiableList(survivors);
        } finally {
            if (callerInterrupted || Thread.interrupted()) {
                Thread.currentThread().interrupt();
            }
        }
    }

    private List<String> adoptedStillInTask(List<ThreadState> adoptedInTask) {
        if (adoptedInTask.isEmpty()) {
            return Collections.emptyList();
        }
        List<String> busy = new ArrayList<>();
        schedLock.lock();
        try {
            for (ThreadState ts : adoptedInTask) {
                if (!ts.exited && ts.externalTaskDepth > 0 && ts.javaThread.isAlive()) {
                    busy.add(ts.javaThread.getName() + " (adopted, in task)");
                }
            }
        } finally {
            schedLock.unlock();
        }
        return busy;
    }

    private static void resetBoundaryFlagsLocked() {
        FAST_SINGLE_THREAD = null;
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
        COLLECTION_SHUFFLE_ACTIVE = false;
        CHECK_STATIC_MUTATION_ACTIVE = false;
        DETECT_PORT_LEAKS_ACTIVE = false;
        DETECT_CHECK_THEN_ACT_ACTIVE = false;
        DETECT_FRAGILE_ASSERTS_ACTIVE = false;
        MANIFEST_ACTIVE = false;
        currentInstance = null;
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

    public void emergencyShutdownFlush(Throwable cause) {
        if (finished || workerResultWritten) {
            return;
        }
        SessionResult result = null;
        boolean locked = false;
        try {
            locked = schedLock.tryLock(500L, TimeUnit.MILLISECONDS);
        } catch (InterruptedException ignored) {
            Thread.currentThread().interrupt();
        }
        if (locked) {
            try {
                commitPendingLeaseLocked(activeThreadState);
                if (finished || workerResultWritten) {
                    return;
                }
                if (this.firstBlocker == null) {
                    FirstBlockerInfo fb = new FirstBlockerInfo();
                    fb.phase = this.targetReached ? "target" : "launch";
                    fb.className = this.targetName;
                    fb.exceptionType = cause != null ? cause.getClass().getName() : "ShutdownHook";
                    fb.message = cause != null ? cause.toString() : "premature JVM shutdown";
                    fb.stackTop = formatFirstFrame(cause);
                    this.firstBlocker = fb;
                }
                emitEventLocked(
                        step,
                        "T0",
                        EventKind.RUN_END,
                        "session.emergency_shutdown",
                        "",
                        "",
                        this.firstBlocker.message != null ? this.firstBlocker.message : "premature JVM shutdown"
                );
                materializeAndFlushEventLogLocked();
                result = buildResultLocked(cause);
                if (cause == null && "pass".equals(result.status)) {
                    result.status = "fail";
                    result.exitCode = 1;
                    result.validCompletion = false;
                    result.failureClass = "PrematureShutdown";
                    result.failureMessage = "premature JVM shutdown";
                    FailureInfo info = new FailureInfo();
                    info.kind = "exception";
                    info.message = result.failureMessage;
                    info.step = step;
                    info.thread = "T0";
                    result.failure = info;
                } else {
                    result.validCompletion = false;
                }
                closeLogsQuietly();
                applyArtifactErrorLocked(result);
            } finally {
                schedLock.unlock();
            }
        } else {
            if (finished || workerResultWritten) {
                return;
            }
            if (eventLog != null) {
                try {
                    eventLog.materializeIfDeferred();
                } catch (IOException ignored) {
                }
                eventLog.flushIfOpen();
            }
            result = new SessionResult();
            result.runDir = config.runDir;
            FailureInfo priorAbort = this.abortFailure; // F-RTSOUND-16 (R8): an abort keeps its own verdict
            result.status = priorAbort != null ? abortStatus : "fail";
            result.failure = priorAbort;
            result.exitCode = "divergence".equals(result.status) ? 2 : 1;
            result.steps = step;
            result.virtualTimeNs = virtualTimeNs;
            result.eventCount = eventLog != null ? eventLog.getEventCount() : 0L;
            result.eventHash = eventLog != null ? eventLog.getEventHash() : "";
            result.targetReached = this.targetReached;
            result.targetEntry = this.targetEntry;
            result.assertionEntry = this.assertionEntry;
            result.causalBoundaryReached = this.causalBoundaryReached;
            result.validCompletion = false;
            FirstBlockerInfo fb = this.firstBlocker;
            if (fb == null) {
                fb = new FirstBlockerInfo();
                fb.phase = this.targetReached ? "target" : "launch";
                fb.className = this.targetName;
                fb.exceptionType = cause != null ? cause.getClass().getName() : "ShutdownHook";
                fb.message = cause != null ? cause.toString() : "premature JVM shutdown";
                fb.stackTop = formatFirstFrame(cause);
            }
            result.firstBlocker = fb;
            result.failureClass = fb.exceptionType;
            result.failureMessage = fb.message;
        }

        synchronized (workerResultLock) {
            if (finished || workerResultWritten) {
                return;
            }
            if (networkBoundary != null && config.runDir != null) {
                networkBoundary.finishRun(config.runDir.toFile());
            }
            RewindJniObserver.writeObservationsIfEnabled(config.runDir);
            if (config.workerResultPath != null) {
                writeWorkerResultQuietly(config.workerResultPath, result);
            }
            workerResultWritten = true;
            resultPublishedLatch.countDown();
        }
    }

    /**
     * F-FRAME-01: the in-JVM wall-clock watchdog fired. Bounded: waits at most {@code lockWaitMs} for the scheduler
     * lock and never blocks on it. Records a {@code wall_timeout} result naming the limit, the phase and the stuck
     * thread's top frames, flushes events/schedule so the partial run stays inspectable, and returns the one-line
     * diagnostic; the caller halts. A verdict the scheduler had already reached stays the primary failure. Returns
     * null when the session already finished and wrote its own result.
     */
    public String recordWallTimeout(long wallTimeoutMs, Thread fallbackThread, long lockWaitMs) {
        String line = recordWallTimeoutUnlessFinished(wallTimeoutMs, fallbackThread, lockWaitMs);
        if (line == null) {
            awaitFinishingResultQuietly(lockWaitMs); // F-RTSOUND-16: "finished" is not yet "written"
        }
        return line;
    }

    private String recordWallTimeoutUnlessFinished(long wallTimeoutMs, Thread fallbackThread, long lockWaitMs) {
        if (finished || workerResultWritten) {
            return null;
        }
        boolean locked = false;
        try {
            locked = schedLock.tryLock(Math.max(0L, lockWaitMs), TimeUnit.MILLISECONDS);
        } catch (InterruptedException ignored) {
            Thread.currentThread().interrupt();
        }
        SessionResult result;
        String message;
        try {
            if (locked) {
                commitPendingLeaseLocked(activeThreadState);
            }
            if (finished || workerResultWritten) {
                return null;
            }
            ThreadState activeSt = activeThreadState;
            Thread stuck = activeSt != null ? activeSt.javaThread : fallbackThread;
            String tid = activeSt != null ? activeSt.tid : "T0";
            StackTraceElement[] frames = new StackTraceElement[0];
            if (stuck != null) {
                try {
                    frames = stuck.getStackTrace();
                } catch (Throwable ignored) {
                }
            }
            String name = (this.targetName != null && !this.targetName.isEmpty()) ? this.targetName : config.targetName;
            long steps = step;
            String where = RewindWallTimeout.where(tid, stuck != null ? stuck.getName() : null, frames,
                    RewindWallTimeout.STACK_FRAMES);
            message = RewindWallTimeout.message(wallTimeoutMs, RewindWallTimeout.phase(this.targetReached, name),
                    steps, where);
            FailureInfo priorAbort = this.abortFailure;
            if (locked) {
                flushLogsQuietly();
                materializeAndFlushEventLogLocked();
                result = buildResultLocked(null);
            } else {
                if (eventLog != null) {
                    try {
                        eventLog.materializeIfDeferred();
                    } catch (IOException ignored) {
                    }
                    eventLog.flushIfOpen();
                }
                result = new SessionResult();
                result.runDir = config.runDir;
                result.status = priorAbort != null ? abortStatus : "timeout";
                result.exitCode = 1;
                result.steps = steps;
                result.virtualTimeNs = virtualTimeNs;
                result.eventCount = eventLog != null ? eventLog.getEventCount() : 0L;
                result.eventHash = eventLog != null ? eventLog.getEventHash() : "";
                result.targetReached = this.targetReached;
                result.targetName = name;
                result.targetEntry = this.targetEntry;
                result.assertionEntry = this.assertionEntry;
                result.causalBoundaryReached = this.causalBoundaryReached;
                result.hadUnmanaged = hadUnmanaged;
                result.replayable = replayable;
                result.firstBlocker = this.firstBlocker;
            }
            RewindWallTimeout.apply(result, priorAbort, message, steps, tid,
                    RewindWallTimeout.firstUserFrame(frames), where);
        } finally {
            if (locked) {
                schedLock.unlock();
            }
        }
        synchronized (workerResultLock) {
            if (finished || workerResultWritten) {
                return null;
            }
            if (config.workerResultPath != null) {
                writeWorkerResultQuietly(config.workerResultPath, result);
            }
            workerResultWritten = true;
            resultPublishedLatch.countDown();
        }
        return message;
    }

    public static boolean isAssertionThrowable(Throwable t) {
        if (t == null) {
            return false;
        }
        if (t instanceof AssertionError) {
            return true;
        }
        for (Class<?> cur = t.getClass(); cur != null && cur != Object.class; cur = cur.getSuperclass()) {
            String name = cur.getName();
            if (name.startsWith("org.opentest4j.")
                    || (name.startsWith("org.scalatest.exceptions.")
                        && (name.contains("TestFailed") || name.contains("Assertion")))
                    || "junit.framework.AssertionFailedError".equals(name)
                    || "org.junit.ComparisonFailure".equals(name)) {
                return true;
            }
        }
        return false;
    }

    private static String formatFirstFrame(Throwable t) {
        if (t == null) {
            return null;
        }
        StackTraceElement[] frames = t.getStackTrace();
        if (frames == null || frames.length == 0) {
            return null;
        }
        return frames[0].toString();
    }

    private static String formatCompactStackTrace(Throwable t, int maxFrames) {
        if (t == null) {
            return null;
        }
        StringBuilder sb = new StringBuilder();
        Throwable cur = t;
        int depth = 0;
        while (cur != null && depth < 3) {
            if (depth > 0) {
                sb.append("\nCaused by: ");
            }
            sb.append(cur.getClass().getName());
            if (cur.getMessage() != null) {
                sb.append(": ").append(cur.getMessage());
            }
            StackTraceElement[] frames = cur.getStackTrace();
            int limit = Math.min(frames.length, maxFrames);
            for (int i = 0; i < limit; i++) {
                sb.append("\n\tat ").append(frames[i]);
            }
            if (frames.length > limit) {
                sb.append("\n\t... ").append(frames.length - limit).append(" more");
            }
            cur = cur.getCause();
            depth++;
        }
        return sb.toString();
    }

    private SessionResult buildResultLocked(Throwable testFailure) {
        SessionResult r = new SessionResult();
        r.runDir = config.runDir;
        r.steps = step;
        r.virtualTimeNs = virtualTimeNs;
        r.eventCount = eventLog != null ? eventLog.getEventCount() : 0L;
        r.eventHash = eventLog != null ? eventLog.getEventHash() : "";
        r.durationMs = Math.max(0L, (System.nanoTime() - wallStartNs) / 1_000_000L);
        r.firstConcurrentStep = firstConcurrentStep;
        r.lastConcurrentStep = lastConcurrentStep;
        r.hadUnmanaged = hadUnmanaged;
        r.hadExternalIo = hadExternalIo;
        r.replayable = replayable;
        applyArtifactErrorLocked(r);
        List<String> sortedUnmanaged = new ArrayList<>(observedUnmanagedThreadNames);
        Collections.sort(sortedUnmanaged);
        r.unmanagedThreadsObserved = sortedUnmanaged.size();
        r.unmanagedThreadNames = Collections.unmodifiableList(sortedUnmanaged);
        r.agentProtocolVersion = 1;
        r.targetReached = this.targetReached;
        r.targetName = (this.targetName != null && !this.targetName.isEmpty()) ? this.targetName : config.targetName;
        r.conflictCause = this.conflictCause;
        r.partiallyControlled = this.partiallyControlled;
        r.adoptedThreadsCount = this.adoptedThreadsCount;
        r.ignoredThreadsCount = this.ignoredThreadsCount;
        r.lateForeignAsyncTasks = this.lateForeignAsyncTasks;
        r.lateForeignAsyncFirstLoc = this.lateForeignAsyncFirstLoc;
        r.pendingAsyncTasksAtEnd = Math.max(0, this.pendingExternalAsyncTasks);
        r.queueDelayMaxMs = getEffectiveQueueDelayMaxMs();
        r.targetEntry = this.targetEntry;
        r.assertionEntry = this.assertionEntry;
        r.causalBoundaryReached = this.causalBoundaryReached;
        boolean isAbortThrowable = (testFailure instanceof RewindAbortError);
        // F-FRAME-11: zero tests executed is typed non-evidence: never a pass, never a product failure.
        boolean noTests = abortFailure == null && testFailure instanceof RewindNoTestsExecuted;
        r.validCompletion = this.targetReached && this.abortFailure == null && !isAbortThrowable && !noTests;
        if (noTests) {
            r.targetReached = false;
        }

        if (abortFailure != null) {
            r.status = abortStatus;
            r.exitCode = "divergence".equals(abortStatus) ? 2 : 1;
            r.failure = abortFailure;
        } else if (noTests) {
            r.status = "error";
            r.exitCode = 1;
            r.failure = failureFromThrowable(testFailure);
            r.failure.kind = RewindNoTestsExecuted.FAILURE_KIND;
            r.failure.message = String.valueOf(testFailure.getMessage());
            this.firstBlocker = null; // endSession echoed the no-tests throwable as a setup blocker; it is not one
        } else if (testFailure != null) {
            r.status = classifyThrowableStatus(testFailure);
            r.exitCode = "divergence".equals(r.status) ? 2 : 1;
            r.failure = failureFromThrowable(testFailure);
        } else {
            r.status = "pass";
            r.exitCode = 0;
        }
        if (testFailure != null) {
            r.failureClass = testFailure.getClass().getName();
            r.failureMessage = testFailure.getMessage() != null ? testFailure.getMessage() : testFailure.toString();
            r.stackTrace = formatCompactStackTrace(testFailure, 20);
        } else if (abortFailure != null) {
            r.failureClass = abortFailure.kind;
            r.failureMessage = abortFailure.message;
        }
        if (!r.validCompletion && !noTests && this.firstBlocker == null
                && (testFailure != null || abortFailure != null)) {
            FirstBlockerInfo fb = new FirstBlockerInfo();
            fb.phase = this.targetReached ? "target" : "setup";
            fb.className = r.targetName;
            if (testFailure != null) {
                fb.exceptionType = testFailure.getClass().getName();
                fb.message = testFailure.getMessage() != null ? testFailure.getMessage() : testFailure.toString();
                fb.stackTop = formatFirstFrame(testFailure);
            } else {
                fb.exceptionType = abortFailure.kind;
                fb.message = abortFailure.message;
                if (abortFailure.locFunction != null && !abortFailure.locFunction.isEmpty()) {
                    fb.stackTop = abortFailure.locFunction
                            + (abortFailure.locLine != null ? (":" + abortFailure.locLine) : "");
                }
            }
            this.firstBlocker = fb;
        }
        r.firstBlocker = this.firstBlocker;
        if (r.failure != null && stepCostExpiredWhileRunnable) {
            String marker = stepCostExpiredDetail.startsWith("timing_margin sleep_starved")
                    ? stepCostExpiredDetail
                    : "timing_margin";
            if (r.failure.detail == null || r.failure.detail.isEmpty()) {
                r.failure.detail = marker;
            } else if (!r.failure.detail.contains("timing_margin")) {
                r.failure.detail = r.failure.detail + "; " + marker;
            }
        }
        applyInstrumentationCoverage(r);
        return r;
    }

    /**
     * Attaches the coverage ledger. A pass whose own application classes could not be instrumented
     * explored no interleavings inside them, so it is reported as an instrumentation abort rather than a
     * clean pass. Library gaps keep the verdict and are only surfaced.
     */
    static void applyInstrumentationCoverage(SessionResult r) {
        List<RewindInstrumentationCoverage.Gap> gaps = RewindInstrumentationCoverage.snapshot();
        if (gaps.isEmpty()) {
            return;
        }
        r.instrumentationGaps = gaps;
        r.instrumentationGapCount = RewindInstrumentationCoverage.totalCount();
        if (!"pass".equals(r.status)) {
            return;
        }
        List<String> appClasses = new ArrayList<>();
        String firstReason = null;
        for (RewindInstrumentationCoverage.Gap g : gaps) {
            if (g.isUninstrumented() && RewindInstrumentationCoverage.isApplicationClass(g, r.targetName)) {
                appClasses.add(g.className.replace('/', '.'));
                if (firstReason == null) firstReason = g.reason;
            }
        }
        if (appClasses.isEmpty()) {
            return;
        }
        StringBuilder msg = new StringBuilder();
        msg.append(appClasses.size()).append(" application class(es) could not be instrumented: ");
        for (int i = 0; i < appClasses.size() && i < 5; i++) {
            if (i > 0) msg.append(", ");
            msg.append(appClasses.get(i));
            if (i == 0 && firstReason != null && !firstReason.isEmpty()) {
                msg.append(" (").append(firstReason).append(')');
            }
        }
        if (appClasses.size() > 5) msg.append(", ...");
        msg.append("; interleavings inside them were not explored");
        if (firstReason != null
                && firstReason.startsWith(RewindInstrumentationCoverage.UNSUPPORTED_CLASS_VERSION)) {
            msg.append(". Compile with --release ")
                    .append(RewindInstrumentationCoverage.javaRelease(
                            RewindInstrumentationCoverage.MAX_SUPPORTED_CLASS_MAJOR))
                    .append(" or older.");
        }
        FailureInfo info = new FailureInfo();
        info.kind = "instrumentation_abort";
        info.message = msg.toString();
        info.thread = "T0";
        r.status = "error";
        r.exitCode = 1;
        r.validCompletion = false;
        r.failure = info;
        r.failureClass = "InstrumentationGap";
        r.failureMessage = info.message;
    }

    private FailureInfo failureFromThrowable(Throwable t) {
        FailureInfo info = new FailureInfo();
        info.kind = isAssertionThrowable(t) ? "assertion" : "exception";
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
        } catch (IOException e) {
            noteArtifactErrorLocked("schedule.bin", e);
        }
        try {
            if (eventLog != null) eventLog.close();
        } catch (IOException e) {
            noteArtifactErrorLocked("events.jsonl", e);
        }
    }

    public static void writeWorkerResultQuietly(Path path, SessionResult result) {
        if (path == null || result == null) {
            return;
        }
        Path tmp = null;
        try {
            String json = formatWorkerResultJson(result);
            Path parent = path.getParent();
            if (parent != null) Files.createDirectories(parent);
            // Atomic publish: the CLI may read this file after the worker died mid-teardown (warm pool
            // recovery), so it must never see a half-written result. One temp file per writer (F-RTSOUND-16).
            tmp = path.resolveSibling(path.getFileName() + ".tmp." + Thread.currentThread().getId()
                    + "." + System.nanoTime());
            RewindCompat.writeUtf8(tmp, json);
            try {
                Files.move(tmp, path, java.nio.file.StandardCopyOption.REPLACE_EXISTING,
                        java.nio.file.StandardCopyOption.ATOMIC_MOVE);
            } catch (java.nio.file.AtomicMoveNotSupportedException e) {
                Files.move(tmp, path, java.nio.file.StandardCopyOption.REPLACE_EXISTING);
            }
        } catch (IOException ignored) {
            try {
                if (tmp != null) Files.deleteIfExists(tmp);
            } catch (IOException ignoredToo) {
            }
        }
    }

    private static void writeBranchPointsQuietly(
            Path path,
            String runId,
            long totalBranchPoints,
            List<BranchPointEntry> entries
    ) {
        try {
            String json = formatBranchPointsJson(runId, totalBranchPoints, entries);
            Path parent = path.getParent();
            if (parent != null) Files.createDirectories(parent);
            RewindCompat.writeUtf8(path, json);
        } catch (IOException ignored) {
        }
    }

    public static String formatBranchPointsJson(
            String runId,
            long totalBranchPoints,
            List<BranchPointEntry> entries
    ) {
        List<BranchPointEntry> list = entries != null ? entries : Collections.<BranchPointEntry>emptyList();
        boolean truncated = totalBranchPoints > list.size();
        StringBuilder sb = new StringBuilder(Math.max(128, list.size() * 96));
        sb.append("{\"schemaVersion\":\"rewind-branch-points/v1\"");
        sb.append(",\"runId\":");
        EventLog.appendJsonString(sb, runId != null ? runId : "");
        sb.append(",\"totalBranchPoints\":").append(Long.toUnsignedString(totalBranchPoints));
        sb.append(",\"truncated\":").append(truncated);
        sb.append(",\"branchPoints\":[");
        for (int i = 0; i < list.size(); i++) {
            if (i > 0) sb.append(",");
            BranchPointEntry bp = list.get(i);
            sb.append("{\"step\":").append(Long.toUnsignedString(bp.step));
            sb.append(",\"chosenTid\":").append(bp.chosenTid);
            sb.append(",\"alternatives\":[");
            for (int j = 0; j < bp.alternatives.length; j++) {
                if (j > 0) sb.append(",");
                sb.append(bp.alternatives[j]);
            }
            sb.append("],\"loc\":");
            EventLog.appendJsonString(sb, bp.loc);
            sb.append(",\"op\":");
            EventLog.appendJsonString(sb, bp.op);
            sb.append("}");
        }
        sb.append("]}\n");
        return sb.toString();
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
        if (r.firstConcurrentStep != null) {
            sb.append(",\"firstConcurrentStep\":").append(Long.toUnsignedString(r.firstConcurrentStep));
        }
        if (r.lastConcurrentStep != null) {
            sb.append(",\"lastConcurrentStep\":").append(Long.toUnsignedString(r.lastConcurrentStep));
        }
        if (r.hadUnmanaged) {
            sb.append(",\"hadUnmanaged\":true");
        }
        if (r.hadExternalIo) {
            sb.append(",\"hadExternalIo\":true");
        }
        sb.append(",\"replayable\":").append(r.replayable);
        if (r.artifactError != null) {
            sb.append(",\"artifactError\":");
            EventLog.appendJsonString(sb, r.artifactError);
        }
        sb.append(",\"agentProtocolVersion\":").append(r.agentProtocolVersion);
        sb.append(",\"targetReached\":").append(r.targetReached);
        sb.append(",\"targetEntry\":").append(r.targetEntry);
        sb.append(",\"assertionEntry\":").append(r.assertionEntry);
        sb.append(",\"causalBoundaryReached\":").append(r.causalBoundaryReached);
        sb.append(",\"validCompletion\":").append(r.validCompletion);
        if (r.failureClass != null) {
            sb.append(",\"failureClass\":");
            EventLog.appendJsonString(sb, r.failureClass);
        }
        if (r.failureMessage != null) {
            sb.append(",\"failureMessage\":");
            EventLog.appendJsonString(sb, r.failureMessage);
        }
        if (r.stackTrace != null) {
            sb.append(",\"stackTrace\":");
            EventLog.appendJsonString(sb, r.stackTrace);
        }
        if (r.firstBlocker != null) {
            FirstBlockerInfo fb = r.firstBlocker;
            sb.append(",\"firstBlocker\":{");
            sb.append("\"phase\":");
            if (fb.phase == null) sb.append("null"); else EventLog.appendJsonString(sb, fb.phase);
            sb.append(",\"className\":");
            if (fb.className == null) sb.append("null"); else EventLog.appendJsonString(sb, fb.className);
            sb.append(",\"exceptionType\":");
            if (fb.exceptionType == null) sb.append("null"); else EventLog.appendJsonString(sb, fb.exceptionType);
            sb.append(",\"message\":");
            if (fb.message == null) sb.append("null"); else EventLog.appendJsonString(sb, fb.message);
            sb.append(",\"stackTop\":");
            if (fb.stackTop == null) sb.append("null"); else EventLog.appendJsonString(sb, fb.stackTop);
            sb.append("}");
        }
        if (r.instrumentationGaps != null && !r.instrumentationGaps.isEmpty()) {
            sb.append(",\"instrumentationGaps\":{\"count\":").append(r.instrumentationGapCount);
            sb.append(",\"gaps\":[");
            for (int i = 0; i < r.instrumentationGaps.size(); i++) {
                RewindInstrumentationCoverage.Gap g = r.instrumentationGaps.get(i);
                if (i > 0) sb.append(",");
                sb.append("{\"class\":");
                EventLog.appendJsonString(sb, g.className);
                sb.append(",\"kind\":");
                EventLog.appendJsonString(sb, g.kind);
                sb.append(",\"reason\":");
                EventLog.appendJsonString(sb, g.reason);
                sb.append(",\"phase\":");
                EventLog.appendJsonString(sb, g.phase);
                sb.append(",\"codeSource\":");
                EventLog.appendJsonString(sb, g.codeSource);
                sb.append(",\"application\":")
                        .append(RewindInstrumentationCoverage.isApplicationClass(g, r.targetName));
                sb.append("}");
            }
            sb.append("]}");
        }
        if (r.targetName != null && !r.targetName.isEmpty()) {
            sb.append(",\"targetName\":");
            EventLog.appendJsonString(sb, r.targetName);
        }
        if (r.conflictCause != null && !r.conflictCause.isEmpty()) {
            sb.append(",\"conflictCause\":");
            EventLog.appendJsonString(sb, r.conflictCause);
        }
        sb.append(",\"unmanagedThreadsObserved\":").append(r.unmanagedThreadsObserved);
        sb.append(",\"partiallyControlled\":").append(r.partiallyControlled);
        sb.append(",\"adoptedThreadsCount\":").append(r.adoptedThreadsCount);
        sb.append(",\"ignoredThreadsCount\":").append(r.ignoredThreadsCount);
        sb.append(",\"queueDelayMaxMs\":").append(r.queueDelayMaxMs);
        sb.append(",\"unmanagedThreadNames\":[");
        if (r.unmanagedThreadNames != null) {
            for (int i = 0; i < r.unmanagedThreadNames.size(); i++) {
                if (i > 0) sb.append(",");
                EventLog.appendJsonString(sb, r.unmanagedThreadNames.get(i));
            }
        }
        sb.append("]");
        if (r.survivingThreads != null && !r.survivingThreads.isEmpty()) {
            sb.append(",\"survivingThreads\":[");
            for (int i = 0; i < r.survivingThreads.size(); i++) {
                if (i > 0) sb.append(",");
                EventLog.appendJsonString(sb, r.survivingThreads.get(i));
            }
            sb.append("]");
        }
        if (r.retireReason != null) {
            sb.append(",\"retireReason\":");
            EventLog.appendJsonString(sb, r.retireReason);
        }
        if (r.lateForeignAsyncTasks > 0) {
            sb.append(",\"lateForeignAsyncTasks\":").append(r.lateForeignAsyncTasks);
            sb.append(",\"lateForeignAsyncFirstLoc\":");
            EventLog.appendJsonString(sb, r.lateForeignAsyncFirstLoc != null ? r.lateForeignAsyncFirstLoc : "");
        }
        if (r.pendingAsyncTasksAtEnd > 0) {
            sb.append(",\"pendingAsyncTasksAtEnd\":").append(r.pendingAsyncTasksAtEnd);
        }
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
            if (f.detail != null && !f.detail.isEmpty()) {
                sb.append(",\"detail\":");
                EventLog.appendJsonString(sb, f.detail);
            }
            sb.append("}");
        }
        sb.append("}\n");
        return sb.toString();
    }
}
