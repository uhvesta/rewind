package dev.rewind.agent;

import dev.rewind.rt.EventLog;
import dev.rewind.rt.RewindNetworkBoundary;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import dev.rewind.rt.RewindScheduler.Strategy;
import dev.rewind.rt.RewindStaticMutationTracker;
import dev.rewind.rt.RewindWallTimeout;
import dev.rewind.rt.SplitMix64;
import dev.rewind.rt.StateSnapshot;

import java.io.BufferedReader;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.io.PrintStream;
import java.lang.annotation.Annotation;
import java.lang.reflect.AccessibleObject;
import java.lang.reflect.Constructor;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.lang.reflect.Modifier;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.Comparator;
import java.util.Enumeration;
import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Properties;
import java.util.Set;
import java.util.TimeZone;

/**
 * Standalone worker entrypoint invoked by `rewindjvm` CLI:
 * `java -javaagent:rewind-agent.jar -cp <cp> dev.rewind.agent.RewindRunner`
 * Reads REWIND_CONFIG JSON, runs ClassName#methodName (JUnit or plain), writes .worker_result.json.
 * Supports `--server` persistent warm-worker JSON-RPC mode over stdin/stdout.
 */
public final class RewindRunner {
    private static final int EXPECTED_PROTOCOL_VERSION = 1;
    private static final long CLASSPATH_SHUFFLE_SALT = 0x524557494E444350L;
    private static final long DEFAULT_WALL_TIMEOUT_MS = 120_000L;
    private static final long PARENT_GUARD_POLL_MS = 500L;
    private static volatile long activeWarmRunStartNs = 0L;
    private static volatile long activeWarmRunWallTimeoutMs = -1L;
    /** Warm run teardown start (target returned); 0 = not in teardown. Cleared after the RPC line is flushed. */
    private static volatile long activeWarmTeardownStartNs = 0L;
    /** Warm teardown deadline (endSession, rollback, loader close, RPC write); the worker halts itself past it. */
    static final String WARM_TEARDOWN_TIMEOUT_PROPERTY = "rewind.warmTeardownTimeoutMs";
    static final long DEFAULT_WARM_TEARDOWN_TIMEOUT_MS = 10_000L;
    static final String WARM_SESSION_JOIN_TIMEOUT_PROPERTY = "rewind.warmSessionJoinTimeoutMs";
    static final long DEFAULT_WARM_SESSION_JOIN_TIMEOUT_MS = 2_000L;
    static final int TEARDOWN_HALT_EXIT_CODE = 137;
    private static volatile Thread activeWarmSessionThread = null;
    static volatile Runnable warmSessionPostBodyTestHook = null;
    private static ParentLastUserClassLoader sharedUndoLoader = null;
    /** {@link #sharedUndoLoaderKey()} at the time {@link #sharedUndoLoader} was created. */
    private static String sharedUndoLoaderKey = null;

    private static final class TrackCCliDefaults {
        Boolean portIsolation;
        Integer portRangeBase;
        Integer portRangeSize;
        Integer portRangeStart;
        Integer portRangeEnd;
        Long netIdleTimeoutMs;
        final List<String> faultSpecs = new ArrayList<>();
        Long turboPrefixUntilStep;
    }

    private static final String[] PARENT_FIRST_PREFIXES = {
            "java.",
            "javax.",
            "jdk.",
            "sun.",
            "com.sun.",
            "org.w3c.",
            "org.xml.",
            "org.ietf.",
            "dev.rewind.",
            "org.junit.",
            "junit.",
            "org.opentest4j.",
            "org.apiguardian.",
            "org.testng.",
            "com.beust.",
            "net.bytebuddy.",
            "org.mockito."
    };

    private RewindRunner() {}

    public static void main(String[] args) {
        // F-RTSOUND-02: this JVM (one-shot or warm worker) belongs to the runner, so an abort that cannot unwind
        // may write its result and halt the process.
        RewindScheduler.markRunnerOwnedProcess();
        boolean forceJunit = false;
        boolean serverFlag = false;
        String cliConfigPath = null;
        String cliTarget = null;
        String cliTargetKind = null;
        boolean hasOneShotArg = false;

        boolean cliCollectionShuffle = false;
        boolean cliCheckStaticMutation = false;
        boolean cliDetectPortLeaks = false;
        boolean cliDetectCheckThenAct = false;
        boolean cliDetectFragileAsserts = false;
        boolean cliPassFast = false;
        Long cliFirstConcurrentStep = null;
        Long cliLastConcurrentStep = null;
        String cliStrategy = null;
        Long cliStepCostNs = null;
        Integer cliSleepJitterPct = null;
        boolean cliFailOnUnmanaged = false;
        String cliUnmanagedPolicy = null;
        String cliExecutorDescriptors = null;
        Long cliQueueDelayMaxMs = null;
        Long cliQueueDelayMs = null;
        Long cliQueueDelaySeed = null;
        Long cliForcedStep = null;
        Integer cliForcedTid = null;
        Integer cliForcedHoldSteps = null;
        Boolean cliSharedFieldsOnly = null;
        Boolean cliRecordBranchPoints = null;
        TrackCCliDefaults cliTrackC = new TrackCCliDefaults();

        for (int i = 0; i < args.length; i++) {
            String arg = args[i];
            if ("--junit".equals(arg)) {
                forceJunit = true;
            } else if ("--server".equals(arg)) {
                serverFlag = true;
            } else if ("--collection-shuffle".equals(arg)) {
                cliCollectionShuffle = true;
            } else if ("--check-static-mutation".equals(arg)) {
                cliCheckStaticMutation = true;
            } else if ("--detect-port-leaks".equals(arg)) {
                cliDetectPortLeaks = true;
            } else if ("--detect-check-then-act".equals(arg)) {
                cliDetectCheckThenAct = true;
            } else if ("--detect-fragile-asserts".equals(arg)) {
                cliDetectFragileAsserts = true;
            } else if ("--pass-fast".equals(arg)) {
                cliPassFast = true;
            } else if ("--config".equals(arg) && i + 1 < args.length) {
                cliConfigPath = args[++i];
                hasOneShotArg = true;
            } else if (arg.startsWith("--config=")) {
                cliConfigPath = arg.substring("--config=".length());
                hasOneShotArg = true;
            } else if ("--main".equals(arg) && i + 1 < args.length) {
                cliTarget = args[++i];
                cliTargetKind = "main";
                hasOneShotArg = true;
            } else if (frameworkKindForFlag(arg) != null && i + 1 < args.length) {
                cliTargetKind = frameworkKindForFlag(arg);
                cliTarget = args[++i];
                hasOneShotArg = true;
            } else if ("--first-concurrent-step".equals(arg) && i + 1 < args.length) {
                cliFirstConcurrentStep = Long.parseLong(args[++i]);
            } else if (arg.startsWith("--first-concurrent-step=")) {
                cliFirstConcurrentStep = Long.parseLong(arg.substring("--first-concurrent-step=".length()));
            } else if ("--last-concurrent-step".equals(arg) && i + 1 < args.length) {
                cliLastConcurrentStep = Long.parseLong(args[++i]);
            } else if (arg.startsWith("--last-concurrent-step=")) {
                cliLastConcurrentStep = Long.parseLong(arg.substring("--last-concurrent-step=".length()));
            } else if ("--strategy".equals(arg) && i + 1 < args.length) {
                cliStrategy = args[++i];
            } else if (arg.startsWith("--strategy=")) {
                cliStrategy = arg.substring("--strategy=".length());
            } else if ("--step-cost-ns".equals(arg) && i + 1 < args.length) {
                cliStepCostNs = Long.parseLong(args[++i]);
            } else if (arg.startsWith("--step-cost-ns=")) {
                cliStepCostNs = Long.parseLong(arg.substring("--step-cost-ns=".length()));
            } else if ("--sleep-jitter-pct".equals(arg) && i + 1 < args.length) {
                cliSleepJitterPct = Integer.parseInt(args[++i]);
            } else if (arg.startsWith("--sleep-jitter-pct=")) {
                cliSleepJitterPct = Integer.parseInt(arg.substring("--sleep-jitter-pct=".length()));
            } else if ("--fail-on-unmanaged".equals(arg)) {
                cliFailOnUnmanaged = true;
            } else if ("--unmanaged".equals(arg) && i + 1 < args.length) {
                cliUnmanagedPolicy = args[++i];
            } else if (arg.startsWith("--unmanaged=")) {
                cliUnmanagedPolicy = arg.substring("--unmanaged=".length());
            } else if ("--executors".equals(arg) && i + 1 < args.length) {
                cliExecutorDescriptors = args[++i];
            } else if (arg.startsWith("--executors=")) {
                cliExecutorDescriptors = arg.substring("--executors=".length());
            } else if ("--queue-delay-max-ms".equals(arg) && i + 1 < args.length) {
                cliQueueDelayMaxMs = Long.parseLong(args[++i].trim());
            } else if (arg.startsWith("--queue-delay-max-ms=")) {
                cliQueueDelayMaxMs = Long.parseLong(arg.substring("--queue-delay-max-ms=".length()).trim());
            } else if ("--queue-delay-ms".equals(arg) && i + 1 < args.length) {
                cliQueueDelayMs = Long.parseLong(args[++i].trim());
            } else if (arg.startsWith("--queue-delay-ms=")) {
                cliQueueDelayMs = Long.parseLong(arg.substring("--queue-delay-ms=".length()).trim());
            } else if ("--queue-delay-seed".equals(arg) && i + 1 < args.length) {
                cliQueueDelaySeed = parseSeedLong(args[++i].trim());
            } else if (arg.startsWith("--queue-delay-seed=")) {
                cliQueueDelaySeed = parseSeedLong(arg.substring("--queue-delay-seed=".length()).trim());
            } else if ("--forced-step".equals(arg) && i + 1 < args.length) {
                cliForcedStep = Long.parseLong(args[++i].trim());
            } else if (arg.startsWith("--forced-step=")) {
                cliForcedStep = Long.parseLong(arg.substring("--forced-step=".length()).trim());
            } else if ("--forced-tid".equals(arg) && i + 1 < args.length) {
                cliForcedTid = parseTidIntOrNull(args[++i]);
            } else if (arg.startsWith("--forced-tid=")) {
                cliForcedTid = parseTidIntOrNull(arg.substring("--forced-tid=".length()));
            } else if ("--forced-hold-steps".equals(arg) && i + 1 < args.length) {
                cliForcedHoldSteps = Integer.valueOf(Math.max(1, Integer.parseInt(args[++i].trim())));
            } else if (arg.startsWith("--forced-hold-steps=")) {
                cliForcedHoldSteps = Integer.valueOf(Math.max(1, Integer.parseInt(
                        arg.substring("--forced-hold-steps=".length()).trim())));
            } else if ("--shared-fields-only".equals(arg)) {
                cliSharedFieldsOnly = Boolean.TRUE;
            } else if (arg.startsWith("--shared-fields-only=")) {
                Boolean b = parseBoolOrNull(arg.substring("--shared-fields-only=".length()));
                if (b == null) {
                    throw new IllegalArgumentException("Invalid --shared-fields-only value: " + arg);
                }
                cliSharedFieldsOnly = b;
            } else if ("--record-branch-points".equals(arg)) {
                cliRecordBranchPoints = Boolean.TRUE;
            } else if (arg.startsWith("--record-branch-points=")) {
                Boolean b = parseBoolOrNull(arg.substring("--record-branch-points=".length()));
                if (b == null) {
                    throw new IllegalArgumentException("Invalid --record-branch-points value: " + arg);
                }
                cliRecordBranchPoints = b;
            } else if ("--port-isolation".equals(arg)) {
                cliTrackC.portIsolation = Boolean.TRUE;
            } else if (arg.startsWith("--port-isolation=")) {
                Boolean b = parseBoolOrNull(arg.substring("--port-isolation=".length()));
                if (b == null) {
                    throw new IllegalArgumentException("Invalid --port-isolation value: " + arg);
                }
                cliTrackC.portIsolation = b;
            } else if ("--port-range-base".equals(arg) && i + 1 < args.length) {
                cliTrackC.portRangeBase = Integer.valueOf(Integer.parseInt(args[++i].trim()));
            } else if (arg.startsWith("--port-range-base=")) {
                cliTrackC.portRangeBase = Integer.valueOf(
                        Integer.parseInt(arg.substring("--port-range-base=".length()).trim()));
            } else if ("--port-range-size".equals(arg) && i + 1 < args.length) {
                cliTrackC.portRangeSize = Integer.valueOf(Integer.parseInt(args[++i].trim()));
            } else if (arg.startsWith("--port-range-size=")) {
                cliTrackC.portRangeSize = Integer.valueOf(
                        Integer.parseInt(arg.substring("--port-range-size=".length()).trim()));
            } else if ("--port-range-start".equals(arg) && i + 1 < args.length) {
                cliTrackC.portRangeStart = Integer.valueOf(Integer.parseInt(args[++i].trim()));
            } else if (arg.startsWith("--port-range-start=")) {
                cliTrackC.portRangeStart = Integer.valueOf(
                        Integer.parseInt(arg.substring("--port-range-start=".length()).trim()));
            } else if ("--port-range-end".equals(arg) && i + 1 < args.length) {
                cliTrackC.portRangeEnd = Integer.valueOf(Integer.parseInt(args[++i].trim()));
            } else if (arg.startsWith("--port-range-end=")) {
                cliTrackC.portRangeEnd = Integer.valueOf(
                        Integer.parseInt(arg.substring("--port-range-end=".length()).trim()));
            } else if ("--net-idle-timeout-ms".equals(arg) && i + 1 < args.length) {
                cliTrackC.netIdleTimeoutMs = Long.valueOf(Long.parseLong(args[++i].trim()));
            } else if (arg.startsWith("--net-idle-timeout-ms=")) {
                cliTrackC.netIdleTimeoutMs = Long.valueOf(
                        Long.parseLong(arg.substring("--net-idle-timeout-ms=".length()).trim()));
            } else if ("--fault-spec".equals(arg) && i + 1 < args.length) {
                cliTrackC.faultSpecs.add(args[++i]);
            } else if (arg.startsWith("--fault-spec=")) {
                cliTrackC.faultSpecs.add(arg.substring("--fault-spec=".length()));
            } else if ("--turbo-prefix-until-step".equals(arg) && i + 1 < args.length) {
                cliTrackC.turboPrefixUntilStep = Long.valueOf(Long.parseLong(args[++i].trim()));
            } else if (arg.startsWith("--turbo-prefix-until-step=")) {
                cliTrackC.turboPrefixUntilStep = Long.valueOf(
                        Long.parseLong(arg.substring("--turbo-prefix-until-step=".length()).trim()));
            } else if (!arg.startsWith("--") && cliTarget == null) {
                cliTarget = arg;
                hasOneShotArg = true;
            }
        }

        long parentPid = resolveParentPid();
        long wallTimeoutMs = resolveWallTimeoutMs();

        String configPathEnv = System.getenv("REWIND_CONFIG");
        boolean hasEnvConfig = !isBlank(configPathEnv);
        if (serverFlag || (!hasOneShotArg && !hasEnvConfig
                && (parseEnvBool("REWIND_WARM_WORKER") || parseEnvBool("REWIND_JVM_WARM_WORKER")))) {
            startParentGuard(parentPid, wallTimeoutMs, true);
            int code = runWarmWorkerLoop(cliTrackC);
            System.exit(code);
            return;
        }

        SessionConfig config;
        String target = null;
        String targetKind = forceJunit ? "junit" : (cliTargetKind != null ? cliTargetKind : "auto");
        String effectiveConfigPath = !isBlank(cliConfigPath)
                ? cliConfigPath
                : (hasEnvConfig ? configPathEnv : null);
        String rawConfigJson = null;
        Map<String, Object> configMap = null;
        try {
            if (effectiveConfigPath != null) {
                rawConfigJson = readUtf8(Paths.get(effectiveConfigPath));
                configMap = parseJsonObject(rawConfigJson);
                config = buildConfig(configMap);
                target = strVal(configMap.get("target"));
                if (target == null && cliTarget != null) {
                    target = cliTarget;
                }
                String tk = strVal(configMap.get("targetKind"));
                if (tk != null && !forceJunit && cliTargetKind == null) {
                    targetKind = tk;
                }
            } else {
                config = buildEnvConfig();
                target = cliTarget;
            }
            if (target != null) {
                config.targetName = target;
            }
            if (config.runDir == null) {
                Path fallbackRd = resolveFallbackRunDir(configMap, rawConfigJson, effectiveConfigPath);
                if (fallbackRd != null) {
                    config.runDir = fallbackRd;
                    config.workerResultPath = fallbackRd.resolve(".worker_result.json");
                }
            }
            if (cliCollectionShuffle) config.collectionShuffle = true;
            if (cliCheckStaticMutation) config.checkStaticMutation = true;
            if (cliDetectPortLeaks) config.detectPortLeaks = true;
            if (cliDetectCheckThenAct) config.detectCheckThenAct = true;
            if (cliDetectFragileAsserts) config.detectFragileAsserts = true;
            if (cliPassFast) config.passFast = true;
            if (cliFirstConcurrentStep != null) config.firstConcurrentStep = cliFirstConcurrentStep;
            if (cliLastConcurrentStep != null) config.lastConcurrentStep = cliLastConcurrentStep;
            if (!isBlank(cliStrategy)) config.strategy = Strategy.parse(cliStrategy);

            String propStepCost = System.getProperty("rewind.stepCostNs");
            if (!isBlank(propStepCost)) config.stepCostNs = Long.parseLong(propStepCost.trim());
            String propSleepJitter = System.getProperty("rewind.sleepJitterPct");
            if (!isBlank(propSleepJitter)) config.sleepJitterPct = Integer.parseInt(propSleepJitter.trim());
            String propUnmanaged = System.getProperty("rewind.unmanaged");
            if (!isBlank(propUnmanaged)) {
                config.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.parse(propUnmanaged.trim());
                if (config.unmanagedPolicy == RewindScheduler.UnmanagedThreadPolicy.FAIL) {
                    config.failOnUnmanaged = true;
                }
            }
            String propFailUnmanaged = System.getProperty("rewind.failOnUnmanaged");
            if (!isBlank(propFailUnmanaged)) {
                config.failOnUnmanaged = "true".equalsIgnoreCase(propFailUnmanaged.trim())
                        || "1".equals(propFailUnmanaged.trim());
                if (config.failOnUnmanaged) {
                    config.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.FAIL;
                }
            }
            String propExecutors = System.getProperty("rewind.executors");
            if (!isBlank(propExecutors)) {
                config.executorDescriptors = propExecutors.trim();
            }
            String propQueueDelayMaxMs = System.getProperty("rewind.queueDelayMaxMs");
            if (!isBlank(propQueueDelayMaxMs)) {
                config.queueDelayMaxMs = Long.parseLong(propQueueDelayMaxMs.trim());
            }
            String propQueueDelayMs = System.getProperty("rewind.queueDelayMs");
            if (!isBlank(propQueueDelayMs)) {
                config.queueDelayMs = Long.parseLong(propQueueDelayMs.trim());
            }
            String propQueueDelaySeed = System.getProperty("rewind.queueDelaySeed");
            if (!isBlank(propQueueDelaySeed)) {
                config.queueDelaySeed = parseSeedLong(propQueueDelaySeed.trim());
            }
            String propScaleSite = System.getProperty("rewind.sleepScaleSite");
            if (isBlank(propScaleSite)) propScaleSite = System.getProperty("rewind.sleepSite");
            if (!isBlank(propScaleSite)) config.sleepScaleSite = propScaleSite.trim();
            String propScaleFactor = System.getProperty("rewind.sleepScaleFactor");
            if (isBlank(propScaleFactor)) propScaleFactor = System.getProperty("rewind.sleepScale");
            if (!isBlank(propScaleFactor)) config.sleepScaleFactor = propScaleFactor.trim();

            String propEpochMs = System.getProperty("rewind.clockEpochMs");
            if (isBlank(propEpochMs)) {
                propEpochMs = System.getProperty("rewind.virtualEpochMs");
            }
            if (!isBlank(propEpochMs)) {
                config.clockEpochMs = Long.parseLong(propEpochMs.trim());
            } else {
                String propEpochNs = System.getProperty("rewind.clockEpochNs");
                if (!isBlank(propEpochNs)) {
                    config.clockEpochMs = Math.floorDiv(Long.parseLong(propEpochNs.trim()), 1_000_000L);
                }
            }

            String propForcedStep = System.getProperty("rewind.forcedStep");
            if (!isBlank(propForcedStep)) config.forcedStep = Long.parseLong(propForcedStep.trim());
            String propForcedTid = System.getProperty("rewind.forcedTid");
            if (!isBlank(propForcedTid)) config.forcedTid = parseTidIntOrNull(propForcedTid);
            String propForcedHoldSteps = System.getProperty("rewind.forcedHoldSteps");
            if (!isBlank(propForcedHoldSteps)) {
                config.forcedHoldSteps = Math.max(1, Integer.parseInt(propForcedHoldSteps.trim()));
            }
            String propSharedFieldsOnly = System.getProperty("rewind.sharedFieldsOnly");
            if (!isBlank(propSharedFieldsOnly)) {
                Boolean b = parseBoolOrNull(propSharedFieldsOnly);
                if (b != null) {
                    config.sharedFieldsOnly = b.booleanValue();
                }
            }
            String propRecordBranchPoints = System.getProperty("rewind.recordBranchPoints");
            if (!isBlank(propRecordBranchPoints)) {
                Boolean b = parseBoolOrNull(propRecordBranchPoints);
                if (b != null) {
                    config.recordBranchPoints = b;
                }
            }
            applyTrackCSyspropFallbacks(config, null, null);
            applyWave2BConfigAndSysprops(config, configMap, null);

            if (configMap != null) {
                String gran = strVal(configMap.get("granularity"));
                if (!isBlank(gran)) {
                    System.setProperty("rewind.granularity", gran.trim());
                }
                Boolean ls = parseBoolOrNull(configMap.get("lineSteps"));
                if (ls != null) {
                    System.setProperty("rewind.lineSteps", Boolean.toString(ls.booleanValue()));
                }
                System.setProperty("rewind.staleReads", Boolean.toString(config.staleReads));
            }

            if (cliStepCostNs != null) config.stepCostNs = cliStepCostNs;
            if (cliSleepJitterPct != null) config.sleepJitterPct = cliSleepJitterPct;
            if (!isBlank(cliUnmanagedPolicy)) {
                config.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.parse(cliUnmanagedPolicy);
                if (config.unmanagedPolicy == RewindScheduler.UnmanagedThreadPolicy.FAIL) {
                    config.failOnUnmanaged = true;
                }
            }
            if (cliFailOnUnmanaged) {
                config.failOnUnmanaged = true;
                config.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.FAIL;
            }
            if (!isBlank(cliExecutorDescriptors)) {
                config.executorDescriptors = cliExecutorDescriptors.trim();
            }
            if (!isBlank(config.executorDescriptors)) {
                System.setProperty("rewind.executors", config.executorDescriptors);
            }
            if (cliQueueDelayMaxMs != null) config.queueDelayMaxMs = cliQueueDelayMaxMs;
            if (cliQueueDelayMs != null) config.queueDelayMs = cliQueueDelayMs;
            if (cliQueueDelaySeed != null) config.queueDelaySeed = cliQueueDelaySeed;
            if (cliForcedStep != null) config.forcedStep = cliForcedStep;
            if (cliForcedTid != null) config.forcedTid = cliForcedTid;
            if (cliForcedHoldSteps != null) config.forcedHoldSteps = cliForcedHoldSteps.intValue();
            if (cliSharedFieldsOnly != null) config.sharedFieldsOnly = cliSharedFieldsOnly.booleanValue();
            if (cliRecordBranchPoints != null) config.recordBranchPoints = cliRecordBranchPoints;
            applyTrackCCliOverrides(config, cliTrackC, null, null);
        } catch (Throwable t) {
            System.err.println("[rewind-runner] Configuration error: " + t.getMessage());
            t.printStackTrace(System.err);
            Path fallbackRunDir = resolveFallbackRunDir(configMap, rawConfigJson, effectiveConfigPath);
            String fallbackTarget = target != null
                    ? target
                    : resolveFallbackTarget(configMap, rawConfigJson, cliTarget);
            String msg = t.getMessage() != null ? t.getMessage() : t.toString();
            writeHarnessError(fallbackRunDir, null, fallbackTarget, "config_error", msg, 2);
            System.err.flush();
            System.out.flush();
            System.exit(2);
            return;
        }

        String bootstrapCause = RewindAgent.getBootstrapConflictCause();
        if (bootstrapCause != null) {
            String bootstrapMsg = RewindAgent.getBootstrapConflictMessage();
            System.err.println("[rewind-runner] Bootstrap conflict (" + bootstrapCause + "): " + bootstrapMsg);
            writeHarnessError(config.runDir, config.workerResultPath, target, bootstrapCause, bootstrapMsg, 2);
            System.err.flush();
            System.out.flush();
            System.exit(2);
            return;
        }

        String mismatchMsg = checkProtocolMismatch(configMap, null);
        if (mismatchMsg != null) {
            System.err.println("[rewind-runner] " + mismatchMsg);
            writeHarnessError(config.runDir, config.workerResultPath, target, "protocol_mismatch", mismatchMsg, 2);
            System.err.flush();
            System.out.flush();
            System.exit(2);
            return;
        }

        if (isBlank(target)) {
            System.err.println("[rewind-runner] Missing target");
            writeHarnessError(config.runDir, config.workerResultPath, target, "config_error", "Missing target", 2);
            System.err.flush();
            System.out.flush();
            System.exit(2);
            return;
        }
        config.haltOnUnwindTimeout = true;

        guardResultPath = config.workerResultPath != null
                ? config.workerResultPath
                : (config.runDir != null ? config.runDir.resolve(".worker_result.json") : null);
        guardTarget = target;
        startParentGuard(parentPid, wallTimeoutMs, false);
        if (resolveStdinSentinel()) {
            startStdinSentinel();
        }

        RewindScheduler sched = null;
        Thread shutdownHook = null;
        Throwable failure = null;
        int exitCode = 0;
        try {
            try {
                sched = RewindScheduler.startSession(config);
                final RewindScheduler schedRef = sched;
                shutdownHook = new Thread(() -> {
                    if (schedRef != null) {
                        schedRef.emergencyShutdownFlush(null);
                    }
                }, "rewind-shutdown-flush");
                RewindScheduler.registerRuntimeInternalThread(shutdownHook);
                Runtime.getRuntime().addShutdownHook(shutdownHook);
            } catch (Throwable t) {
                Throwable unwrapped = unwrap(t);
                System.err.println("[rewind-runner] Harness setup error: " + unwrapped.getMessage());
                unwrapped.printStackTrace(System.err);
                String msg = unwrapped.getMessage() != null ? unwrapped.getMessage() : unwrapped.toString();
                writeHarnessError(config.runDir, config.workerResultPath, target, "harness_setup_error", msg, 2);
                exitCode = 2;
                return;
            }
            try {
                runTarget(target, targetKind);
            } catch (Throwable t) {
                failure = unwrap(t);
                failure.printStackTrace(System.err);
            }
        } finally {
            if (sched != null) {
                exitCode = endSessionSafely(sched, failure);
            }
            if (shutdownHook != null) {
                try {
                    Runtime.getRuntime().removeShutdownHook(shutdownHook);
                } catch (IllegalStateException ignored) {
                }
            }
            System.out.flush();
            System.err.flush();
            exitProcess(exitCode);
        }
    }

    private static void exitProcess(final int exitCode) {
        if (!RewindAgent.getForeignAgentLocations().isEmpty()) {
            Thread exitGuard = new Thread(new Runnable() {
                @Override
                public void run() {
                    try {
                        Thread.sleep(5000L);
                    } catch (InterruptedException ignored) {
                    }
                    Runtime.getRuntime().halt(exitCode);
                }
            }, "rewind-exit-guard");
            exitGuard.setDaemon(true);
            RewindScheduler.registerRuntimeInternalThread(exitGuard);
            exitGuard.start();
            System.exit(exitCode);
            return;
        }
        Runtime.getRuntime().halt(exitCode);
    }

    private static int runWarmWorkerLoop(TrackCCliDefaults cliTrackC) {
        PrintStream rpcOut = System.out;
        PrintStream rpcErr = System.err;
        InputStream rpcIn = System.in;
        Thread rpcThread = Thread.currentThread();
        String origThreadName = rpcThread.getName();
        if ("main".equals(origThreadName)) {
            rpcThread.setName("rewind-warm-rpc");
        }
        RewindScheduler.registerRuntimeInternalThread(rpcThread);
        try (BufferedReader reader = new BufferedReader(new InputStreamReader(rpcIn, StandardCharsets.UTF_8))) {
            String line;
            while ((line = reader.readLine()) != null) {
                String trimmed = line.trim();
                if (trimmed.isEmpty()) {
                    continue;
                }
                Map<String, Object> req;
                try {
                    req = parseJsonObject(trimmed);
                } catch (Throwable t) {
                    writeRpcError(rpcOut, "Invalid JSON request: " + t.getMessage());
                    continue;
                }
                String op = strVal(req.get("op"));
                if ("ping".equalsIgnoreCase(op)) {
                    String pingRequestId = strVal(req.get("requestId"));
                    if (pingRequestId != null) {
                        StringBuilder pong = new StringBuilder(128);
                        pong.append("{\"op\":\"pong\",\"ok\":true,\"agentProtocolVersion\":2,\"supportsRequestId\":true,\"requestId\":");
                        EventLog.appendJsonString(pong, pingRequestId);
                        pong.append("}\n");
                        rpcOut.print(pong.toString());
                    } else {
                        rpcOut.print("{\"op\":\"pong\",\"ok\":true,\"agentProtocolVersion\":2,\"supportsRequestId\":true}\n");
                    }
                    rpcOut.flush();
                } else if ("shutdown".equalsIgnoreCase(op)) {
                    rpcOut.print("{\"op\":\"shutdown\",\"ok\":true}\n");
                    rpcOut.flush();
                    return 0;
                } else if ("run".equalsIgnoreCase(op)) {
                    executeWarmRun(req, rpcIn, rpcOut, rpcErr, cliTrackC);
                } else {
                    writeRpcError(rpcOut, "Unsupported warm worker op: " + op, strVal(req.get("requestId")));
                }
            }
            return 0;
        } catch (Throwable t) {
            t.printStackTrace(rpcErr);
            return 1;
        } finally {
            if (!origThreadName.equals(rpcThread.getName())) {
                rpcThread.setName(origThreadName);
            }
        }
    }

    @SuppressWarnings("unchecked")
    private static void executeWarmRun(
            Map<String, Object> req,
            InputStream rpcIn,
            PrintStream rpcOut,
            PrintStream rpcErr,
            TrackCCliDefaults cliTrackC) {
        String requestId = strVal(req.get("requestId"));
        Properties savedProps = new Properties();
        savedProps.putAll(System.getProperties());
        TimeZone rawSavedTz = TimeZone.getDefault();
        TimeZone savedTz = rawSavedTz != null ? (TimeZone) rawSavedTz.clone() : null;
        Locale savedLocale = Locale.getDefault();
        Locale savedFormatLocale = Locale.getDefault(Locale.Category.FORMAT);
        Locale savedDisplayLocale = Locale.getDefault(Locale.Category.DISPLAY);
        ClassLoader savedTccl = Thread.currentThread().getContextClassLoader();
        WarmGlobals savedGlobals = WarmGlobals.capture();
        String finalizationError = null;
        String globalsRetireReason = null;

        ParentLastUserClassLoader runLoader = null;
        boolean useStaticUndoLog = false;
        boolean undoEpochStarted = false;
        RewindScheduler sched = null;
        SessionResult result = null;
        Throwable failure = null;
        String internalError = null;
        Path fallbackRunDir = null;
        String fallbackTarget = null;
        Map<String, Object> configMap = null;
        Map<String, Object> envMap = null;
        String rawConfigJson = null;
        String cfgPath = strVal(req.get("configPath"));
        boolean startSessionAttempted = false;
        Thread sessionThread = null;
        String sessionThreadRetireReason = null;

        try {
            // JVM-08: keep RPC stdin isolated from user code and setup errors; restored in finally.
            System.setIn(isolatedEmptyInputStream());
            Object cfgObj = req.get("config");
            if (cfgObj instanceof Map<?, ?>) {
                configMap = (Map<String, Object>) cfgObj;
            } else if (!isBlank(cfgPath)) {
                rawConfigJson = readUtf8(Paths.get(cfgPath));
                configMap = parseJsonObject(rawConfigJson);
            } else {
                configMap = req;
            }

            if (configMap != null) {
                String rd = strVal(configMap.get("runDir"));
                if (!isBlank(rd)) {
                    fallbackRunDir = Paths.get(rd.trim());
                }
                fallbackTarget = strVal(configMap.get("target"));
            }

            envMap = req.get("env") instanceof Map<?, ?>
                    ? (Map<String, Object>) req.get("env")
                    : null;
            if (fallbackRunDir == null && envMap != null) {
                String envRd = strVal(envMap.get("REWIND_RUN_DIR"));
                if (!isBlank(envRd)) {
                    fallbackRunDir = Paths.get(envRd.trim());
                }
            }

            SessionConfig config = buildConfig(configMap);
            config.haltOnUnwindTimeout = false;
            if (config.runDir == null && fallbackRunDir != null) {
                config.runDir = fallbackRunDir;
                config.workerResultPath = config.runDir.resolve(".worker_result.json");
            }

            if (envMap != null) {
                if (configMap.get("unmanagedBlockMs") == null) {
                    String uBlock = strVal(envMap.get("REWIND_UNMANAGED_BLOCK_MS"));
                    if (!isBlank(uBlock)) {
                        config.unmanagedBlockMs = Long.parseLong(uBlock.trim());
                    }
                }
                if (configMap.get("timezone") == null) {
                    String tz = strVal(envMap.get("TZ"));
                    if (!isBlank(tz)) {
                        config.timezone = tz.trim();
                    }
                }
                String granEnv = strVal(envMap.get("REWIND_GRANULARITY"));
                if (!isBlank(granEnv) && configMap.get("granularity") == null) {
                    System.setProperty("rewind.granularity", granEnv.trim());
                }
                if (configMap.get("stepCostNs") == null) {
                    String stepCostEnv = strOrNumVal(envMap.get("REWIND_STEP_COST_NS"));
                    if (!isBlank(stepCostEnv)) {
                        config.stepCostNs = Long.parseLong(stepCostEnv.trim());
                    }
                }
                if (configMap.get("sleepJitterPct") == null) {
                    String jitterEnv = strOrNumVal(envMap.get("REWIND_SLEEP_JITTER_PCT"));
                    if (!isBlank(jitterEnv)) {
                        config.sleepJitterPct = Integer.parseInt(jitterEnv.trim());
                    }
                }
                if (configMap.get("unmanagedPolicy") == null && configMap.get("unmanaged_policy") == null) {
                    String unmanagedEnv = strVal(envMap.get("REWIND_UNMANAGED"));
                    if (isBlank(unmanagedEnv)) {
                        unmanagedEnv = strVal(envMap.get("REWIND_UNMANAGED_POLICY"));
                    }
                    if (!isBlank(unmanagedEnv)) {
                        config.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.parse(unmanagedEnv);
                        if (config.unmanagedPolicy == RewindScheduler.UnmanagedThreadPolicy.FAIL) {
                            config.failOnUnmanaged = true;
                        }
                    }
                }
                if (configMap.get("failOnUnmanaged") == null) {
                    Object fuObj = envMap.get("REWIND_FAIL_ON_UNMANAGED");
                    if (fuObj instanceof Boolean) {
                        config.failOnUnmanaged = (Boolean) fuObj;
                    } else {
                        String fuEnv = strVal(fuObj);
                        if (!isBlank(fuEnv)) {
                            config.failOnUnmanaged = "true".equalsIgnoreCase(fuEnv.trim()) || "1".equals(fuEnv.trim());
                        }
                    }
                    if (config.failOnUnmanaged) {
                        config.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.FAIL;
                    }
                }
                if (configMap.get("executorDescriptors") == null) {
                    String executorsEnv = strVal(envMap.get("REWIND_EXECUTORS"));
                    if (isBlank(executorsEnv)) {
                        executorsEnv = strVal(envMap.get("REWIND_EXECUTOR_DESCRIPTORS"));
                    }
                    if (!isBlank(executorsEnv)) {
                        config.executorDescriptors = executorsEnv.trim();
                    }
                }
                if (configMap.get("queueDelayMaxMs") == null) {
                    Long qdMaxEnv = parseLongOrNull(envMap.get("REWIND_QUEUE_DELAY_MAX_MS"));
                    if (qdMaxEnv != null) {
                        config.queueDelayMaxMs = qdMaxEnv;
                    }
                }
                if (configMap.get("queueDelayMs") == null) {
                    Long qdEnv = parseLongOrNull(envMap.get("REWIND_QUEUE_DELAY_MS"));
                    if (qdEnv != null) {
                        config.queueDelayMs = qdEnv;
                    }
                }
                if (configMap.get("queueDelaySeed") == null) {
                    Long qdSeedEnv = parseSeedLongOrNull(envMap.get("REWIND_QUEUE_DELAY_SEED"));
                    if (qdSeedEnv != null) {
                        config.queueDelaySeed = qdSeedEnv;
                    }
                }
                if (configMap.get("sleepScaleSite") == null && configMap.get("sleepSite") == null) {
                    String siteEnv = strVal(envMap.get("REWIND_SLEEP_SCALE_SITE"));
                    if (isBlank(siteEnv)) {
                        siteEnv = strVal(envMap.get("REWIND_SLEEP_SITE"));
                    }
                    if (!isBlank(siteEnv)) {
                        config.sleepScaleSite = siteEnv.trim();
                    }
                }
                if (configMap.get("sleepScaleFactor") == null && configMap.get("sleepScale") == null) {
                    String factorEnv = strOrNumVal(envMap.get("REWIND_SLEEP_SCALE_FACTOR"));
                    if (isBlank(factorEnv)) {
                        factorEnv = strOrNumVal(envMap.get("REWIND_SLEEP_SCALE"));
                    }
                    if (!isBlank(factorEnv)) {
                        config.sleepScaleFactor = factorEnv.trim();
                    }
                }
                if (configMap.get("clockEpochMs") == null
                        && configMap.get("virtualEpochMs") == null
                        && configMap.get("clockEpochNs") == null
                        && configMap.get("clockEpochPreset") == null
                        && configMap.get("clockEpoch") == null) {
                    Long envEpochMs = parseLongOrNull(envMap.get("REWIND_CLOCK_EPOCH_MS"));
                    if (envEpochMs == null) {
                        envEpochMs = parseLongOrNull(envMap.get("REWIND_VIRTUAL_EPOCH_MS"));
                    }
                    if (envEpochMs != null) {
                        config.clockEpochMs = envEpochMs;
                    } else {
                        Long envEpochNs = parseLongOrNull(envMap.get("REWIND_CLOCK_EPOCH_NS"));
                        if (envEpochNs != null) {
                            config.clockEpochMs = Math.floorDiv(envEpochNs, 1_000_000L);
                        }
                    }
                }
                if (configMap.get("forkFromStep") == null) {
                    Long forkStepEnv = parseLongOrNull(envMap.get("REWIND_FORK_FROM_STEP"));
                    if (forkStepEnv != null) {
                        config.forkFromStep = forkStepEnv;
                    }
                }
                if (configMap.get("forcedStep") == null) {
                    Long forcedStepEnv = parseLongOrNull(envMap.get("REWIND_FORCED_STEP"));
                    if (forcedStepEnv != null) {
                        config.forcedStep = forcedStepEnv;
                    }
                }
                if (configMap.get("forcedTid") == null) {
                    Integer forcedTidEnv = parseTidIntOrNull(envMap.get("REWIND_FORCED_TID"));
                    if (forcedTidEnv != null) {
                        config.forcedTid = forcedTidEnv;
                    }
                }
                if (configMap.get("forcedHoldSteps") == null) {
                    Long fhsEnv = parseLongOrNull(envMap.get("REWIND_FORCED_HOLD_STEPS"));
                    if (fhsEnv != null) {
                        config.forcedHoldSteps = Math.max(1, (int) Math.min(Integer.MAX_VALUE, fhsEnv.longValue()));
                    }
                }
                if (configMap.get("sharedFieldsOnly") == null) {
                    Boolean sfoEnv = parseBoolOrNull(envMap.get("REWIND_SHARED_FIELDS_ONLY"));
                    if (sfoEnv != null) {
                        config.sharedFieldsOnly = sfoEnv.booleanValue();
                    }
                }
                if (configMap.get("recordBranchPoints") == null) {
                    Boolean rbpEnv = parseBoolOrNull(envMap.get("REWIND_RECORD_BRANCH_POINTS"));
                    if (rbpEnv != null) {
                        config.recordBranchPoints = rbpEnv;
                    }
                }
                if (configMap.get("portIsolation") == null) {
                    Boolean piEnv = parseBoolOrNull(envMap.get("REWIND_PORT_ISOLATION"));
                    if (piEnv != null) {
                        config.portIsolation = piEnv;
                    }
                }
                if (configMap.get("portRangeStart") == null) {
                    Long prsEnv = parseLongOrNull(envMap.get("REWIND_PORT_RANGE_START"));
                    if (prsEnv != null) {
                        config.portRangeStart = Integer.valueOf(clampPort(prsEnv.longValue()));
                    }
                }
                if (configMap.get("portRangeEnd") == null) {
                    Long preEnv = parseLongOrNull(envMap.get("REWIND_PORT_RANGE_END"));
                    if (preEnv != null) {
                        config.portRangeEnd = Integer.valueOf(clampPort(preEnv.longValue()));
                    }
                }
                if (configMap.get("netIdleTimeoutMs") == null) {
                    Long nitEnv = parseLongOrNull(envMap.get("REWIND_NET_IDLE_TIMEOUT_MS"));
                    if (nitEnv != null && nitEnv.longValue() >= 0L) {
                        config.netIdleTimeoutNs = msToNs(nitEnv.longValue());
                    }
                }
                if (configMap.get("faultSpecs") == null && configMap.get("faultSpec") == null) {
                    String fsEnv = strVal(envMap.get("REWIND_FAULT_SPEC"));
                    if (isBlank(fsEnv)) {
                        fsEnv = strVal(envMap.get("REWIND_FAULT_SPECS"));
                    }
                    if (!isBlank(fsEnv)) {
                        config.faultSpecs.clear();
                        config.faultSpecs.addAll(RewindNetworkBoundary.parseFaultSpecString(fsEnv));
                    }
                }
                if (configMap.get("turboPrefixUntilStep") == null) {
                    Long tpEnv = parseLongOrNull(envMap.get("REWIND_TURBO_PREFIX_UNTIL_STEP"));
                    if (tpEnv != null && tpEnv.longValue() >= 0L) {
                        config.turboPrefixUntilStep = tpEnv.longValue();
                    }
                }
            }
            applyForcedAndFilterSyspropFallbacks(config, configMap, envMap);
            applyTrackCSyspropFallbacks(config, configMap, envMap);
            applyTrackCCliOverrides(config, cliTrackC, configMap, envMap);
            applyWave2BConfigAndSysprops(config, configMap, envMap);

            long perRunWallTimeoutMs = -1L;
            Long cfgWallTimeout = longVal(configMap.get("wallTimeoutMs"));
            if (cfgWallTimeout != null) {
                perRunWallTimeoutMs = cfgWallTimeout > 0L ? cfgWallTimeout : 0L;
            } else if (envMap != null) {
                String envWallTimeout = strOrNumVal(envMap.get("REWIND_WALL_TIMEOUT_MS"));
                if (!isBlank(envWallTimeout)) {
                    long parsed = Long.parseLong(envWallTimeout.trim());
                    perRunWallTimeoutMs = parsed > 0L ? parsed : 0L;
                }
            }

            String gran = strVal(configMap.get("granularity"));
            if (!isBlank(gran)) {
                System.setProperty("rewind.granularity", gran.trim());
            }
            Boolean ls = parseBoolOrNull(configMap.get("lineSteps"));
            if (ls != null) {
                System.setProperty("rewind.lineSteps", Boolean.toString(ls.booleanValue()));
            }
            System.setProperty("rewind.staleReads", Boolean.toString(config.staleReads));
            if (!isBlank(config.executorDescriptors)) {
                System.setProperty("rewind.executors", config.executorDescriptors);
            } else if (configMap != null && configMap.get("executorDescriptors") != null) {
                System.setProperty("rewind.executors", "");
            }

            String target = strVal(configMap.get("target"));
            if (target != null) {
                config.targetName = target;
                fallbackTarget = target;
            }

            String bootstrapCause = RewindAgent.getBootstrapConflictCause();
            String mismatchMsg = bootstrapCause == null ? checkProtocolMismatch(configMap, envMap) : null;
            if (bootstrapCause != null) {
                result = writeHarnessError(
                        config.runDir,
                        config.workerResultPath,
                        target,
                        bootstrapCause,
                        RewindAgent.getBootstrapConflictMessage(),
                        2);
            } else if (mismatchMsg != null) {
                result = writeHarnessError(
                        config.runDir,
                        config.workerResultPath,
                        target,
                        "protocol_mismatch",
                        mismatchMsg,
                        2);
            } else if (isBlank(target)) {
                result = writeHarnessError(
                        config.runDir,
                        config.workerResultPath,
                        null,
                        "config_error",
                        "Missing target in warm run request",
                        2);
            } else {
                String tk = strVal(configMap.get("targetKind"));
                String targetKind = !isBlank(tk) ? tk : "auto";

                boolean shuffleCp = Boolean.TRUE.equals(boolVal(configMap.get("shuffleClasspath")));
                useStaticUndoLog = Boolean.getBoolean("rewind.staticUndoLog") && !shuffleCp;
                if (useStaticUndoLog) {
                    // A1:WW-01: classes the shared loader already defined keep the bytecode of their first
                    // transformation; a request with another transform configuration or classpath needs a new loader.
                    String undoLoaderKey = sharedUndoLoaderKey();
                    if (sharedUndoLoader != null && !undoLoaderKey.equals(sharedUndoLoaderKey)) {
                        closeSharedUndoLoader();
                        RewindStaticMutationTracker.clearRegistry();
                    }
                    if (sharedUndoLoader == null) {
                        sharedUndoLoader = new ParentLastUserClassLoader(
                                RewindRunner.class.getClassLoader(),
                                null);
                        sharedUndoLoaderKey = undoLoaderKey;
                    }
                    runLoader = sharedUndoLoader;
                } else {
                    runLoader = new ParentLastUserClassLoader(
                            RewindRunner.class.getClassLoader(),
                            shuffleCp ? config.seed : null);
                }

                OutputStream nullOut = new OutputStream() {
                    @Override
                    public void write(int b) {}

                    @Override
                    public void write(byte[] b, int off, int len) {}
                };
                PrintStream sink = new PrintStream(nullOut, false, StandardCharsets.UTF_8.name());
                System.setOut(sink);
                System.setErr(sink);

                final SessionConfig sessionConfig = config;
                final String sessionTarget = target;
                final String sessionTargetKind = targetKind;
                final boolean sessionUseStaticUndoLog = useStaticUndoLog;
                final ClassLoader sessionBaseTccl = savedTccl;
                final ClassLoader sessionRunLoader = runLoader;
                final java.util.concurrent.CountDownLatch bodyFinished =
                        new java.util.concurrent.CountDownLatch(1);
                final java.util.concurrent.atomic.AtomicReference<RewindScheduler> schedRef =
                        new java.util.concurrent.atomic.AtomicReference<>();
                final java.util.concurrent.atomic.AtomicReference<Throwable> failureRef =
                        new java.util.concurrent.atomic.AtomicReference<>();
                final java.util.concurrent.atomic.AtomicReference<Throwable> setupErrRef =
                        new java.util.concurrent.atomic.AtomicReference<>();
                final java.util.concurrent.atomic.AtomicBoolean undoStartedRef =
                        new java.util.concurrent.atomic.AtomicBoolean(false);

                // JVM-05: execute each warm session on a disposable runner thread so runner-thread name,
                // per-thread UncaughtExceptionHandler, and application ThreadLocals never leak across warm runs.
                // Start the session with the persistent parent TCCL so long-lived runtime hooks/daemons never
                // inherit or pin the per-run child ClassLoader, then switch to runLoader for user execution.
                sessionThread = new Thread(null, new Runnable() {
                    @Override
                    public void run() {
                        try {
                            RewindScheduler s = RewindScheduler.startSession(sessionConfig);
                            schedRef.set(s);
                            Thread.currentThread().setContextClassLoader(sessionRunLoader);
                            try {
                                if (sessionUseStaticUndoLog) {
                                    dev.rewind.rt.RewindStaticUndoLog.beginEpoch();
                                    undoStartedRef.set(true);
                                }
                                try {
                                    runTarget(sessionTarget, sessionTargetKind);
                                } catch (Throwable t) {
                                    failureRef.set(unwrap(t));
                                }
                            } finally {
                                Thread.currentThread().setContextClassLoader(sessionBaseTccl);
                            }
                        } catch (Throwable t) {
                            setupErrRef.set(t);
                        } finally {
                            bodyFinished.countDown();
                            Runnable postBodyHook = warmSessionPostBodyTestHook;
                            if (postBodyHook != null) {
                                try {
                                    postBodyHook.run();
                                } catch (Throwable ignored) {
                                }
                            }
                        }
                    }
                }, "main");
                sessionThread.setContextClassLoader(savedTccl);
                sessionThread.setDaemon(false);

                activeWarmRunWallTimeoutMs = perRunWallTimeoutMs;
                long warmStartNs = System.nanoTime();
                activeWarmRunStartNs = warmStartNs == 0L ? 1L : warmStartNs;
                activeWarmSessionThread = sessionThread;
                startSessionAttempted = true;
                sessionThread.start();
                awaitWarmSessionBody(sessionThread, bodyFinished);

                sched = schedRef.get();
                failure = failureRef.get();
                undoEpochStarted = undoStartedRef.get();
                Throwable setupErr = setupErrRef.get();
                if (setupErr != null) {
                    throw setupErr;
                }
            }
        } catch (Throwable t) {
            Throwable unwrapped = unwrap(t);
            if (sched != null) {
                failure = unwrapped;
            } else {
                internalError = unwrapped.getMessage() != null ? unwrapped.getMessage() : unwrapped.toString();
                if (fallbackRunDir == null) {
                    fallbackRunDir = resolveFallbackRunDir(configMap, rawConfigJson, cfgPath);
                }
                if (fallbackTarget == null) {
                    fallbackTarget = resolveFallbackTarget(configMap, rawConfigJson, null);
                }
                String cause = startSessionAttempted ? "harness_setup_error" : "config_error";
                if (fallbackRunDir != null) {
                    result = writeHarnessError(fallbackRunDir, null, fallbackTarget, cause, internalError, 2);
                } else if (startSessionAttempted) {
                    result = RewindScheduler.harnessErrorResult(null, fallbackTarget, cause, internalError, 2);
                }
            }
        } finally {
            // WARM-02/WW-08: the wall guard stays armed through teardown and the RPC write; the teardown
            // deadline starts now (see startParentGuard). Both are disarmed only after the line is flushed.
            long teardownStartNs = System.nanoTime();
            activeWarmTeardownStartNs = teardownStartNs == 0L ? 1L : teardownStartNs;
            if (sessionThread != null) {
                sessionThreadRetireReason = joinDisposableSessionThread(
                        sessionThread, resolveWarmSessionJoinTimeoutMs());
            }
            activeWarmSessionThread = null;
            if (sched != null) {
                try {
                    result = sched.endSession(failure);
                } catch (Throwable endErr) {
                    finalizationError = endErr.toString();
                    try {
                        sched.emergencyShutdownFlush(failure != null ? failure : endErr);
                    } catch (Throwable ignored) {
                    }
                    if (internalError == null) {
                        internalError = endErr.getMessage() != null ? endErr.getMessage() : endErr.toString();
                    }
                }
            }
            if (undoEpochStarted) {
                boolean clean = dev.rewind.rt.RewindStaticUndoLog.rollbackEpoch();
                if ((!clean || sessionThreadRetireReason != null) && sharedUndoLoader != null) {
                    closeSharedUndoLoader();
                }
            } else if (sessionThreadRetireReason != null && sharedUndoLoader != null) {
                closeSharedUndoLoader();
            }
            if (shouldClearStaticMutationRegistry(useStaticUndoLog, sharedUndoLoader != null)) {
                RewindStaticMutationTracker.clearRegistry();
            }
            if (runLoader != null && !useStaticUndoLog) {
                try {
                    runLoader.close();
                } catch (IOException ignored) {
                }
            }
            Thread.currentThread().setContextClassLoader(savedTccl);
            TimeZone.setDefault(savedTz != null ? (TimeZone) savedTz.clone() : null);
            Locale.setDefault(savedLocale);
            Locale.setDefault(Locale.Category.FORMAT, savedFormatLocale);
            Locale.setDefault(Locale.Category.DISPLAY, savedDisplayLocale);
            savedGlobals.restorePropertiesObject();
            Properties curProps = System.getProperties();
            curProps.clear();
            curProps.putAll(savedProps);
            try {
                if (System.in != rpcIn) {
                    System.setIn(rpcIn);
                }
            } catch (Throwable ignored) {
            }
            System.setOut(rpcOut);
            System.setErr(rpcErr);
            globalsRetireReason = savedGlobals.restore();
            if (globalsRetireReason != null && sharedUndoLoader != null) {
                closeSharedUndoLoader();
                RewindStaticMutationTracker.clearRegistry();
            }
        }

        try {
            if (result != null) {
                String retire = warmRetireReason(
                        result, finalizationError, globalsRetireReason, sessionThreadRetireReason);
                StringBuilder tail = new StringBuilder(64);
                tail.append(",\"reusable\":").append(retire == null);
                if (retire != null) {
                    tail.append(",\"retireReason\":");
                    EventLog.appendJsonString(tail, retire);
                }
                if (requestId != null) {
                    tail.append(",\"requestId\":");
                    EventLog.appendJsonString(tail, requestId);
                }
                String workerJson = RewindScheduler.formatWorkerResultJson(result).trim();
                rpcOut.print("{\"op\":\"result\",\"ok\":true,\"result\":");
                rpcOut.print(workerJson);
                rpcOut.print(tail.toString());
                rpcOut.print("}\n");
                rpcOut.flush();
            } else {
                writeRpcError(
                        rpcOut,
                        internalError != null ? internalError : "Warm run failed without result",
                        requestId);
            }
        } finally {
            activeWarmRunStartNs = 0L;
            activeWarmRunWallTimeoutMs = -1L;
            activeWarmTeardownStartNs = 0L;
        }
    }

    private static void awaitWarmSessionBody(
            Thread sessionThread,
            java.util.concurrent.CountDownLatch bodyFinished) {
        while (true) {
            try {
                if (bodyFinished.await(100L, java.util.concurrent.TimeUnit.MILLISECONDS)) {
                    return;
                }
            } catch (InterruptedException ignored) {
                Thread.currentThread().interrupt();
                return;
            }
            if (!sessionThread.isAlive()) {
                return;
            }
        }
    }

    static String joinDisposableSessionThread(Thread sessionThread, long timeoutMs) {
        if (sessionThread == null || !sessionThread.isAlive()) {
            return null;
        }
        long waitMs = Math.max(0L, timeoutMs);
        boolean callerInterrupted = Thread.interrupted();
        try {
            if (waitMs > 0L) {
                try {
                    sessionThread.join(waitMs);
                } catch (InterruptedException e) {
                    callerInterrupted = true;
                }
            }
            if (!sessionThread.isAlive()) {
                return null;
            }
            try {
                sessionThread.interrupt();
            } catch (Throwable ignored) {
            }
            if (waitMs > 0L) {
                try {
                    sessionThread.join(Math.min(100L, waitMs));
                } catch (InterruptedException e) {
                    callerInterrupted = true;
                }
            }
            if (!sessionThread.isAlive()) {
                return null;
            }
            String tName = sessionThread.getName();
            return "session_thread_survived: " + (tName != null && !tName.isEmpty() ? tName : "unknown");
        } finally {
            if (callerInterrupted) {
                Thread.currentThread().interrupt();
            }
        }
    }

    /**
     * Why the warm worker must not run another seed after this run, or null when it is as clean as a fresh JVM.
     * A plain test failure (no abort, no survivors) is clean: failing seeds must not cost a JVM start each.
     */
    static String warmRetireReason(SessionResult result, String finalizationError, String globalsReason) {
        return warmRetireReason(result, finalizationError, globalsReason, null);
    }

    static String warmRetireReason(
            SessionResult result,
            String finalizationError,
            String globalsReason,
            String sessionThreadReason) {
        if (finalizationError != null) {
            return "end_session_error: " + finalizationError;
        }
        if (result != null && result.survivingThreads != null && !result.survivingThreads.isEmpty()
                && (result.retireReason == null || "surviving_threads".equals(result.retireReason))) {
            StringBuilder sb = new StringBuilder("surviving_threads: ");
            for (int i = 0; i < result.survivingThreads.size() && i < 10; i++) {
                if (i > 0) sb.append(", ");
                sb.append(result.survivingThreads.get(i));
            }
            if (result.survivingThreads.size() > 10) {
                sb.append(", ...");
            }
            return sb.toString();
        }
        if (result != null && result.retireReason != null) {
            return result.retireReason;
        }
        if (sessionThreadReason != null) {
            return sessionThreadReason;
        }
        return globalsReason;
    }

    /**
     * JVM-global state a test can replace that a fresh JVM would not carry into the next seed. Cheap identity
     * snapshots before the run; after it, what can be put back is put back, the rest retires the worker.
     */
    public static final class WarmGlobals {
        private final Properties props;
        private final Thread.UncaughtExceptionHandler defaultUeh;
        private final InputStream in;
        private final Object securityManager;
        private final java.net.ProxySelector proxySelector;
        private final java.net.CookieHandler cookieHandler;
        private final java.net.ResponseCache responseCache;
        private final Object authenticator;
        private final boolean authenticatorKnown;
        private final Locale formatLocale;
        private final Locale displayLocale;

        private WarmGlobals() {
            this(currentAuthenticator());
        }

        private WarmGlobals(Object[] auth) {
            props = System.getProperties();
            defaultUeh = Thread.getDefaultUncaughtExceptionHandler();
            in = System.in;
            securityManager = currentSecurityManager();
            proxySelector = java.net.ProxySelector.getDefault();
            cookieHandler = java.net.CookieHandler.getDefault();
            responseCache = java.net.ResponseCache.getDefault();
            authenticatorKnown = auth != null;
            authenticator = auth != null ? auth[0] : null;
            formatLocale = Locale.getDefault(Locale.Category.FORMAT);
            displayLocale = Locale.getDefault(Locale.Category.DISPLAY);
            dev.rewind.rt.RewindHooks.resetAuthenticatorSetDefaultCalled();
        }

        public static WarmGlobals capture() {
            return new WarmGlobals();
        }

        /** Test hook simulating Java 8 ({@code authenticatorKnown == false}) or pre-populated Java 9+ state. */
        public static WarmGlobals captureForTest(boolean authenticatorKnown, Object authenticator) {
            return new WarmGlobals(authenticatorKnown ? new Object[] {authenticator} : null);
        }

        @SuppressWarnings("deprecation")
        private static Object currentSecurityManager() {
            try {
                return System.getSecurityManager();
            } catch (Throwable t) {
                return null;
            }
        }

        /** {@code {authenticator}} on Java 9+ (Authenticator.getDefault), null when it cannot be read. */
        private static Object[] currentAuthenticator() {
            try {
                Method m = java.net.Authenticator.class.getMethod("getDefault");
                return new Object[] {m.invoke(null)};
            } catch (Throwable t) {
                return null;
            }
        }

        /** Puts back the original {@link System#getProperties()} object if the test replaced it. */
        void restorePropertiesObject() {
            if (System.getProperties() != props) {
                System.setProperties(props);
            }
        }

        /** Restores what can be restored; returns a retire reason for anything that could not be, else null. */
        public String restore() {
            List<String> unfit = new ArrayList<>();
            try {
                if (Thread.getDefaultUncaughtExceptionHandler() != defaultUeh) {
                    Thread.setDefaultUncaughtExceptionHandler(defaultUeh);
                }
            } catch (Throwable t) {
                unfit.add("default_uncaught_exception_handler");
            }
            try {
                if (System.in != in) {
                    System.setIn(in);
                }
            } catch (Throwable t) {
                unfit.add("system_in");
            }
            try {
                if (java.net.ProxySelector.getDefault() != proxySelector) {
                    java.net.ProxySelector.setDefault(proxySelector);
                }
            } catch (Throwable t) {
                unfit.add("proxy_selector");
            }
            try {
                if (java.net.CookieHandler.getDefault() != cookieHandler) {
                    java.net.CookieHandler.setDefault(cookieHandler);
                }
            } catch (Throwable t) {
                unfit.add("cookie_handler");
            }
            try {
                if (java.net.ResponseCache.getDefault() != responseCache) {
                    java.net.ResponseCache.setDefault(responseCache);
                }
            } catch (Throwable t) {
                unfit.add("response_cache");
            }
            boolean authSetCalled = dev.rewind.rt.RewindHooks.consumeAuthenticatorSetDefaultCalled();
            if (authenticatorKnown) {
                try {
                    Object[] now = currentAuthenticator();
                    if (now == null || now[0] != authenticator) {
                        java.net.Authenticator.setDefault((java.net.Authenticator) authenticator);
                    }
                } catch (Throwable t) {
                    unfit.add("authenticator");
                }
            } else if (authSetCalled) {
                unfit.add("authenticator");
            }
            try {
                Locale.setDefault(Locale.Category.FORMAT, formatLocale);
                Locale.setDefault(Locale.Category.DISPLAY, displayLocale);
            } catch (Throwable t) {
                unfit.add("locale_categories");
            }
            if (currentSecurityManager() != securityManager) {
                unfit.add("security_manager");
            }
            // The runner thread starts the next seed uninterrupted, like a fresh JVM's main thread.
            Thread.interrupted();
            if (unfit.isEmpty()) {
                return null;
            }
            StringBuilder sb = new StringBuilder("jvm_global_state_changed: ");
            for (int i = 0; i < unfit.size(); i++) {
                if (i > 0) sb.append(", ");
                sb.append(unfit.get(i));
            }
            return sb.toString();
        }
    }

    private static InputStream isolatedEmptyInputStream() {
        return new InputStream() {
            @Override
            public int read() {
                return -1;
            }

            @Override
            public int read(byte[] b, int off, int len) {
                if (b == null) {
                    throw new NullPointerException();
                }
                if (off < 0 || len < 0 || len > b.length - off) {
                    throw new IndexOutOfBoundsException();
                }
                return len == 0 ? 0 : -1;
            }

            @Override
            public int available() {
                return 0;
            }

            @Override
            public void close() {
                // Keep underlying RPC stdin open across runs.
            }
        };
    }

    private static void writeRpcError(PrintStream rpcOut, String message) {
        writeRpcError(rpcOut, message, null);
    }

    private static void writeRpcError(PrintStream rpcOut, String message, String requestId) {
        StringBuilder sb = new StringBuilder(128);
        sb.append("{\"op\":\"result\",\"ok\":false,\"error\":");
        EventLog.appendJsonString(sb, message != null ? message : "unknown error");
        if (requestId != null) {
            sb.append(",\"requestId\":");
            EventLog.appendJsonString(sb, requestId);
        }
        sb.append("}\n");
        rpcOut.print(sb.toString());
        rpcOut.flush();
    }

    static void closeSharedUndoLoader() {
        if (sharedUndoLoader != null) {
            try {
                sharedUndoLoader.close();
            } catch (IOException ignored) {
            }
            sharedUndoLoader = null;
        }
        sharedUndoLoaderKey = null;
        dev.rewind.rt.RewindStaticUndoLog.clearReflectiveCache();
    }

    /**
     * A1:WW-04: static-mutation registrations are made when a class is transformed. A reused shared undo loader
     * never transforms its classes again, so its registrations must live as long as the loader does.
     */
    static boolean shouldClearStaticMutationRegistry(boolean useStaticUndoLog, boolean sharedUndoLoaderAlive) {
        return !useStaticUndoLog || !sharedUndoLoaderAlive;
    }

    /**
     * A1:WW-01: everything that decides how the shared undo loader's classes were transformed and found: the
     * transformer's own configuration fingerprint (granularity, line steps, stale reads, executors, summaries,
     * surgical BCIs, invalidated fields) plus the classpath.
     */
    static String sharedUndoLoaderKey() {
        return RewindClassTransformer.currentJarTransformFlags()
                + "|cp=" + System.getProperty("java.class.path", "");
    }

    private static final class ParentLastUserClassLoader extends URLClassLoader {
        ParentLastUserClassLoader(ClassLoader parent, Long shuffleSeed) {
            super(buildClasspathUrls(shuffleSeed), parent);
        }

        private static URL[] buildClasspathUrls(Long shuffleSeed) {
            String cp = System.getProperty("java.class.path", "");
            if (cp.isEmpty()) {
                return new URL[0];
            }
            String[] rawEntries = cp.split(File.pathSeparator);
            List<URL> nonAgent = new ArrayList<>(rawEntries.length);
            List<Boolean> isAgent = new ArrayList<>(rawEntries.length);
            List<URL> agentUrls = new ArrayList<>();
            for (String entry : rawEntries) {
                if (entry == null || entry.isEmpty()) {
                    continue;
                }
                try {
                    Path p = Paths.get(entry);
                    URL url = p.toUri().toURL();
                    String fileName = p.getFileName() != null ? p.getFileName().toString() : "";
                    boolean agent = fileName.startsWith("rewind-agent") && fileName.endsWith(".jar");
                    isAgent.add(agent);
                    if (agent) {
                        agentUrls.add(url);
                    } else {
                        nonAgent.add(url);
                    }
                } catch (Exception ignored) {
                }
            }
            if (shuffleSeed != null && nonAgent.size() > 1) {
                SplitMix64 rng = new SplitMix64(shuffleSeed ^ CLASSPATH_SHUFFLE_SALT);
                for (int i = nonAgent.size() - 1; i > 0; i--) {
                    int j = rng.nextIntBound(i + 1);
                    Collections.swap(nonAgent, i, j);
                }
            }
            List<URL> merged = new ArrayList<>(nonAgent.size() + agentUrls.size());
            int naIdx = 0;
            int agIdx = 0;
            for (boolean agent : isAgent) {
                if (agent) {
                    merged.add(agentUrls.get(agIdx++));
                } else {
                    merged.add(nonAgent.get(naIdx++));
                }
            }
            return merged.toArray(new URL[0]);
        }

        private static boolean isParentFirst(String name) {
            for (String prefix : PARENT_FIRST_PREFIXES) {
                if (name.startsWith(prefix)) {
                    return true;
                }
            }
            return false;
        }

        @Override
        protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
            synchronized (getClassLoadingLock(name)) {
                Class<?> c = findLoadedClass(name);
                if (c == null) {
                    if (isParentFirst(name)) {
                        c = super.loadClass(name, false);
                    } else {
                        try {
                            c = findClass(name);
                        } catch (ClassNotFoundException e) {
                            c = super.loadClass(name, false);
                        }
                    }
                }
                if (resolve) {
                    resolveClass(c);
                }
                return c;
            }
        }

        @Override
        public URL getResource(String name) {
            if (name != null) {
                String dotted = name.replace('/', '.');
                if (!isParentFirst(dotted)) {
                    URL local = findResource(name);
                    if (local != null) {
                        return local;
                    }
                }
            }
            return super.getResource(name);
        }

        @Override
        public Enumeration<URL> getResources(String name) throws IOException {
            LinkedHashMap<String, URL> merged = new LinkedHashMap<>();
            boolean parentFirst = name != null && isParentFirst(name.replace('/', '.'));
            if (parentFirst) {
                drainResources(parentResources(name), merged);
                drainResources(findResources(name), merged);
            } else {
                drainResources(findResources(name), merged);
                drainResources(parentResources(name), merged);
            }
            return Collections.enumeration(merged.values());
        }

        private Enumeration<URL> parentResources(String name) throws IOException {
            ClassLoader parent = getParent();
            return parent != null ? parent.getResources(name) : ClassLoader.getSystemResources(name);
        }

        private static void drainResources(Enumeration<URL> urls, Map<String, URL> merged) {
            if (urls == null) {
                return;
            }
            while (urls.hasMoreElements()) {
                URL url = urls.nextElement();
                if (url != null) {
                    String key = url.toExternalForm();
                    if (!merged.containsKey(key)) {
                        merged.put(key, url);
                    }
                }
            }
        }
    }

    private static ClassLoader effectiveUserLoader() {
        ClassLoader tccl = Thread.currentThread().getContextClassLoader();
        return tccl != null ? tccl : RewindRunner.class.getClassLoader();
    }

    /** Exit code when session finalization itself failed: a harness error, never a pass. */
    static final int FINALIZATION_ERROR_EXIT_CODE = 2;

    interface SessionFinalizer {
        SessionResult end() throws Throwable;
    }

    interface EmergencyFlush {
        void flush(Throwable cause) throws Throwable;
    }

    static int endSessionSafely(final RewindScheduler sched, final Throwable failure) {
        if (sched == null) {
            return failure == null ? 0 : 1;
        }
        SessionConfig cfg = sched.getConfig();
        return endSessionSafely(
                () -> sched.endSession(failure),
                sched::emergencyShutdownFlush,
                failure,
                cfg != null ? cfg.runDir : null,
                cfg != null ? cfg.workerResultPath : null);
    }

    /**
     * Exit code 0 only when {@code endSession} returned a result that says so. A finalization exception
     * is a harness error: non-zero exit, and a {@code harness_error} worker result when nothing was written.
     */
    static int endSessionSafely(
            SessionFinalizer finalizer,
            EmergencyFlush emergencyFlush,
            Throwable failure,
            Path runDir,
            Path workerResultPath) {
        try {
            SessionResult result = finalizer.end();
            return result != null ? result.exitCode : FINALIZATION_ERROR_EXIT_CODE;
        } catch (Throwable endErr) {
            System.err.println("[rewind-runner] Session finalization failed: " + endErr);
            endErr.printStackTrace(System.err);
            try {
                emergencyFlush.flush(failure != null ? failure : endErr);
            } catch (Throwable ignored) {
            }
            Path out = workerResultPath != null
                    ? workerResultPath
                    : (runDir != null ? runDir.resolve(".worker_result.json") : null);
            if (out != null && !Files.exists(out)) {
                String msg = "session finalization failed: "
                        + (endErr.getMessage() != null ? endErr.getMessage() : endErr.toString());
                writeHarnessError(runDir, out, null, "session_finalization_error", msg,
                        FINALIZATION_ERROR_EXIT_CODE);
            }
            return FINALIZATION_ERROR_EXIT_CODE;
        }
    }

    /** Runner flag to framework target kind: {@code --junit5}, {@code --junit4}, {@code --testng}; else null. */
    static String frameworkKindForFlag(String arg) {
        if ("--junit5".equals(arg)) return "junit5";
        if ("--junit4".equals(arg)) return "junit4";
        if ("--testng".equals(arg)) return "testng";
        return null;
    }

    /** {@code junit} = auto-detect test framework; {@code junit5|junit4|testng} = that adapter only. */
    static boolean isFrameworkKind(String targetKind) {
        return "junit".equals(targetKind) || "junit5".equals(targetKind)
                || "junit4".equals(targetKind) || "testng".equals(targetKind);
    }

    /** Message marker matched by rewind-core's target_not_reached classifier ("0 tests executed"). */
    static final class NoTestsExecutedException extends dev.rewind.rt.RewindNoTestsExecuted {
        private static final long serialVersionUID = 1L;

        NoTestsExecutedException(String message) {
            super(message);
        }
    }

    static void runTarget(String target, String targetKind) throws Throwable {
        TestRunCounts.reset();
        String name = target == null ? "" : target.trim();
        try {
            runTargetParts(target, targetKind);
        } catch (NoSuchMethodException e) {
            if (TestRunCounts.executedCount() > 0) {
                throw e; // thrown by an executed test body: a real failure
            }
            String msg = "No tests were executed for target " + name + ": " + e.getMessage()
                    + " (0 tests executed). Check the class and method name.";
            System.err.println("[rewind-runner] " + msg);
            throw new NoTestsExecutedException(msg);
        }
        int executed = TestRunCounts.executedCount();
        if (executed > 0) {
            return;
        }
        int skipped = TestRunCounts.skippedCount();
        String notes = TestRunCounts.notes();
        String reason;
        String hint;
        if (skipped > 0) {
            reason = "all " + skipped + " tests in " + name
                    + " were skipped or disabled; nothing was executed (0 tests executed)";
            hint = "Enable at least one test in the target, or pick a target whose tests run.";
        } else {
            reason = (notes.isEmpty() ? "no tests were discovered" : notes) + " (0 tests executed)";
            hint = "Target a concrete test class or Class#method that the selected framework discovers"
                    + " (--junit auto-detects JUnit Platform, JUnit 4, TestNG, sbt/ScalaTest).";
        }
        String msg = "No tests were executed for target " + (target == null ? "" : target.trim())
                + ": " + reason + ". " + hint;
        System.err.println("[rewind-runner] " + msg);
        throw new NoTestsExecutedException(msg);
    }

    private static void runTargetParts(String target, String targetKind) throws Throwable {
        String trimmed = target == null ? "" : target.trim();
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.markTargetLaunch(trimmed);
        }
        if (trimmed.indexOf(' ') >= 0 || trimmed.indexOf('\t') >= 0) {
            String[] parts = trimmed.split("\\s+");
            if (parts.length > 1) {
                if (!isFrameworkKind(targetKind) && !parts[0].contains("#")) {
                    Class<?> mainClass = loadClassOrNull(parts[0]);
                    Method mainMethod = findPublicStaticMain(mainClass);
                    if (mainMethod != null) {
                        invokeMainMethod(mainClass, mainMethod, Arrays.copyOfRange(parts, 1, parts.length));
                        return;
                    }
                }
                int firstHash = trimmed.indexOf('#');
                String singleClassCandidate = firstHash >= 0 ? trimmed.substring(0, firstHash) : trimmed;
                boolean singleClassWithSpaces = firstHash < 0 && canLoadClass(singleClassCandidate);
                if (!singleClassWithSpaces) {
                    for (String part : parts) {
                        if (!part.isEmpty()) {
                            runSingleTarget(part, targetKind);
                        }
                    }
                    return;
                }
            }
        }
        runSingleTarget(trimmed, targetKind);
    }

    private static Class<?> loadClassOrNull(String name) {
        try {
            return Class.forName(name, false, effectiveUserLoader());
        } catch (Throwable ignored) {
            return null;
        }
    }

    private static boolean canLoadClass(String name) {
        return loadClassOrNull(name) != null;
    }

    private static Method findPublicStaticMain(Class<?> clazz) {
        if (clazz == null) {
            return null;
        }
        try {
            Method m = clazz.getMethod("main", String[].class);
            int mods = m.getModifiers();
            if (Modifier.isPublic(mods) && Modifier.isStatic(mods)) {
                return m;
            }
        } catch (NoSuchMethodException ignored) {
        }
        return null;
    }

    private static void invokeMainMethod(Class<?> clazz, Method mainMethod, String[] args) throws Throwable {
        RewindScheduler sched = RewindScheduler.current();
        RewindStaticMutationTracker.Snapshot staticBefore = null;
        String testId = clazz.getName();
        if (sched != null) {
            sched.setCurrentTestId(testId);
            if (RewindScheduler.isCheckStaticMutationActive()) {
                staticBefore = RewindStaticMutationTracker.captureSnapshot();
                if (sched.getSessionStaticSnapshot() == null) {
                    sched.setSessionStaticSnapshot(staticBefore);
                }
            }
        }
        boolean startedHere = sched != null && sched.markTargetStart(testId, "main");
        boolean ok = false;
        TestRunCounts.executed();
        try {
            if ("org.testng.TestNG".equals(clazz.getName())) {
                Class<?> listenerCls = Class.forName("org.testng.ITestListener", false, clazz.getClassLoader());
                Method privateMain = clazz.getMethod("privateMain", String[].class, listenerCls);
                Object testng = privateMain.invoke(null, args, null);
                int status = (Integer) clazz.getMethod("getStatus").invoke(testng);
                if (status != 0) {
                    throw new AssertionError("org.testng.TestNG exited with status " + status);
                }
                if (sched != null) {
                    sched.markAssertionEntry(testId, null);
                }
                ok = true;
                return;
            }
            if ("org.scalatest.tools.Runner".equals(clazz.getName())) {
                Method runMethod = clazz.getMethod("run", String[].class);
                Object res = runMethod.invoke(null, (Object) args);
                if (Boolean.FALSE.equals(res)) {
                    AssertionError err = new AssertionError("ScalaTest runner reported test failure");
                    if (sched != null && RewindScheduler.isAssertionThrowable(err)) {
                        sched.markAssertionEntry(testId, err);
                    }
                    throw err;
                }
                if (sched != null) {
                    sched.markAssertionEntry(testId, null);
                }
                ok = true;
                return;
            }
            tryMakeAccessible(mainMethod);
            mainMethod.invoke(null, (Object) args);
            if (sched != null) {
                sched.markAssertionEntry(testId, null);
            }
            ok = true;
        } catch (InvocationTargetException ite) {
            Throwable unwrapped = unwrap(ite);
            if (sched != null && RewindScheduler.isAssertionThrowable(unwrapped)) {
                sched.markAssertionEntry(testId, unwrapped);
            }
            throw unwrapped;
        } finally {
            if (startedHere) {
                sched.markTargetEnd(testId, ok);
            }
            if (sched != null && staticBefore != null && RewindScheduler.isCheckStaticMutationActive()) {
                List<String> mutations = RewindStaticMutationTracker.diff(
                        staticBefore, RewindStaticMutationTracker.captureSnapshot(), testId);
                if (!mutations.isEmpty()) {
                    sched.recordStaticMutation(testId, mutations);
                }
            }
        }
    }

    private static void runSingleTarget(String target, String targetKind) throws Throwable {
        if (target.endsWith(".xml")) {
            RewindScheduler sched = RewindScheduler.current();
            Long testOrderSeed = sched != null ? sched.getConfig().testOrderSeed : null;
            boolean checkStateLeak = sched != null && sched.getConfig().checkStateLeak;
            if (!isTestNGAvailable()) {
                throw new IllegalStateException("TestNG is not available on classpath to run XML suite: " + target);
            }
            if (!TestNGInvoker.tryRunSuiteXml(target, testOrderSeed, checkStateLeak)) {
                TestRunCounts.note("TestNG suite " + target + " selected no tests");
            }
            return;
        }

        int hashIdx = target.indexOf('#');
        String className = hashIdx >= 0 ? target.substring(0, hashIdx) : target;
        String methodName = hashIdx >= 0 ? target.substring(hashIdx + 1) : null;

        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.markClassInitStart(className);
        }
        Class<?> clazz;
        try {
            clazz = Class.forName(className, true, effectiveUserLoader());
        } catch (LinkageError err) {
            if (sched != null) {
                sched.markClassInitFail(className, err);
            }
            throw err;
        }

        String gradleTaskProp = System.getProperty("rewind.gradleTask");
        boolean junitMode = isFrameworkKind(targetKind)
                || (gradleTaskProp != null && !gradleTaskProp.trim().isEmpty());
        if (methodName == null && !junitMode) {
            Method mainMethod = findPublicStaticMain(clazz);
            if (mainMethod != null) {
                invokeMainMethod(clazz, mainMethod, new String[0]);
                return;
            }
        }

        if (Modifier.isAbstract(clazz.getModifiers())) {
            String why = className + " is " + (clazz.isInterface() ? "an interface" : "an abstract class")
                    + " and cannot be run; target a concrete subclass";
            System.err.println("[rewind-runner] Skipping " + why);
            TestRunCounts.note(why);
            return;
        }

        Long testOrderSeed = sched != null ? sched.getConfig().testOrderSeed : null;
        boolean checkStateLeak = sched != null && sched.getConfig().checkStateLeak;

        if (!"junit".equals(targetKind) && isFrameworkKind(targetKind)) {
            runExplicitFramework(clazz, methodName, targetKind, testOrderSeed, checkStateLeak);
            return;
        }

        if (isJUnitPlatformEngineAvailable()
                && JUnitPlatformInvoker.tryRun(clazz, methodName, testOrderSeed, checkStateLeak)) {
            return;
        }

        if (isJUnit4Available()
                && JUnit4Invoker.tryRun(clazz, methodName, testOrderSeed, checkStateLeak)) {
            return;
        }

        if (isTestNGAvailable()
                && TestNGInvoker.tryRun(clazz, methodName, testOrderSeed, checkStateLeak)) {
            return;
        }

        if (SbtFrameworkInvoker.isSbtTestingAvailable(clazz.getClassLoader())
                && SbtFrameworkInvoker.tryRun(clazz, methodName)) {
            return;
        }

        if (isScalaTestSuite(clazz)) {
            invokeScalaTestSuite(clazz, methodName);
            return;
        }

        if (methodName == null) {
            if (!runJupiterFallbackClass(clazz, testOrderSeed, checkStateLeak)) {
                if (junitMode) {
                    System.err.println("[rewind-runner] Skipping JUnit class with 0 tests: " + className);
                    TestRunCounts.note("no JUnit Platform, JUnit 4, TestNG, sbt or ScalaTest tests found in "
                            + className);
                    return;
                }
                throw new NoSuchMethodException("No main(String[]) or @Test methods in " + className);
            }
            return;
        }

        Method targetMethod = findMethodByName(clazz, methodName);
        if (targetMethod == null) {
            throw new NoSuchMethodException("Method " + methodName + " not found on " + className);
        }
        invokeLifecycleAndTest(clazz, targetMethod, checkStateLeak);
    }

    /** {@code --junit5|--junit4|--testng}: run only the requested adapter; no fallback to others. */
    private static void runExplicitFramework(Class<?> clazz, String methodName, String targetKind,
            Long testOrderSeed, boolean checkStateLeak) throws Throwable {
        boolean ran;
        String adapter;
        if ("junit5".equals(targetKind)) {
            adapter = "JUnit Platform (--junit5)";
            if (!isJUnitPlatformEngineAvailable()) {
                throw new IllegalStateException(adapter + " requested but junit-platform-engine is not on the classpath");
            }
            ran = JUnitPlatformInvoker.tryRun(clazz, methodName, testOrderSeed, checkStateLeak);
        } else if ("junit4".equals(targetKind)) {
            adapter = "JUnit 4 (--junit4)";
            if (!isJUnit4Available()) {
                throw new IllegalStateException(adapter + " requested but junit:junit is not on the classpath");
            }
            ran = JUnit4Invoker.tryRun(clazz, methodName, testOrderSeed, checkStateLeak);
        } else {
            adapter = "TestNG (--testng)";
            if (!isTestNGAvailable()) {
                throw new IllegalStateException(adapter + " requested but org.testng is not on the classpath");
            }
            ran = TestNGInvoker.tryRun(clazz, methodName, testOrderSeed, checkStateLeak);
        }
        if (!ran) {
            String sel = methodName != null ? clazz.getName() + "#" + methodName : clazz.getName();
            System.err.println("[rewind-runner] " + adapter + " found no tests in " + sel);
            TestRunCounts.note(adapter + " found no tests in " + sel);
        }
    }

    private static boolean isRunnerClassAvailable(String... classNames) {
        ClassLoader cl = RewindRunner.class.getClassLoader();
        for (String name : classNames) {
            try {
                Class.forName(name, false, cl);
            } catch (ClassNotFoundException | NoClassDefFoundError ignored) {
                return false;
            }
        }
        return true;
    }

    private static boolean isJUnitPlatformEngineAvailable() {
        return isRunnerClassAvailable(
                "org.junit.platform.engine.TestEngine",
                "org.junit.platform.engine.EngineDiscoveryRequest",
                "org.junit.platform.engine.ExecutionRequest",
                "org.junit.platform.engine.discovery.DiscoverySelectors"
        );
    }

    private static boolean isJUnit4Available() {
        return isRunnerClassAvailable(
                "org.junit.runner.JUnitCore",
                "org.junit.runners.BlockJUnit4ClassRunner"
        );
    }

    private static boolean isTestNGAvailable() {
        return isRunnerClassAvailable(
                "org.testng.TestNG",
                "org.testng.xml.XmlSuite"
        );
    }

    private static boolean isScalaTestSuite(Class<?> clazz) {
        if (clazz == null) {
            return false;
        }
        Set<Class<?>> visited = new LinkedHashSet<>();
        java.util.ArrayDeque<Class<?>> queue = new java.util.ArrayDeque<>();
        queue.add(clazz);
        while (!queue.isEmpty()) {
            Class<?> cur = queue.poll();
            if (!visited.add(cur)) {
                continue;
            }
            if ("org.scalatest.Suite".equals(cur.getName())) {
                return true;
            }
            Class<?> sup = cur.getSuperclass();
            if (sup != null && sup != Object.class) {
                queue.add(sup);
            }
            for (Class<?> iface : cur.getInterfaces()) {
                if (iface != null) {
                    queue.add(iface);
                }
            }
        }
        return false;
    }

    private static void invokeScalaTestSuite(Class<?> clazz, String methodName) throws Throwable {
        RewindScheduler sched = RewindScheduler.current();
        String testId = (methodName != null && !methodName.isEmpty())
                ? (clazz.getName() + "#" + methodName)
                : clazz.getName();
        if (sched != null) {
            sched.setCurrentTestId(testId);
        }
        List<String> runnerArgs = new ArrayList<>();
        runnerArgs.add("-s");
        runnerArgs.add(clazz.getName());
        if (methodName != null && !methodName.isEmpty()) {
            runnerArgs.add("-z");
            runnerArgs.add(methodName);
        }
        ClassLoader loader = clazz.getClassLoader() != null ? clazz.getClassLoader() : effectiveUserLoader();
        Class<?> runnerCls = Class.forName("org.scalatest.tools.Runner", true, loader);
        Method runMethod = runnerCls.getMethod("run", String[].class);
        boolean startedHere = sched != null && sched.markTargetStart(testId, "scalatest");
        boolean ok = false;
        TestRunCounts.executed();
        try {
            Object res = runMethod.invoke(null, (Object) runnerArgs.toArray(new String[0]));
            if (Boolean.FALSE.equals(res)) {
                AssertionError err = new AssertionError("ScalaTest runner reported test failure for " + testId);
                if (sched != null && RewindScheduler.isAssertionThrowable(err)) {
                    sched.markAssertionEntry(testId, err);
                }
                throw err;
            }
            if (sched != null) {
                sched.markAssertionEntry(testId, null);
            }
            ok = true;
        } catch (InvocationTargetException ite) {
            Throwable unwrapped = unwrap(ite);
            if (sched != null && RewindScheduler.isAssertionThrowable(unwrapped)) {
                sched.markAssertionEntry(testId, unwrapped);
            }
            throw unwrapped;
        } finally {
            if (startedHere) {
                sched.markTargetEnd(testId, ok);
            }
        }
    }

    static boolean runJupiterFallbackClass(Class<?> clazz, Long testOrderSeed, boolean checkStateLeak)
            throws Throwable {
        SplitMix64 rng = null;
        if (testOrderSeed != null) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.recordTestOrderShuffle(testOrderSeed);
            }
            rng = new SplitMix64(testOrderSeed ^ 0x524557494E44544FL);
        }
        return runJupiterFallbackClassInternal(clazz, rng, checkStateLeak);
    }

    private static boolean runJupiterFallbackClassInternal(Class<?> clazz, SplitMix64 rng, boolean checkStateLeak)
            throws Throwable {
        boolean ranAny = false;
        List<Method> testMethods = findMethodsWithAnnotation(clazz, "org.junit.jupiter.api.Test");
        if (rng != null && testMethods.size() > 1) {
            for (int i = testMethods.size() - 1; i > 0; i--) {
                int j = rng.nextIntBound(i + 1);
                Collections.swap(testMethods, i, j);
            }
        }
        for (Method tm : testMethods) {
            invokeLifecycleAndTest(clazz, tm, checkStateLeak);
            ranAny = true;
        }
        Class<?>[] declaredClasses = clazz.getDeclaredClasses();
        Arrays.sort(declaredClasses, Comparator.comparing(Class::getName));
        List<Class<?>> innerList = new ArrayList<>(Arrays.asList(declaredClasses));
        if (rng != null && innerList.size() > 1) {
            for (int i = innerList.size() - 1; i > 0; i--) {
                int j = rng.nextIntBound(i + 1);
                Collections.swap(innerList, i, j);
            }
        }
        for (Class<?> inner : innerList) {
            if (hasAnnotation(inner, "org.junit.jupiter.api.Nested")
                    && runJupiterFallbackClassInternal(inner, rng, checkStateLeak)) {
                ranAny = true;
            }
        }
        return ranAny;
    }

    private static void tryMakeAccessible(AccessibleObject member) {
        try {
            member.setAccessible(true);
        } catch (RuntimeException ignored) {
            // Preserve access to public exported members when JDK 9+ module encapsulation blocks setAccessible.
        }
    }

    private static Object instantiateTestClass(Class<?> clazz) throws Exception {
        Class<?> enclosing = clazz.getEnclosingClass();
        if (enclosing != null && !Modifier.isStatic(clazz.getModifiers())) {
            Object enclosingInstance = instantiateTestClass(enclosing);
            Constructor<?> ctor = clazz.getDeclaredConstructor(enclosing);
            tryMakeAccessible(ctor);
            return ctor.newInstance(enclosingInstance);
        }
        Constructor<?> ctor = clazz.getDeclaredConstructor();
        tryMakeAccessible(ctor);
        return ctor.newInstance();
    }

    private static void invokeLifecycleAndTest(Class<?> clazz, Method testMethod, boolean checkStateLeak)
            throws Throwable {
        tryMakeAccessible(testMethod);
        boolean isStatic = Modifier.isStatic(testMethod.getModifiers());
        Object instance = isStatic ? null : instantiateTestClass(clazz);

        List<Method> beforeEach = findLifecycleMethods(clazz, "org.junit.jupiter.api.BeforeEach");
        List<Method> afterEach = findLifecycleMethods(clazz, "org.junit.jupiter.api.AfterEach");

        String testId = clazz.getName() + "#" + testMethod.getName();
        RewindScheduler sched = RewindScheduler.current();
        RewindStaticMutationTracker.Snapshot staticBefore = null;
        if (sched != null) {
            sched.setCurrentTestId(testId);
            if (RewindScheduler.isCheckStaticMutationActive()) {
                staticBefore = RewindStaticMutationTracker.captureSnapshot();
                if (sched.getSessionStaticSnapshot() == null) {
                    sched.setSessionStaticSnapshot(staticBefore);
                }
            }
        }
        StateSnapshot before = checkStateLeak ? StateSnapshot.capture() : null;
        Throwable primaryFailure = null;
        boolean startedHere = sched != null && sched.markTargetStart(testId, "method");
        TestRunCounts.executed();
        try {
            for (Method bm : beforeEach) {
                tryMakeAccessible(bm);
                bm.invoke(Modifier.isStatic(bm.getModifiers()) ? null : instance);
            }
            try {
                testMethod.invoke(instance);
                if (sched != null) {
                    sched.markAssertionEntry(testId, null);
                }
            } catch (Throwable t) {
                Throwable unwrapped = unwrap(t);
                if (sched != null && RewindScheduler.isAssertionThrowable(unwrapped)) {
                    sched.markAssertionEntry(testId, unwrapped);
                }
                throw unwrapped;
            }
        } catch (Throwable t) {
            primaryFailure = unwrap(t);
        } finally {
            try {
                for (int i = afterEach.size() - 1; i >= 0; i--) {
                    Method am = afterEach.get(i);
                    try {
                        tryMakeAccessible(am);
                        am.invoke(Modifier.isStatic(am.getModifiers()) ? null : instance);
                    } catch (Throwable t) {
                        Throwable unwrapped = unwrap(t);
                        if (primaryFailure == null) {
                            primaryFailure = unwrapped;
                        } else {
                            primaryFailure.addSuppressed(unwrapped);
                        }
                    }
                }
            } finally {
                if (startedHere) {
                    sched.markTargetEnd(testId, primaryFailure == null);
                }
            }
        }
        if (sched != null && staticBefore != null && RewindScheduler.isCheckStaticMutationActive()) {
            List<String> mutations = RewindStaticMutationTracker.diff(
                    staticBefore, RewindStaticMutationTracker.captureSnapshot(), testId);
            if (!mutations.isEmpty()) {
                sched.recordStaticMutation(testId, mutations);
            }
        }
        if (before != null) {
            String diff = before.diff(StateSnapshot.capture());
            if (diff != null) {
                if (sched != null) {
                    sched.recordStateLeak(testId, diff);
                }
                if (primaryFailure == null) {
                    primaryFailure = new AssertionError("State leak detected after " + testId + ": " + diff);
                }
            }
        }
        if (primaryFailure != null) {
            throw primaryFailure;
        }
    }

    private static Method[] sortedDeclaredMethods(Class<?> c) {
        Method[] methods = c.getDeclaredMethods();
        Arrays.sort(methods, Comparator
                .comparing(Method::getName)
                .thenComparing(m -> Arrays.toString(m.getParameterTypes())));
        return methods;
    }

    private static Method findMethodByName(Class<?> clazz, String name) {
        Class<?> cur = clazz;
        while (cur != null && cur != Object.class) {
            for (Method m : sortedDeclaredMethods(cur)) {
                if (m.getName().equals(name) && m.getParameterCount() == 0) {
                    return m;
                }
            }
            cur = cur.getSuperclass();
        }
        return null;
    }

    static List<Method> findMethodsWithAnnotation(Class<?> clazz, String annotationName) {
        List<Method> result = new ArrayList<>();
        Class<?> cur = clazz;
        while (cur != null && cur != Object.class) {
            for (Method m : sortedDeclaredMethods(cur)) {
                if (hasAnnotation(m, annotationName)) {
                    result.add(m);
                }
            }
            cur = cur.getSuperclass();
        }
        return result;
    }

    static List<Method> findLifecycleMethods(Class<?> clazz, String annotationName) {
        List<Class<?>> hierarchy = new ArrayList<>();
        Class<?> cur = clazz;
        while (cur != null && cur != Object.class) {
            hierarchy.add(0, cur);
            cur = cur.getSuperclass();
        }
        List<Method> result = new ArrayList<>();
        for (Class<?> c : hierarchy) {
            for (Method m : sortedDeclaredMethods(c)) {
                if (hasAnnotation(m, annotationName)) {
                    result.add(m);
                }
            }
        }
        return result;
    }

    private static boolean hasAnnotation(java.lang.reflect.AnnotatedElement element, String annotationName) {
        for (Annotation ann : element.getAnnotations()) {
            if (ann.annotationType().getName().equals(annotationName)) {
                return true;
            }
        }
        return false;
    }

    private static Throwable unwrap(Throwable t) {
        Throwable cur = t;
        while (cur instanceof InvocationTargetException && cur.getCause() != null) {
            cur = cur.getCause();
        }
        return cur;
    }

    public static SessionConfig buildConfig(Map<String, Object> m) {
        SessionConfig cfg = new SessionConfig();
        String runId = strVal(m.get("runId"));
        if (runId != null) cfg.runId = runId;

        String runDir = strVal(m.get("runDir"));
        if (runDir != null) {
            cfg.runDir = Paths.get(runDir);
            cfg.workerResultPath = cfg.runDir.resolve(".worker_result.json");
        }

        String target = strVal(m.get("target"));
        if (!isBlank(target)) {
            cfg.targetName = target;
        }

        String mode = strVal(m.get("mode"));
        if ("replay".equalsIgnoreCase(mode)) cfg.mode = Mode.REPLAY;
        else if ("fork".equalsIgnoreCase(mode)) cfg.mode = Mode.FORK;
        else cfg.mode = Mode.RUN;

        String strategy = strVal(m.get("strategy"));
        cfg.strategy = Strategy.parse(strategy);

        Long seed = longVal(m.get("seed"));
        if (seed != null) cfg.seed = seed;

        Long depth = longVal(m.get("depth"));
        if (depth != null) cfg.depth = depth.intValue();

        Long maxSteps = longVal(m.get("maxSteps"));
        if (maxSteps != null) cfg.maxSteps = maxSteps;

        Long timeoutNs = longVal(m.get("timeoutVirtualNs"));
        if (timeoutNs != null) cfg.timeoutVirtualNs = timeoutNs;

        cfg.forkFromStep = parseLongOrNull(m.get("forkFromStep"));
        cfg.replayReseedAfterStep = parseLongOrNull(m.get("replayReseedAfterStep"));

        String pSched = strVal(m.get("parentSchedulePath"));
        if (pSched != null) cfg.parentSchedulePath = Paths.get(pSched);

        String pEvents = strVal(m.get("parentEventsPath"));
        if (pEvents != null) cfg.parentEventsPath = Paths.get(pEvents);

        Long uBlock = longVal(m.get("unmanagedBlockMs"));
        if (uBlock != null) cfg.unmanagedBlockMs = uBlock;

        Boolean dbg = boolVal(m.get("debug"));
        if (dbg != null) cfg.debug = dbg;

        Boolean detectExt = boolVal(m.get("detectExternalIo"));
        if (detectExt != null) cfg.detectExternalIo = detectExt;

        Boolean failExt = boolVal(m.get("failOnExternalIo"));
        if (failExt != null) cfg.failOnExternalIo = failExt;

        List<String> faults = strListVal(m.get("faultInject"));
        if (!faults.isEmpty()) cfg.faultInject = faults;

        Long vCpus = longVal(m.get("virtualCpus"));
        if (vCpus != null && vCpus > 0) cfg.virtualCpus = vCpus.intValue();

        String tz = strVal(m.get("timezone"));
        if (!isBlank(tz)) cfg.timezone = tz.trim();

        String loc = strVal(m.get("locale"));
        if (!isBlank(loc)) cfg.locale = loc.trim();

        Boolean clockChaos = boolVal(m.get("clockChaos"));
        if (clockChaos != null) cfg.clockChaos = clockChaos;

        Long clockEpochMs = parseLongOrNull(m.get("clockEpochMs"));
        if (clockEpochMs == null) {
            clockEpochMs = parseLongOrNull(m.get("virtualEpochMs"));
        }
        if (clockEpochMs != null) {
            cfg.clockEpochMs = clockEpochMs;
        } else {
            Long clockEpochNs = parseLongOrNull(m.get("clockEpochNs"));
            if (clockEpochNs != null) {
                cfg.clockEpochMs = Math.floorDiv(clockEpochNs, 1_000_000L);
            }
        }

        String clockPreset = strVal(m.get("clockEpochPreset"));
        if (isBlank(clockPreset)) {
            clockPreset = strVal(m.get("clockEpoch"));
        }
        if (!isBlank(clockPreset)) cfg.clockEpochPreset = clockPreset.trim();

        Boolean listdirShuffle = boolVal(m.get("listdirShuffle"));
        if (listdirShuffle != null) cfg.listdirShuffle = listdirShuffle;

        Boolean hermeticFs = boolVal(m.get("hermeticFs"));
        if (hermeticFs != null) cfg.hermeticFs = hermeticFs;

        Boolean failOnUnhermeticFs = boolVal(m.get("failOnUnhermeticFs"));
        if (failOnUnhermeticFs != null) cfg.failOnUnhermeticFs = failOnUnhermeticFs;

        Boolean gcChaos = boolVal(m.get("gcChaos"));
        if (gcChaos != null) cfg.gcChaos = gcChaos;

        cfg.testOrderSeed = longVal(m.get("testOrderSeed"));

        Boolean checkStateLeak = boolVal(m.get("checkStateLeak"));
        if (checkStateLeak != null) cfg.checkStateLeak = checkStateLeak;

        Boolean detectSubprocess = boolVal(m.get("detectSubprocess"));
        if (detectSubprocess != null) cfg.detectSubprocess = detectSubprocess;

        String projectRoot = strVal(m.get("projectRoot"));
        if (!isBlank(projectRoot)) cfg.projectRoot = Paths.get(projectRoot);

        Boolean detectLockCycles = boolVal(m.get("detectLockCycles"));
        if (detectLockCycles != null) cfg.detectLockCycles = detectLockCycles;

        Boolean detectRaces = boolVal(m.get("detectRaces"));
        if (detectRaces != null) cfg.detectRaces = detectRaces;

        Boolean spuriousWakeups = boolVal(m.get("spuriousWakeups"));
        if (spuriousWakeups != null) cfg.spuriousWakeups = spuriousWakeups;

        Boolean staleReads = boolVal(m.get("staleReads"));
        if (staleReads != null) cfg.staleReads = staleReads;

        Boolean timeoutChaos = boolVal(m.get("timeoutChaos"));
        if (timeoutChaos != null) cfg.timeoutChaos = timeoutChaos;

        Boolean interruptChaos = boolVal(m.get("interruptChaos"));
        if (interruptChaos != null) cfg.interruptChaos = interruptChaos;

        Boolean checkResourceLeaks = boolVal(m.get("checkResourceLeaks"));
        if (checkResourceLeaks != null) cfg.checkResourceLeaks = checkResourceLeaks;

        Boolean seedEntropy = boolVal(m.get("seedEntropy"));
        if (seedEntropy != null) cfg.seedEntropy = seedEntropy;

        Boolean collectionShuffle = boolVal(m.get("collectionShuffle"));
        if (collectionShuffle != null) cfg.collectionShuffle = collectionShuffle;

        Boolean checkStaticMutation = boolVal(m.get("checkStaticMutation"));
        if (checkStaticMutation != null) cfg.checkStaticMutation = checkStaticMutation;

        Boolean detectPortLeaks = boolVal(m.get("detectPortLeaks"));
        if (detectPortLeaks != null) cfg.detectPortLeaks = detectPortLeaks;

        Boolean detectCheckThenAct = boolVal(m.get("detectCheckThenAct"));
        if (detectCheckThenAct != null) cfg.detectCheckThenAct = detectCheckThenAct;

        Boolean detectFragileAsserts = boolVal(m.get("detectFragileAsserts"));
        if (detectFragileAsserts != null) cfg.detectFragileAsserts = detectFragileAsserts;

        Boolean passFast = boolVal(m.get("passFast"));
        if (passFast != null) cfg.passFast = passFast;

        Boolean recordManifest = boolVal(m.get("recordManifest"));
        if (recordManifest == null) recordManifest = boolVal(m.get("manifest"));
        if (recordManifest != null) cfg.recordManifest = recordManifest;

        cfg.firstConcurrentStep = longVal(m.get("firstConcurrentStep"));
        cfg.lastConcurrentStep = longVal(m.get("lastConcurrentStep"));

        cfg.pctHorizon = longVal(m.get("pctHorizon"));

        List<String> conflictSites = strListVal(m.get("conflictSites"));
        if (!conflictSites.isEmpty()) cfg.conflictSites = new LinkedHashSet<>(conflictSites);

        Long stepCostNs = longVal(m.get("stepCostNs"));
        if (stepCostNs != null) cfg.stepCostNs = stepCostNs;

        Long sleepJitterPct = longVal(m.get("sleepJitterPct"));
        if (sleepJitterPct != null) cfg.sleepJitterPct = sleepJitterPct.intValue();

        String unmanagedPolicy = strVal(m.get("unmanagedPolicy"));
        if (isBlank(unmanagedPolicy)) {
            unmanagedPolicy = strVal(m.get("unmanaged_policy"));
        }
        if (!isBlank(unmanagedPolicy)) {
            cfg.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.parse(unmanagedPolicy);
            if (cfg.unmanagedPolicy == RewindScheduler.UnmanagedThreadPolicy.FAIL) {
                cfg.failOnUnmanaged = true;
            }
        }

        Boolean failOnUnmanaged = boolVal(m.get("failOnUnmanaged"));
        if (failOnUnmanaged != null) {
            cfg.failOnUnmanaged = failOnUnmanaged;
            if (failOnUnmanaged) {
                cfg.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.FAIL;
            }
        }

        String executorDescriptors = strVal(m.get("executorDescriptors"));
        if (!isBlank(executorDescriptors)) {
            cfg.executorDescriptors = executorDescriptors.trim();
        }

        Long queueDelayMaxMs = parseLongOrNull(m.get("queueDelayMaxMs"));
        if (queueDelayMaxMs != null) cfg.queueDelayMaxMs = queueDelayMaxMs;

        Long queueDelayMs = parseLongOrNull(m.get("queueDelayMs"));
        if (queueDelayMs != null) cfg.queueDelayMs = queueDelayMs;

        cfg.queueDelaySeed = parseSeedLongOrNull(m.get("queueDelaySeed"));

        String sleepScaleSite = strVal(m.get("sleepScaleSite"));
        if (isBlank(sleepScaleSite)) {
            sleepScaleSite = strVal(m.get("sleepSite"));
        }
        if (!isBlank(sleepScaleSite)) cfg.sleepScaleSite = sleepScaleSite.trim();

        String sleepScaleFactor = strOrNumVal(m.get("sleepScaleFactor"));
        if (isBlank(sleepScaleFactor)) {
            sleepScaleFactor = strOrNumVal(m.get("sleepScale"));
        }
        if (!isBlank(sleepScaleFactor)) cfg.sleepScaleFactor = sleepScaleFactor.trim();

        cfg.forcedStep = parseLongOrNull(m.get("forcedStep"));
        cfg.forcedTid = parseTidIntOrNull(m.get("forcedTid"));
        Long fhs = parseLongOrNull(m.get("forcedHoldSteps"));
        if (fhs != null) {
            cfg.forcedHoldSteps = Math.max(1, (int) Math.min(Integer.MAX_VALUE, fhs.longValue()));
        }
        Boolean sfo = parseBoolOrNull(m.get("sharedFieldsOnly"));
        if (sfo != null) {
            cfg.sharedFieldsOnly = sfo.booleanValue();
        }
        Boolean recordBranchPoints = parseBoolOrNull(m.get("recordBranchPoints"));
        if (recordBranchPoints != null) cfg.recordBranchPoints = recordBranchPoints;

        Boolean portIsolation = parseBoolOrNull(m.get("portIsolation"));
        if (portIsolation != null) cfg.portIsolation = portIsolation;

        Long portRangeStart = parseLongOrNull(m.get("portRangeStart"));
        if (portRangeStart != null) {
            cfg.portRangeStart = Integer.valueOf(clampPort(portRangeStart.longValue()));
        }
        Long portRangeEnd = parseLongOrNull(m.get("portRangeEnd"));
        if (portRangeEnd != null) {
            cfg.portRangeEnd = Integer.valueOf(clampPort(portRangeEnd.longValue()));
        }

        Long netIdleTimeoutMs = parseLongOrNull(m.get("netIdleTimeoutMs"));
        if (netIdleTimeoutMs != null && netIdleTimeoutMs.longValue() >= 0L) {
            cfg.netIdleTimeoutNs = msToNs(netIdleTimeoutMs.longValue());
        }

        Object faultSpecsObj = m.get("faultSpecs");
        if (faultSpecsObj instanceof List<?>) {
            cfg.faultSpecs.clear();
            cfg.faultSpecs.addAll(RewindNetworkBoundary.parseFaultSpecsFromJsonList((List<?>) faultSpecsObj));
        } else {
            String faultSpecStr = strVal(faultSpecsObj);
            if (isBlank(faultSpecStr)) {
                faultSpecStr = strVal(m.get("faultSpec"));
            }
            if (!isBlank(faultSpecStr)) {
                cfg.faultSpecs.clear();
                cfg.faultSpecs.addAll(RewindNetworkBoundary.parseFaultSpecString(faultSpecStr));
            }
        }

        Long turboPrefixUntilStep = parseLongOrNull(m.get("turboPrefixUntilStep"));
        if (turboPrefixUntilStep != null && turboPrefixUntilStep.longValue() >= 0L) {
            cfg.turboPrefixUntilStep = turboPrefixUntilStep.longValue();
        }

        String targetBciSet = strVal(m.get("targetBciSet"));
        if (!isBlank(targetBciSet)) {
            cfg.targetBciSet = targetBciSet.trim();
        }
        String snapshotControlPipe = strVal(m.get("snapshotControlPipe"));
        if (!isBlank(snapshotControlPipe)) {
            cfg.snapshotControlPipe = snapshotControlPipe.trim();
        }
        Long snapshotKeypointStep = parseLongOrNull(m.get("snapshotKeypointStep"));
        if (snapshotKeypointStep != null && snapshotKeypointStep.longValue() >= 0L) {
            cfg.snapshotKeypointStep = snapshotKeypointStep.longValue();
        }
        String snapshotRestorePipe = strVal(m.get("snapshotRestorePipe"));
        if (!isBlank(snapshotRestorePipe)) {
            cfg.snapshotRestorePipe = snapshotRestorePipe.trim();
        }
        return cfg;
    }

    private static int clampPort(long port) {
        if (port < 1L) {
            return 1;
        }
        if (port > 65535L) {
            return 65535;
        }
        return (int) port;
    }

    private static long msToNs(long ms) {
        if (ms <= 0L) {
            return 0L;
        }
        return ms > Long.MAX_VALUE / 1_000_000L ? Long.MAX_VALUE : ms * 1_000_000L;
    }

    private static boolean hasConfigOrEnvKey(
            Map<String, Object> configMap,
            Map<String, Object> envMap,
            String configKey,
            String envKey) {
        if (configMap != null && configMap.get(configKey) != null) {
            return true;
        }
        return envMap != null && envMap.get(envKey) != null;
    }

    private static void applyForcedAndFilterSyspropFallbacks(
            SessionConfig config,
            Map<String, Object> configMap,
            Map<String, Object> envMap) {
        if (!hasConfigOrEnvKey(configMap, envMap, "forcedStep", "REWIND_FORCED_STEP")) {
            String prop = System.getProperty("rewind.forcedStep");
            if (!isBlank(prop)) {
                config.forcedStep = Long.valueOf(Long.parseLong(prop.trim()));
            }
        }
        if (!hasConfigOrEnvKey(configMap, envMap, "forcedTid", "REWIND_FORCED_TID")) {
            String prop = System.getProperty("rewind.forcedTid");
            if (!isBlank(prop)) {
                config.forcedTid = parseTidIntOrNull(prop);
            }
        }
        if (!hasConfigOrEnvKey(configMap, envMap, "forcedHoldSteps", "REWIND_FORCED_HOLD_STEPS")) {
            String prop = System.getProperty("rewind.forcedHoldSteps");
            if (!isBlank(prop)) {
                config.forcedHoldSteps = Math.max(1, Integer.parseInt(prop.trim()));
            }
        }
        if (!hasConfigOrEnvKey(configMap, envMap, "sharedFieldsOnly", "REWIND_SHARED_FIELDS_ONLY")) {
            String prop = System.getProperty("rewind.sharedFieldsOnly");
            if (!isBlank(prop)) {
                Boolean b = parseBoolOrNull(prop);
                if (b != null) {
                    config.sharedFieldsOnly = b.booleanValue();
                }
            }
        }
    }

    private static void applyTrackCSyspropFallbacks(
            SessionConfig config,
            Map<String, Object> configMap,
            Map<String, Object> envMap) {
        if (!hasConfigOrEnvKey(configMap, envMap, "portIsolation", "REWIND_PORT_ISOLATION")) {
            String prop = System.getProperty("rewind.portIsolation");
            if (!isBlank(prop)) {
                Boolean b = parseBoolOrNull(prop);
                if (b != null) {
                    config.portIsolation = b.booleanValue();
                }
            }
        }
        if (!hasConfigOrEnvKey(configMap, envMap, "portRangeStart", "REWIND_PORT_RANGE_START")) {
            String prop = System.getProperty("rewind.portRangeStart");
            if (!isBlank(prop)) {
                config.portRangeStart = Integer.valueOf(clampPort(Long.parseLong(prop.trim())));
            }
        }
        if (!hasConfigOrEnvKey(configMap, envMap, "portRangeEnd", "REWIND_PORT_RANGE_END")) {
            String prop = System.getProperty("rewind.portRangeEnd");
            if (!isBlank(prop)) {
                config.portRangeEnd = Integer.valueOf(clampPort(Long.parseLong(prop.trim())));
            }
        }
        if (!hasConfigOrEnvKey(configMap, envMap, "netIdleTimeoutMs", "REWIND_NET_IDLE_TIMEOUT_MS")) {
            String prop = System.getProperty("rewind.netIdleTimeoutMs");
            if (!isBlank(prop)) {
                long ms = Long.parseLong(prop.trim());
                if (ms >= 0L) {
                    config.netIdleTimeoutNs = msToNs(ms);
                }
            }
        }
        boolean hasFaultSpec = (configMap != null && (configMap.get("faultSpecs") != null || configMap.get("faultSpec") != null))
                || (envMap != null && (envMap.get("REWIND_FAULT_SPEC") != null || envMap.get("REWIND_FAULT_SPECS") != null));
        if (!hasFaultSpec) {
            String prop = System.getProperty("rewind.faultSpec");
            if (isBlank(prop)) {
                prop = System.getProperty("rewind.faultSpecs");
            }
            if (!isBlank(prop)) {
                config.faultSpecs.clear();
                config.faultSpecs.addAll(RewindNetworkBoundary.parseFaultSpecString(prop));
            }
        }
        if (!hasConfigOrEnvKey(configMap, envMap, "turboPrefixUntilStep", "REWIND_TURBO_PREFIX_UNTIL_STEP")) {
            String prop = System.getProperty("rewind.turboPrefixUntilStep");
            if (!isBlank(prop)) {
                long v = Long.parseLong(prop.trim());
                if (v >= 0L) {
                    config.turboPrefixUntilStep = v;
                }
            }
        }
    }

    private static void applyWave2BConfigAndSysprops(
            SessionConfig config,
            Map<String, Object> configMap,
            Map<String, Object> envMap) {
        if (envMap != null) {
            if (configMap == null || configMap.get("targetBciSet") == null) {
                String envBci = strVal(envMap.get("REWIND_TARGET_BCI_SET"));
                if (!isBlank(envBci)) {
                    config.targetBciSet = envBci.trim();
                }
            }
            if (configMap == null || configMap.get("snapshotControlPipe") == null) {
                String envCtrl = strVal(envMap.get("REWIND_SNAPSHOT_CONTROL_PIPE"));
                if (!isBlank(envCtrl)) {
                    config.snapshotControlPipe = envCtrl.trim();
                }
            }
            if (configMap == null || configMap.get("snapshotKeypointStep") == null) {
                Long envKeyStep = parseLongOrNull(envMap.get("REWIND_SNAPSHOT_KEYPOINT_STEP"));
                if (envKeyStep != null && envKeyStep.longValue() >= 0L) {
                    config.snapshotKeypointStep = envKeyStep.longValue();
                }
            }
            if (configMap == null || configMap.get("snapshotRestorePipe") == null) {
                String envRestore = strVal(envMap.get("REWIND_SNAPSHOT_RESTORE_PIPE"));
                if (!isBlank(envRestore)) {
                    config.snapshotRestorePipe = envRestore.trim();
                }
            }
        }

        if (!hasConfigOrEnvKey(configMap, envMap, "targetBciSet", "REWIND_TARGET_BCI_SET")) {
            String prop = System.getProperty("rewind.targetBciSet");
            if (!isBlank(prop)) {
                config.targetBciSet = prop.trim();
            }
        }
        if (!hasConfigOrEnvKey(configMap, envMap, "snapshotControlPipe", "REWIND_SNAPSHOT_CONTROL_PIPE")) {
            String prop = System.getProperty("rewind.snapshotControlPipe");
            if (!isBlank(prop)) {
                config.snapshotControlPipe = prop.trim();
            }
        }
        if (!hasConfigOrEnvKey(configMap, envMap, "snapshotKeypointStep", "REWIND_SNAPSHOT_KEYPOINT_STEP")) {
            String prop = System.getProperty("rewind.snapshotKeypointStep");
            if (!isBlank(prop)) {
                long v = Long.parseLong(prop.trim());
                if (v >= 0L) {
                    config.snapshotKeypointStep = v;
                }
            }
        }
        if (!hasConfigOrEnvKey(configMap, envMap, "snapshotRestorePipe", "REWIND_SNAPSHOT_RESTORE_PIPE")) {
            String prop = System.getProperty("rewind.snapshotRestorePipe");
            if (!isBlank(prop)) {
                config.snapshotRestorePipe = prop.trim();
            }
        }

        if (!isBlank(config.targetBciSet)) {
            System.setProperty("rewind.targetBciSet", config.targetBciSet);
        }

        String csf = configMap != null ? strVal(configMap.get("classSummaryFile")) : null;
        if (isBlank(csf) && envMap != null) {
            csf = strVal(envMap.get("REWIND_CLASS_SUMMARY_FILE"));
        }
        if (!isBlank(csf)) {
            System.setProperty("rewind.classSummaryFile", csf.trim());
        }

        String jcd = configMap != null ? strVal(configMap.get("jarCacheDir")) : null;
        if (isBlank(jcd) && envMap != null) {
            jcd = strVal(envMap.get("REWIND_JAR_CACHE_DIR"));
        }
        if (!isBlank(jcd)) {
            System.setProperty("rewind.jarCacheDir", jcd.trim());
        }

        Boolean sul = configMap != null ? parseBoolOrNull(configMap.get("staticUndoLog")) : null;
        if (sul == null && envMap != null) {
            sul = parseBoolOrNull(envMap.get("REWIND_STATIC_UNDO_LOG"));
        }
        if (sul != null) {
            System.setProperty("rewind.staticUndoLog", Boolean.toString(sul.booleanValue()));
        } else if (configMap == null && isBlank(System.getProperty("rewind.staticUndoLog"))
                && parseEnvBool("REWIND_STATIC_UNDO_LOG")) {
            System.setProperty("rewind.staticUndoLog", "true");
        }
    }

    private static void applyTrackCCliOverrides(
            SessionConfig config,
            TrackCCliDefaults cli,
            Map<String, Object> configMap,
            Map<String, Object> envMap) {
        if (cli == null) {
            return;
        }
        if (cli.portIsolation != null
                && !hasConfigOrEnvKey(configMap, envMap, "portIsolation", "REWIND_PORT_ISOLATION")) {
            config.portIsolation = cli.portIsolation.booleanValue();
        }
        boolean hasStart = hasConfigOrEnvKey(configMap, envMap, "portRangeStart", "REWIND_PORT_RANGE_START");
        boolean hasEnd = hasConfigOrEnvKey(configMap, envMap, "portRangeEnd", "REWIND_PORT_RANGE_END");
        if (!hasStart && !hasEnd) {
            if (cli.portRangeBase != null) {
                int base = clampPort(cli.portRangeBase.intValue());
                if (cli.portRangeStart == null) {
                    config.portRangeStart = Integer.valueOf(base);
                }
                if (cli.portRangeEnd == null && cli.portRangeSize != null && cli.portRangeSize.intValue() > 0) {
                    config.portRangeEnd = Integer.valueOf(clampPort((long) base + cli.portRangeSize.intValue() - 1L));
                }
            }
            if (cli.portRangeStart != null) {
                int start = clampPort(cli.portRangeStart.intValue());
                config.portRangeStart = Integer.valueOf(start);
                if (cli.portRangeEnd == null && cli.portRangeBase == null
                        && cli.portRangeSize != null && cli.portRangeSize.intValue() > 0) {
                    config.portRangeEnd = Integer.valueOf(clampPort((long) start + cli.portRangeSize.intValue() - 1L));
                }
            }
            if (cli.portRangeEnd != null) {
                config.portRangeEnd = Integer.valueOf(clampPort(cli.portRangeEnd.intValue()));
            }
        } else {
            if (!hasStart) {
                if (cli.portRangeStart != null) {
                    config.portRangeStart = Integer.valueOf(clampPort(cli.portRangeStart.intValue()));
                } else if (cli.portRangeBase != null) {
                    config.portRangeStart = Integer.valueOf(clampPort(cli.portRangeBase.intValue()));
                }
            }
            if (!hasEnd) {
                if (cli.portRangeEnd != null) {
                    config.portRangeEnd = Integer.valueOf(clampPort(cli.portRangeEnd.intValue()));
                } else if (cli.portRangeSize != null && cli.portRangeSize.intValue() > 0 && config.portRangeStart != null) {
                    config.portRangeEnd = Integer.valueOf(
                            clampPort((long) config.portRangeStart.intValue() + cli.portRangeSize.intValue() - 1L));
                }
            }
        }
        if (cli.netIdleTimeoutMs != null
                && cli.netIdleTimeoutMs.longValue() >= 0L
                && !hasConfigOrEnvKey(configMap, envMap, "netIdleTimeoutMs", "REWIND_NET_IDLE_TIMEOUT_MS")) {
            config.netIdleTimeoutNs = msToNs(cli.netIdleTimeoutMs.longValue());
        }
        boolean hasFaultSpec = (configMap != null && (configMap.get("faultSpecs") != null || configMap.get("faultSpec") != null))
                || (envMap != null && (envMap.get("REWIND_FAULT_SPEC") != null || envMap.get("REWIND_FAULT_SPECS") != null));
        if (!cli.faultSpecs.isEmpty() && !hasFaultSpec) {
            config.faultSpecs.clear();
            for (int i = 0; i < cli.faultSpecs.size(); i++) {
                config.faultSpecs.addAll(RewindNetworkBoundary.parseFaultSpecString(cli.faultSpecs.get(i)));
            }
        }
        if (cli.turboPrefixUntilStep != null
                && cli.turboPrefixUntilStep.longValue() >= 0L
                && !hasConfigOrEnvKey(configMap, envMap, "turboPrefixUntilStep", "REWIND_TURBO_PREFIX_UNTIL_STEP")) {
            config.turboPrefixUntilStep = cli.turboPrefixUntilStep.longValue();
        }
    }

    private static boolean parseEnvBool(String name) {
        String v = System.getenv(name);
        return v != null && ("true".equalsIgnoreCase(v.trim()) || "1".equals(v.trim()));
    }

    private static boolean isBlank(String s) {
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

    private static String readUtf8(Path path) throws IOException {
        return new String(Files.readAllBytes(path), StandardCharsets.UTF_8);
    }

    private static SessionConfig buildEnvConfig() {
        SessionConfig cfg = new SessionConfig();
        String seedEnv = System.getenv("REWIND_SEED");
        if (!isBlank(seedEnv)) {
            cfg.seed = Long.parseUnsignedLong(seedEnv);
        }
        String stratEnv = System.getenv("REWIND_STRATEGY");
        cfg.strategy = Strategy.parse(stratEnv);
        String depthEnv = System.getenv("REWIND_DEPTH");
        if (!isBlank(depthEnv)) {
            cfg.depth = Integer.parseInt(depthEnv);
        }
        String blockEnv = System.getenv("REWIND_UNMANAGED_BLOCK_MS");
        if (!isBlank(blockEnv)) {
            cfg.unmanagedBlockMs = Long.parseLong(blockEnv);
        }
        String vCpuEnv = System.getenv("REWIND_VIRTUAL_CPUS");
        if (!isBlank(vCpuEnv)) {
            int parsed = Integer.parseInt(vCpuEnv.trim());
            if (parsed > 0) cfg.virtualCpus = parsed;
        }
        String tzEnv = System.getenv("REWIND_TIMEZONE");
        if (!isBlank(tzEnv)) {
            cfg.timezone = tzEnv.trim();
        }
        String locEnv = System.getenv("REWIND_LOCALE");
        if (!isBlank(locEnv)) {
            cfg.locale = locEnv.trim();
        }
        if (parseEnvBool("REWIND_CLOCK_CHAOS")) cfg.clockChaos = true;
        String epochMsEnv = System.getenv("REWIND_CLOCK_EPOCH_MS");
        if (isBlank(epochMsEnv)) {
            epochMsEnv = System.getenv("REWIND_VIRTUAL_EPOCH_MS");
        }
        if (!isBlank(epochMsEnv)) {
            cfg.clockEpochMs = Long.parseLong(epochMsEnv.trim());
        } else {
            String epochNsEnv = System.getenv("REWIND_CLOCK_EPOCH_NS");
            if (!isBlank(epochNsEnv)) {
                cfg.clockEpochMs = Math.floorDiv(Long.parseLong(epochNsEnv.trim()), 1_000_000L);
            }
        }
        String presetEnv = System.getenv("REWIND_CLOCK_EPOCH_PRESET");
        if (isBlank(presetEnv)) {
            presetEnv = System.getenv("REWIND_CLOCK_EPOCH");
        }
        if (!isBlank(presetEnv)) cfg.clockEpochPreset = presetEnv.trim();
        if (parseEnvBool("REWIND_LISTDIR_SHUFFLE")) cfg.listdirShuffle = true;
        if (parseEnvBool("REWIND_HERMETIC_FS")) cfg.hermeticFs = true;
        if (parseEnvBool("REWIND_FAIL_ON_UNHERMETIC_FS")) cfg.failOnUnhermeticFs = true;
        if (parseEnvBool("REWIND_GC_CHAOS")) cfg.gcChaos = true;
        String testOrderEnv = System.getenv("REWIND_TEST_ORDER_SEED");
        if (!isBlank(testOrderEnv)) {
            cfg.testOrderSeed = Long.parseUnsignedLong(testOrderEnv.trim());
        }
        if (parseEnvBool("REWIND_CHECK_STATE_LEAK")) cfg.checkStateLeak = true;
        if (parseEnvBool("REWIND_DETECT_SUBPROCESS")) cfg.detectSubprocess = true;
        String projectRootEnv = System.getenv("REWIND_PROJECT_ROOT");
        if (!isBlank(projectRootEnv)) {
            cfg.projectRoot = Paths.get(projectRootEnv.trim());
        }
        if (parseEnvBool("REWIND_DETECT_LOCK_CYCLES")) cfg.detectLockCycles = true;
        if (parseEnvBool("REWIND_DETECT_RACES")) cfg.detectRaces = true;
        if (parseEnvBool("REWIND_SPURIOUS_WAKEUPS")) cfg.spuriousWakeups = true;
        if (parseEnvBool("REWIND_STALE_READS")) cfg.staleReads = true;
        if (parseEnvBool("REWIND_TIMEOUT_CHAOS")) cfg.timeoutChaos = true;
        if (parseEnvBool("REWIND_INTERRUPT_CHAOS")) cfg.interruptChaos = true;
        if (parseEnvBool("REWIND_CHECK_RESOURCE_LEAKS")) cfg.checkResourceLeaks = true;
        if (parseEnvBool("REWIND_SEED_ENTROPY")) cfg.seedEntropy = true;
        if (parseEnvBool("REWIND_COLLECTION_SHUFFLE")) cfg.collectionShuffle = true;
        if (parseEnvBool("REWIND_CHECK_STATIC_MUTATION")) cfg.checkStaticMutation = true;
        if (parseEnvBool("REWIND_DETECT_PORT_LEAKS")) cfg.detectPortLeaks = true;
        if (parseEnvBool("REWIND_DETECT_CHECK_THEN_ACT")) cfg.detectCheckThenAct = true;
        if (parseEnvBool("REWIND_DETECT_FRAGILE_ASSERTS")) cfg.detectFragileAsserts = true;
        if (parseEnvBool("REWIND_PASS_FAST")) cfg.passFast = true;
        String firstConcEnv = System.getenv("REWIND_FIRST_CONCURRENT_STEP");
        if (!isBlank(firstConcEnv)) {
            cfg.firstConcurrentStep = Long.parseLong(firstConcEnv.trim());
        }
        String lastConcEnv = System.getenv("REWIND_LAST_CONCURRENT_STEP");
        if (!isBlank(lastConcEnv)) {
            cfg.lastConcurrentStep = Long.parseLong(lastConcEnv.trim());
        }
        String pctHorizonEnv = System.getenv("REWIND_PCT_HORIZON");
        if (!isBlank(pctHorizonEnv)) {
            cfg.pctHorizon = Long.parseLong(pctHorizonEnv.trim());
        }
        String conflictSitesEnv = System.getenv("REWIND_CONFLICT_SITES");
        if (!isBlank(conflictSitesEnv)) {
            Set<String> sites = new LinkedHashSet<>();
            for (String site : conflictSitesEnv.split(",")) {
                String trimmed = site.trim();
                if (!trimmed.isEmpty()) {
                    sites.add(trimmed);
                }
            }
            if (!sites.isEmpty()) {
                cfg.conflictSites = sites;
            }
        }
        String stepCostEnv = System.getenv("REWIND_STEP_COST_NS");
        if (!isBlank(stepCostEnv)) {
            cfg.stepCostNs = Long.parseLong(stepCostEnv.trim());
        }
        String sleepJitterEnv = System.getenv("REWIND_SLEEP_JITTER_PCT");
        if (!isBlank(sleepJitterEnv)) {
            cfg.sleepJitterPct = Integer.parseInt(sleepJitterEnv.trim());
        }
        String unmanagedEnv = System.getenv("REWIND_UNMANAGED");
        if (isBlank(unmanagedEnv)) {
            unmanagedEnv = System.getenv("REWIND_UNMANAGED_POLICY");
        }
        if (!isBlank(unmanagedEnv)) {
            cfg.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.parse(unmanagedEnv);
            if (cfg.unmanagedPolicy == RewindScheduler.UnmanagedThreadPolicy.FAIL) {
                cfg.failOnUnmanaged = true;
            }
        }
        if (parseEnvBool("REWIND_FAIL_ON_UNMANAGED")) {
            cfg.failOnUnmanaged = true;
            cfg.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.FAIL;
        }
        String executorsEnv = System.getenv("REWIND_EXECUTORS");
        if (isBlank(executorsEnv)) {
            executorsEnv = System.getenv("REWIND_EXECUTOR_DESCRIPTORS");
        }
        if (!isBlank(executorsEnv)) {
            cfg.executorDescriptors = executorsEnv.trim();
        }
        String qdMaxEnv = System.getenv("REWIND_QUEUE_DELAY_MAX_MS");
        if (!isBlank(qdMaxEnv)) {
            cfg.queueDelayMaxMs = Long.parseLong(qdMaxEnv.trim());
        }
        String qdEnv = System.getenv("REWIND_QUEUE_DELAY_MS");
        if (!isBlank(qdEnv)) {
            cfg.queueDelayMs = Long.parseLong(qdEnv.trim());
        }
        String qdSeedEnv = System.getenv("REWIND_QUEUE_DELAY_SEED");
        if (!isBlank(qdSeedEnv)) {
            cfg.queueDelaySeed = parseSeedLong(qdSeedEnv.trim());
        }
        String sleepSiteEnv = System.getenv("REWIND_SLEEP_SCALE_SITE");
        if (isBlank(sleepSiteEnv)) {
            sleepSiteEnv = System.getenv("REWIND_SLEEP_SITE");
        }
        if (!isBlank(sleepSiteEnv)) {
            cfg.sleepScaleSite = sleepSiteEnv.trim();
        }
        String sleepFactorEnv = System.getenv("REWIND_SLEEP_SCALE_FACTOR");
        if (isBlank(sleepFactorEnv)) {
            sleepFactorEnv = System.getenv("REWIND_SLEEP_SCALE");
        }
        if (!isBlank(sleepFactorEnv)) {
            cfg.sleepScaleFactor = sleepFactorEnv.trim();
        }
        String forcedStepEnv = System.getenv("REWIND_FORCED_STEP");
        if (!isBlank(forcedStepEnv)) {
            cfg.forcedStep = Long.parseLong(forcedStepEnv.trim());
        }
        String forcedTidEnv = System.getenv("REWIND_FORCED_TID");
        if (!isBlank(forcedTidEnv)) {
            cfg.forcedTid = parseTidIntOrNull(forcedTidEnv);
        }
        String forcedHoldStepsEnv = System.getenv("REWIND_FORCED_HOLD_STEPS");
        if (!isBlank(forcedHoldStepsEnv)) {
            cfg.forcedHoldSteps = Math.max(1, Integer.parseInt(forcedHoldStepsEnv.trim()));
        }
        if (parseEnvBool("REWIND_SHARED_FIELDS_ONLY")) {
            cfg.sharedFieldsOnly = true;
        }
        Boolean rbpEnv = parseBoolOrNull(System.getenv("REWIND_RECORD_BRANCH_POINTS"));
        if (rbpEnv != null) {
            cfg.recordBranchPoints = rbpEnv;
        }
        if (parseEnvBool("REWIND_PORT_ISOLATION")) {
            cfg.portIsolation = true;
        }
        String portStartEnv = System.getenv("REWIND_PORT_RANGE_START");
        if (!isBlank(portStartEnv)) {
            cfg.portRangeStart = Integer.valueOf(clampPort(Long.parseLong(portStartEnv.trim())));
        }
        String portEndEnv = System.getenv("REWIND_PORT_RANGE_END");
        if (!isBlank(portEndEnv)) {
            cfg.portRangeEnd = Integer.valueOf(clampPort(Long.parseLong(portEndEnv.trim())));
        }
        String netIdleEnv = System.getenv("REWIND_NET_IDLE_TIMEOUT_MS");
        if (!isBlank(netIdleEnv)) {
            long ms = Long.parseLong(netIdleEnv.trim());
            if (ms >= 0L) {
                cfg.netIdleTimeoutNs = msToNs(ms);
            }
        }
        String faultSpecEnv = System.getenv("REWIND_FAULT_SPEC");
        if (isBlank(faultSpecEnv)) {
            faultSpecEnv = System.getenv("REWIND_FAULT_SPECS");
        }
        if (!isBlank(faultSpecEnv)) {
            cfg.faultSpecs.clear();
            cfg.faultSpecs.addAll(RewindNetworkBoundary.parseFaultSpecString(faultSpecEnv));
        }
        String turboPrefixEnv = System.getenv("REWIND_TURBO_PREFIX_UNTIL_STEP");
        if (!isBlank(turboPrefixEnv)) {
            long v = Long.parseLong(turboPrefixEnv.trim());
            if (v >= 0L) {
                cfg.turboPrefixUntilStep = v;
            }
        }
        String targetBciEnv = System.getenv("REWIND_TARGET_BCI_SET");
        if (!isBlank(targetBciEnv)) {
            cfg.targetBciSet = targetBciEnv.trim();
        }
        String snapCtrlEnv = System.getenv("REWIND_SNAPSHOT_CONTROL_PIPE");
        if (!isBlank(snapCtrlEnv)) {
            cfg.snapshotControlPipe = snapCtrlEnv.trim();
        }
        String snapKeyEnv = System.getenv("REWIND_SNAPSHOT_KEYPOINT_STEP");
        if (!isBlank(snapKeyEnv)) {
            long v = Long.parseLong(snapKeyEnv.trim());
            if (v >= 0L) {
                cfg.snapshotKeypointStep = v;
            }
        }
        String snapRestoreEnv = System.getenv("REWIND_SNAPSHOT_RESTORE_PIPE");
        if (!isBlank(snapRestoreEnv)) {
            cfg.snapshotRestorePipe = snapRestoreEnv.trim();
        }
        String targetProp = System.getProperty("rewind.target");
        if (!isBlank(targetProp)) {
            cfg.targetName = targetProp.trim();
        } else {
            String targetEnv = System.getenv("REWIND_TARGET");
            if (!isBlank(targetEnv)) {
                cfg.targetName = targetEnv.trim();
            }
        }
        String runDirProp = System.getProperty("rewind.runDir");
        if (!isBlank(runDirProp)) {
            cfg.runDir = Paths.get(runDirProp.trim());
            cfg.workerResultPath = cfg.runDir.resolve(".worker_result.json");
        } else {
            String runDirEnv = System.getenv("REWIND_RUN_DIR");
            if (!isBlank(runDirEnv)) {
                cfg.runDir = Paths.get(runDirEnv.trim());
                cfg.workerResultPath = cfg.runDir.resolve(".worker_result.json");
            }
        }
        return cfg;
    }

    private static String checkProtocolMismatch(Map<String, Object> configMap, Map<String, Object> envMap) {
        Object cfgProto = configMap != null ? configMap.get("protocolVersion") : null;
        String cfgMsg = checkSingleProtocolValue(cfgProto);
        if (cfgMsg != null) {
            return cfgMsg;
        }
        Object envProto = envMap != null
                ? envMap.get("REWIND_CLI_PROTOCOL_VERSION")
                : System.getenv("REWIND_CLI_PROTOCOL_VERSION");
        String envMsg = checkSingleProtocolValue(envProto);
        if (envMsg != null) {
            return envMsg;
        }
        return checkSingleProtocolValue(System.getProperty("rewind.protocolVersion"));
    }

    private static String checkSingleProtocolValue(Object rawObj) {
        if (rawObj == null) {
            return null;
        }
        if (rawObj instanceof Long || rawObj instanceof Integer) {
            long v = ((Number) rawObj).longValue();
            if (v != EXPECTED_PROTOCOL_VERSION) {
                return "protocol version mismatch: expected " + EXPECTED_PROTOCOL_VERSION + ", got " + v;
            }
            return null;
        }
        if (rawObj instanceof Number) {
            double d = ((Number) rawObj).doubleValue();
            if (d != EXPECTED_PROTOCOL_VERSION) {
                return "protocol version mismatch: expected " + EXPECTED_PROTOCOL_VERSION + ", got " + rawObj;
            }
            return null;
        }
        String raw = rawObj.toString().trim();
        if (raw.isEmpty()) {
            return null;
        }
        try {
            long v = Long.parseLong(raw);
            if (v != EXPECTED_PROTOCOL_VERSION) {
                return "protocol version mismatch: expected " + EXPECTED_PROTOCOL_VERSION + ", got " + raw;
            }
            return null;
        } catch (NumberFormatException e) {
            return "protocol version mismatch: expected " + EXPECTED_PROTOCOL_VERSION + ", got " + raw;
        }
    }

    private static SessionResult writeHarnessError(
            Path runDir,
            Path workerResultPath,
            String targetName,
            String conflictCause,
            String message,
            int exitCode
    ) {
        SessionResult errResult = RewindScheduler.harnessErrorResult(
                runDir, targetName, conflictCause, message, exitCode);
        Path outPath = workerResultPath != null
                ? workerResultPath
                : (runDir != null ? runDir.resolve(".worker_result.json") : null);
        if (outPath != null) {
            RewindScheduler.writeWorkerResultQuietly(outPath, errResult);
        }
        return errResult;
    }

    private static Path resolveFallbackRunDir(
            Map<String, Object> configMap,
            String rawConfigJson,
            String effectiveConfigPath
    ) {
        if (configMap != null) {
            String rd = strVal(configMap.get("runDir"));
            if (!isBlank(rd)) {
                return Paths.get(rd.trim());
            }
        }
        String json = rawConfigJson;
        if (json == null && !isBlank(effectiveConfigPath)) {
            try {
                json = readUtf8(Paths.get(effectiveConfigPath));
            } catch (Throwable ignored) {
            }
        }
        if (!isBlank(json)) {
            String extracted = extractJsonStringField(json, "runDir");
            if (!isBlank(extracted)) {
                return Paths.get(extracted.trim());
            }
        }
        String propRd = System.getProperty("rewind.runDir");
        if (!isBlank(propRd)) {
            return Paths.get(propRd.trim());
        }
        String envRd = System.getenv("REWIND_RUN_DIR");
        if (!isBlank(envRd)) {
            return Paths.get(envRd.trim());
        }
        return null;
    }

    private static String resolveFallbackTarget(
            Map<String, Object> configMap,
            String rawConfigJson,
            String cliTarget
    ) {
        if (configMap != null) {
            String t = strVal(configMap.get("target"));
            if (!isBlank(t)) {
                return t;
            }
        }
        if (!isBlank(rawConfigJson)) {
            String extracted = extractJsonStringField(rawConfigJson, "target");
            if (!isBlank(extracted)) {
                return extracted;
            }
        }
        return cliTarget;
    }

    private static String extractJsonStringField(String json, String fieldName) {
        if (isBlank(json) || isBlank(fieldName)) {
            return null;
        }
        String needle = "\"" + fieldName + "\"";
        int idx = 0;
        while ((idx = json.indexOf(needle, idx)) >= 0) {
            int before = idx - 1;
            while (before >= 0 && Character.isWhitespace(json.charAt(before))) {
                before--;
            }
            if (before >= 0 && (json.charAt(before) == '{' || json.charAt(before) == ',')) {
                int p = idx + needle.length();
                while (p < json.length() && Character.isWhitespace(json.charAt(p))) {
                    p++;
                }
                if (p < json.length() && json.charAt(p) == ':') {
                    p++;
                    while (p < json.length() && Character.isWhitespace(json.charAt(p))) {
                        p++;
                    }
                    if (p < json.length() && json.charAt(p) == '"') {
                        try {
                            return parseString(json, new int[]{p});
                        } catch (IOException ignored) {
                            return null;
                        }
                    }
                }
            }
            idx += needle.length();
        }
        return null;
    }

    private static String envOrProp(String envName, String propName) {
        String e = System.getenv(envName);
        if (!isBlank(e)) {
            return e.trim();
        }
        String p = System.getProperty(propName);
        if (!isBlank(p)) {
            return p.trim();
        }
        return null;
    }

    private static long resolveParentPid() {
        String raw = envOrProp("REWIND_PARENT_PID", "rewind.parentPid");
        if (raw == null) {
            return -1L;
        }
        try {
            long pid = Long.parseLong(raw);
            return pid > 0L ? pid : -1L;
        } catch (NumberFormatException ignored) {
            return -1L;
        }
    }

    private static long resolveWallTimeoutMs() {
        String raw = envOrProp("REWIND_WALL_TIMEOUT_MS", "rewind.wallTimeoutMs");
        if (raw == null) {
            return DEFAULT_WALL_TIMEOUT_MS;
        }
        try {
            long ms = Long.parseLong(raw);
            return ms > 0L ? ms : 0L;
        } catch (NumberFormatException ignored) {
            return DEFAULT_WALL_TIMEOUT_MS;
        }
    }

    /** {@code rewind.warmTeardownTimeoutMs} / {@code REWIND_WARM_TEARDOWN_TIMEOUT_MS}; default 10 s, 0 = no deadline. */
    static long resolveWarmTeardownTimeoutMs() {
        String raw = envOrProp("REWIND_WARM_TEARDOWN_TIMEOUT_MS", WARM_TEARDOWN_TIMEOUT_PROPERTY);
        if (raw != null) {
            try {
                return Math.max(0L, Long.parseLong(raw.trim()));
            } catch (NumberFormatException ignored) {
            }
        }
        return DEFAULT_WARM_TEARDOWN_TIMEOUT_MS;
    }

    /** {@code rewind.warmSessionJoinTimeoutMs} / {@code REWIND_WARM_SESSION_JOIN_TIMEOUT_MS}; bounded join for disposable session thread. */
    static long resolveWarmSessionJoinTimeoutMs() {
        String raw = envOrProp("REWIND_WARM_SESSION_JOIN_TIMEOUT_MS", WARM_SESSION_JOIN_TIMEOUT_PROPERTY);
        if (raw != null) {
            try {
                return Math.max(0L, Long.parseLong(raw.trim()));
            } catch (NumberFormatException ignored) {
            }
        }
        long teardownLimitMs = resolveWarmTeardownTimeoutMs();
        if (teardownLimitMs > 0L) {
            return Math.min(DEFAULT_WARM_SESSION_JOIN_TIMEOUT_MS, Math.max(1L, teardownLimitMs / 2L));
        }
        return DEFAULT_WARM_SESSION_JOIN_TIMEOUT_MS;
    }

    /** True once a warm teardown that started at {@code teardownStartNs} has outlived its deadline. */
    static boolean warmTeardownExpired(long teardownStartNs, long nowNs) {
        long limitMs = resolveWarmTeardownTimeoutMs();
        return limitMs > 0L && nowNs - teardownStartNs > limitMs * 1_000_000L;
    }

    private static boolean resolveStdinSentinel() {
        String raw = envOrProp("REWIND_STDIN_SENTINEL", "rewind.stdinSentinel");
        return raw != null && ("1".equals(raw) || "true".equalsIgnoreCase(raw));
    }

    private static void startParentGuard(
            final long parentPid,
            final long defaultWallTimeoutMs,
            final boolean warmWorkerMode
    ) {
        final Thread runnerThread = Thread.currentThread();
        final ParentDeathDetector parentWatch = new ParentDeathDetector(parentPid, ParentDeathDetector.SYSTEM);
        Thread guard = new Thread(new Runnable() {
            @Override
            public void run() {
                // Fresh mode measures from JVM start (close to the CLI's spawn) so the in-JVM verdict lands
                // before the CLI's backstop kill; computed here, off the startup path.
                final long freshStartNs = warmWorkerMode ? 0L : jvmStartNanoTime();
                long lastParentCheckNs = System.nanoTime();
                while (true) {
                    long startNs;
                    long effWallTimeoutMs;
                    if (warmWorkerMode) {
                        startNs = activeWarmRunStartNs;
                        long perRun = activeWarmRunWallTimeoutMs;
                        effWallTimeoutMs = perRun >= 0L ? perRun : defaultWallTimeoutMs;
                        long tdStartNs = activeWarmTeardownStartNs;
                        if (tdStartNs != 0L && warmTeardownExpired(tdStartNs, System.nanoTime())
                                && activeWarmTeardownStartNs == tdStartNs) {
                            // Teardown hung (WARM-02): the result file is already written; die so the CLI
                            // recovers it and retires this worker instead of waiting for the wall timeout.
                            Runtime.getRuntime().halt(TEARDOWN_HALT_EXIT_CODE);
                        }
                    } else {
                        startNs = freshStartNs;
                        effWallTimeoutMs = defaultWallTimeoutMs;
                    }
                    long sleepMs = PARENT_GUARD_POLL_MS;
                    if (startNs != 0L && effWallTimeoutMs > 0L) {
                        long remainingMs = effWallTimeoutMs - (System.nanoTime() - startNs) / 1_000_000L;
                        if (remainingMs < 0L && (!warmWorkerMode || activeWarmRunStartNs == startNs)) {
                            if (fireWallTimeout(effWallTimeoutMs, runnerThread, warmWorkerMode, startNs)) {
                                return;
                            }
                        } else {
                            sleepMs = Math.max(1L, Math.min(PARENT_GUARD_POLL_MS, remainingMs + 1L));
                        }
                    }
                    try {
                        Thread.sleep(sleepMs);
                    } catch (InterruptedException ignored) {
                        return;
                    }
                    long nowNs = System.nanoTime();
                    if (nowNs - lastParentCheckNs >= PARENT_GUARD_POLL_MS * 1_000_000L) {
                        lastParentCheckNs = nowNs;
                        if (parentWatch.pollConfirmsDeath()) {
                            Runtime.getRuntime().halt(137);
                        }
                    }
                }
            }
        }, "rewind-parent-guard");
        guard.setDaemon(true);
        RewindScheduler.registerRuntimeInternalThread(guard);
        guard.start();
    }

    /** Fresh-mode worker result path / run dir / target for a watchdog that fires outside a session. */
    private static volatile Path guardResultPath = null;
    private static volatile String guardTarget = null;

    /** JVM start on the {@link System#nanoTime()} scale; now when uptime is unavailable. */
    private static long jvmStartNanoTime() {
        long now = System.nanoTime();
        try {
            long upMs = java.lang.management.ManagementFactory.getRuntimeMXBean().getUptime();
            if (upMs > 0L && upMs < 600_000L) {
                long start = now - upMs * 1_000_000L;
                return start == 0L ? 1L : start;
            }
        } catch (Throwable ignored) {
        }
        return now == 0L ? 1L : now;
    }

    /** Budget for recording the watchdog verdict before the hard halt; always below the CLI's kill grace. */
    static long wallTimeoutFlushBudgetMs(long wallTimeoutMs) {
        return Math.max(200L, Math.min(2_000L, wallTimeoutMs / 25L));
    }

    /**
     * F-FRAME-01: records the wall-clock verdict (result file, flushed logs, one stderr line) and halts with 137.
     * Bounded by a hard halt after {@link #wallTimeoutFlushBudgetMs}. Returns false (without halting) only in warm
     * mode when the timed-out run turned out to have finished meanwhile.
     */
    private static boolean fireWallTimeout(long wallTimeoutMs, Thread runnerThread, boolean warmWorkerMode,
            long startNs) {
        final long budgetMs = wallTimeoutFlushBudgetMs(wallTimeoutMs);
        final java.util.concurrent.atomic.AtomicBoolean cancelled = new java.util.concurrent.atomic.AtomicBoolean();
        Thread hardHalt = new Thread(new Runnable() {
            @Override
            public void run() {
                try {
                    Thread.sleep(budgetMs);
                } catch (InterruptedException ignored) {
                }
                if (!cancelled.get()) {
                    Runtime.getRuntime().halt(137);
                }
            }
        }, "rewind-wall-timeout-halt");
        hardHalt.setDaemon(true);
        RewindScheduler.registerRuntimeInternalThread(hardHalt);
        hardHalt.start();
        String line = null;
        try {
            Thread targetThread = warmWorkerMode && activeWarmSessionThread != null
                    ? activeWarmSessionThread
                    : runnerThread;
            line = recordWallTimeoutVerdict(wallTimeoutMs, targetThread, budgetMs / 2L);
        } catch (Throwable ignored) {
        }
        if (line == null && warmWorkerMode && activeWarmRunStartNs != startNs) {
            cancelled.set(true);
            return false;
        }
        if (line != null) {
            try {
                System.err.println("[rewind-runner] " + line);
                System.err.flush();
            } catch (Throwable ignored) {
            }
        }
        Runtime.getRuntime().halt(137);
        return true;
    }

    /** Writes the wall_timeout result; returns the diagnostic, or null when a result already exists. */
    static String recordWallTimeoutVerdict(long wallTimeoutMs, Thread runnerThread, long lockWaitMs) {
        // F-RTSOUND-16: a session that is finishing is no longer current() but may not have written its result yet.
        RewindScheduler.awaitFinishingSessionResult(lockWaitMs);
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            return sched.recordWallTimeout(wallTimeoutMs, runnerThread, lockWaitMs);
        }
        Path out = guardResultPath;
        if (out == null || Files.exists(out)) {
            return null;
        }
        StackTraceElement[] frames = runnerThread != null ? runnerThread.getStackTrace() : new StackTraceElement[0];
        String msg = RewindWallTimeout.message(wallTimeoutMs, RewindWallTimeout.phase(false, guardTarget), 0L,
                RewindWallTimeout.where("T0", runnerThread != null ? runnerThread.getName() : null, frames,
                        RewindWallTimeout.STACK_FRAMES));
        RewindScheduler.writeWorkerResultQuietly(out,
                RewindWallTimeout.noSessionResult(out.getParent(), guardTarget, msg));
        return msg;
    }

    private static void startStdinSentinel() {
        Thread sentinel = new Thread(new Runnable() {
            @Override
            public void run() {
                byte[] buf = new byte[64];
                try {
                    while (System.in.read(buf) != -1) {
                        // Drain until EOF
                    }
                } catch (IOException ignored) {
                }
                Runtime.getRuntime().halt(137);
            }
        }, "rewind-stdin-sentinel");
        sentinel.setDaemon(true);
        RewindScheduler.registerRuntimeInternalThread(sentinel);
        sentinel.start();
    }

    private static String strOrNumVal(Object o) {
        if (o instanceof String) {
            return (String) o;
        }
        if (o instanceof Number) {
            return o.toString();
        }
        return null;
    }

    private static String strVal(Object o) {
        return o instanceof String ? (String) o : null;
    }

    private static Long longVal(Object o) {
        if (o instanceof Long) return (Long) o;
        if (o instanceof Integer) return ((Integer) o).longValue();
        return null;
    }

    private static Long parseLongOrNull(Object o) {
        Long v = longVal(o);
        if (v != null) {
            return v;
        }
        String s = strOrNumVal(o);
        if (!isBlank(s)) {
            return Long.parseLong(s.trim());
        }
        return null;
    }

    private static long parseSeedLong(String s) {
        return s.startsWith("-") ? Long.parseLong(s) : Long.parseUnsignedLong(s);
    }

    private static Long parseSeedLongOrNull(Object o) {
        Long v = longVal(o);
        if (v != null) {
            return v;
        }
        String s = strOrNumVal(o);
        if (!isBlank(s)) {
            return parseSeedLong(s.trim());
        }
        return null;
    }

    private static Integer parseTidIntOrNull(Object o) {
        if (o instanceof Integer) {
            return (Integer) o;
        }
        if (o instanceof Long) {
            return ((Long) o).intValue();
        }
        if (o instanceof Number) {
            return ((Number) o).intValue();
        }
        if (o instanceof String) {
            String s = ((String) o).trim();
            if (s.isEmpty()) {
                return null;
            }
            if ((s.startsWith("T") || s.startsWith("t")) && s.length() > 1) {
                s = s.substring(1).trim();
            }
            return Integer.valueOf(Integer.parseInt(s));
        }
        return null;
    }

    private static Boolean parseBoolOrNull(Object o) {
        if (o instanceof Boolean) {
            return (Boolean) o;
        }
        if (o instanceof String) {
            String s = ((String) o).trim();
            if ("true".equalsIgnoreCase(s) || "1".equals(s)) {
                return Boolean.TRUE;
            }
            if ("false".equalsIgnoreCase(s) || "0".equals(s)) {
                return Boolean.FALSE;
            }
        }
        return null;
    }

    private static Boolean boolVal(Object o) {
        return o instanceof Boolean ? (Boolean) o : null;
    }

    private static List<String> strListVal(Object o) {
        if (!(o instanceof List<?>)) {
            return Collections.emptyList();
        }
        List<String> out = new ArrayList<>();
        for (Object item : (List<?>) o) {
            if (item instanceof String) {
                out.add((String) item);
            }
        }
        return out;
    }

    public static Map<String, Object> parseFlatJsonObject(String json) throws IOException {
        return parseJsonObject(json);
    }

    public static Map<String, Object> parseJsonObject(String json) throws IOException {
        int[] pos = {0};
        skipWs(json, pos);
        Map<String, Object> out = parseJsonObject(json, pos);
        skipWs(json, pos);
        return out;
    }

    private static Map<String, Object> parseJsonObject(String json, int[] pos) throws IOException {
        Map<String, Object> out = new LinkedHashMap<>();
        skipWs(json, pos);
        if (pos[0] >= json.length() || json.charAt(pos[0]) != '{') {
            throw new IOException("Expected JSON object at " + pos[0]);
        }
        pos[0]++;
        while (pos[0] < json.length()) {
            skipWs(json, pos);
            if (pos[0] < json.length() && json.charAt(pos[0]) == '}') {
                pos[0]++;
                return out;
            }
            String key = parseString(json, pos);
            skipWs(json, pos);
            if (pos[0] >= json.length() || json.charAt(pos[0]) != ':') {
                throw new IOException("Expected ':' after key " + key);
            }
            pos[0]++;
            skipWs(json, pos);
            Object val = parseValue(json, pos);
            out.put(key, val);
            skipWs(json, pos);
            if (pos[0] < json.length() && json.charAt(pos[0]) == ',') {
                pos[0]++;
            } else if (pos[0] < json.length() && json.charAt(pos[0]) == '}') {
                pos[0]++;
                return out;
            } else {
                throw new IOException("Expected ',' or '}' in object at " + pos[0]);
            }
        }
        throw new IOException("Unterminated JSON object");
    }

    private static void skipWs(String s, int[] pos) {
        while (pos[0] < s.length() && Character.isWhitespace(s.charAt(pos[0]))) {
            pos[0]++;
        }
    }

    private static String parseString(String s, int[] pos) throws IOException {
        if (s.charAt(pos[0]) != '"') {
            throw new IOException("Expected string at " + pos[0]);
        }
        pos[0]++;
        StringBuilder sb = new StringBuilder();
        while (pos[0] < s.length()) {
            char c = s.charAt(pos[0]++);
            if (c == '"') return sb.toString();
            if (c == '\\') {
                char esc = s.charAt(pos[0]++);
                switch (esc) {
                    case '"': sb.append('"'); break;
                    case '\\': sb.append('\\'); break;
                    case '/': sb.append('/'); break;
                    case 'b': sb.append('\b'); break;
                    case 'f': sb.append('\f'); break;
                    case 'n': sb.append('\n'); break;
                    case 'r': sb.append('\r'); break;
                    case 't': sb.append('\t'); break;
                    case 'u':
                        sb.append((char) Integer.parseInt(s.substring(pos[0], pos[0] + 4), 16));
                        pos[0] += 4;
                        break;
                    default: sb.append(esc); break;
                }
            } else {
                sb.append(c);
            }
        }
        throw new IOException("Unterminated string");
    }

    private static Object parseValue(String s, int[] pos) throws IOException {
        if (pos[0] >= s.length()) {
            throw new IOException("Unexpected end of JSON");
        }
        char c = s.charAt(pos[0]);
        if (c == '"') {
            return parseString(s, pos);
        }
        if (c == '{') {
            return parseJsonObject(s, pos);
        }
        if (c == '[') {
            return parseArray(s, pos);
        }
        if (s.startsWith("null", pos[0])) {
            pos[0] += 4;
            return null;
        }
        if (s.startsWith("true", pos[0])) {
            pos[0] += 4;
            return Boolean.TRUE;
        }
        if (s.startsWith("false", pos[0])) {
            pos[0] += 5;
            return Boolean.FALSE;
        }
        int start = pos[0];
        while (pos[0] < s.length()) {
            char d = s.charAt(pos[0]);
            if (d == ',' || d == '}' || d == ']' || Character.isWhitespace(d)) break;
            pos[0]++;
        }
        String num = s.substring(start, pos[0]);
        if (num.indexOf('.') >= 0 || num.indexOf('e') >= 0 || num.indexOf('E') >= 0) {
            return Double.parseDouble(num);
        }
        if (num.startsWith("-")) {
            return Long.parseLong(num);
        }
        return Long.parseUnsignedLong(num);
    }

    private static List<Object> parseArray(String s, int[] pos) throws IOException {
        if (pos[0] >= s.length() || s.charAt(pos[0]) != '[') {
            throw new IOException("Expected '[' at " + pos[0]);
        }
        pos[0]++;
        List<Object> list = new ArrayList<>();
        while (pos[0] < s.length()) {
            skipWs(s, pos);
            if (pos[0] < s.length() && s.charAt(pos[0]) == ']') {
                pos[0]++;
                return list;
            }
            list.add(parseValue(s, pos));
            skipWs(s, pos);
            if (pos[0] < s.length() && s.charAt(pos[0]) == ',') {
                pos[0]++;
            } else if (pos[0] < s.length() && s.charAt(pos[0]) == ']') {
                pos[0]++;
                return list;
            } else {
                throw new IOException("Expected ',' or ']' in array at " + pos[0]);
            }
        }
        throw new IOException("Unterminated JSON array");
    }
}
