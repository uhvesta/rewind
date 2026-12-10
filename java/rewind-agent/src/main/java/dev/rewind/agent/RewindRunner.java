package dev.rewind.agent;

import dev.rewind.rt.EventLog;
import dev.rewind.rt.RewindProcessSupport;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import dev.rewind.rt.RewindScheduler.Strategy;
import dev.rewind.rt.RewindStaticMutationTracker;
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
    private static final long CLASSPATH_SHUFFLE_SALT = 0x524557494E444350L;
    private static final long DEFAULT_WALL_TIMEOUT_MS = 120_000L;
    private static final long PARENT_GUARD_POLL_MS = 500L;
    private static volatile long activeWarmRunStartNs = 0L;
    private static volatile long activeWarmRunWallTimeoutMs = -1L;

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
        Long cliForcedStep = null;
        Integer cliForcedTid = null;
        Boolean cliRecordBranchPoints = null;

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
            } else if (("--junit5".equals(arg) || "--junit4".equals(arg) || "--testng".equals(arg))
                    && i + 1 < args.length) {
                cliTarget = args[++i];
                cliTargetKind = "junit";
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
            } else if ("--forced-step".equals(arg) && i + 1 < args.length) {
                cliForcedStep = Long.parseLong(args[++i].trim());
            } else if (arg.startsWith("--forced-step=")) {
                cliForcedStep = Long.parseLong(arg.substring("--forced-step=".length()).trim());
            } else if ("--forced-tid".equals(arg) && i + 1 < args.length) {
                cliForcedTid = parseTidIntOrNull(args[++i]);
            } else if (arg.startsWith("--forced-tid=")) {
                cliForcedTid = parseTidIntOrNull(arg.substring("--forced-tid=".length()));
            } else if ("--record-branch-points".equals(arg)) {
                cliRecordBranchPoints = Boolean.TRUE;
            } else if (arg.startsWith("--record-branch-points=")) {
                Boolean b = parseBoolOrNull(arg.substring("--record-branch-points=".length()));
                if (b == null) {
                    throw new IllegalArgumentException("Invalid --record-branch-points value: " + arg);
                }
                cliRecordBranchPoints = b;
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
            int code = runWarmWorkerLoop();
            System.exit(code);
            return;
        }

        SessionConfig config;
        String target;
        String targetKind = forceJunit ? "junit" : (cliTargetKind != null ? cliTargetKind : "auto");
        try {
            String effectiveConfigPath = !isBlank(cliConfigPath)
                    ? cliConfigPath
                    : (hasEnvConfig ? configPathEnv : null);
            if (effectiveConfigPath != null) {
                String json = readUtf8(Paths.get(effectiveConfigPath));
                Map<String, Object> map = parseJsonObject(json);
                config = buildConfig(map);
                target = strVal(map.get("target"));
                if (target == null && cliTarget != null) {
                    target = cliTarget;
                }
                String tk = strVal(map.get("targetKind"));
                if (tk != null && !forceJunit && cliTargetKind == null) {
                    targetKind = tk;
                }
            } else {
                config = buildEnvConfig();
                target = cliTarget;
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
            String propFailUnmanaged = System.getProperty("rewind.failOnUnmanaged");
            if (!isBlank(propFailUnmanaged)) {
                config.failOnUnmanaged = "true".equalsIgnoreCase(propFailUnmanaged.trim())
                        || "1".equals(propFailUnmanaged.trim());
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
            String propRecordBranchPoints = System.getProperty("rewind.recordBranchPoints");
            if (!isBlank(propRecordBranchPoints)) {
                Boolean b = parseBoolOrNull(propRecordBranchPoints);
                if (b != null) {
                    config.recordBranchPoints = b;
                }
            }

            if (cliStepCostNs != null) config.stepCostNs = cliStepCostNs;
            if (cliSleepJitterPct != null) config.sleepJitterPct = cliSleepJitterPct;
            if (cliFailOnUnmanaged) config.failOnUnmanaged = true;
            if (cliForcedStep != null) config.forcedStep = cliForcedStep;
            if (cliForcedTid != null) config.forcedTid = cliForcedTid;
            if (cliRecordBranchPoints != null) config.recordBranchPoints = cliRecordBranchPoints;
        } catch (Throwable t) {
            System.err.println("[rewind-runner] Configuration error: " + t.getMessage());
            t.printStackTrace(System.err);
            System.exit(1);
            return;
        }

        if (isBlank(target)) {
            System.err.println("[rewind-runner] Missing target");
            System.exit(1);
            return;
        }
        config.haltOnUnwindTimeout = true;

        startParentGuard(parentPid, wallTimeoutMs, false);
        if (resolveStdinSentinel()) {
            startStdinSentinel();
        }

        RewindScheduler sched = null;
        Throwable failure = null;
        try {
            sched = RewindScheduler.startSession(config);
            runTarget(target, targetKind);
        } catch (Throwable t) {
            failure = unwrap(t);
            failure.printStackTrace(System.err);
        } finally {
            int exitCode = endSessionSafely(sched, failure);
            System.out.flush();
            System.err.flush();
            Runtime.getRuntime().halt(exitCode);
        }
    }

    private static int runWarmWorkerLoop() {
        PrintStream rpcOut = System.out;
        PrintStream rpcErr = System.err;
        InputStream rpcIn = System.in;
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
                    rpcOut.print("{\"op\":\"pong\",\"ok\":true}\n");
                    rpcOut.flush();
                } else if ("shutdown".equalsIgnoreCase(op)) {
                    rpcOut.print("{\"op\":\"shutdown\",\"ok\":true}\n");
                    rpcOut.flush();
                    return 0;
                } else if ("run".equalsIgnoreCase(op)) {
                    executeWarmRun(req, rpcOut, rpcErr);
                } else {
                    writeRpcError(rpcOut, "Unsupported warm worker op: " + op);
                }
            }
            return 0;
        } catch (Throwable t) {
            t.printStackTrace(rpcErr);
            return 1;
        }
    }

    @SuppressWarnings("unchecked")
    private static void executeWarmRun(Map<String, Object> req, PrintStream rpcOut, PrintStream rpcErr) {
        Properties savedProps = new Properties();
        savedProps.putAll(System.getProperties());
        TimeZone savedTz = TimeZone.getDefault();
        Locale savedLocale = Locale.getDefault();
        ClassLoader savedTccl = Thread.currentThread().getContextClassLoader();

        ParentLastUserClassLoader runLoader = null;
        RewindScheduler sched = null;
        SessionResult result = null;
        Throwable failure = null;
        String internalError = null;

        try {
            Map<String, Object> configMap;
            Object cfgObj = req.get("config");
            if (cfgObj instanceof Map<?, ?>) {
                configMap = (Map<String, Object>) cfgObj;
            } else {
                String cfgPath = strVal(req.get("configPath"));
                if (!isBlank(cfgPath)) {
                    String json = readUtf8(Paths.get(cfgPath));
                    configMap = parseJsonObject(json);
                } else {
                    configMap = req;
                }
            }

            Map<String, Object> envMap = req.get("env") instanceof Map<?, ?>
                    ? (Map<String, Object>) req.get("env")
                    : null;

            SessionConfig config = buildConfig(configMap);
            config.haltOnUnwindTimeout = false;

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
                if (configMap.get("recordBranchPoints") == null) {
                    Boolean rbpEnv = parseBoolOrNull(envMap.get("REWIND_RECORD_BRANCH_POINTS"));
                    if (rbpEnv != null) {
                        config.recordBranchPoints = rbpEnv;
                    }
                }
            }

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
            System.setProperty("rewind.staleReads", Boolean.toString(config.staleReads));

            String target = strVal(configMap.get("target"));
            if (isBlank(target)) {
                throw new IllegalArgumentException("Missing target in warm run request");
            }
            String tk = strVal(configMap.get("targetKind"));
            String targetKind = !isBlank(tk) ? tk : "auto";

            boolean shuffleCp = Boolean.TRUE.equals(boolVal(configMap.get("shuffleClasspath")));
            runLoader = new ParentLastUserClassLoader(
                    RewindRunner.class.getClassLoader(),
                    shuffleCp ? config.seed : null);

            OutputStream nullOut = new OutputStream() {
                @Override
                public void write(int b) {}

                @Override
                public void write(byte[] b, int off, int len) {}
            };
            PrintStream sink = new PrintStream(nullOut, false, StandardCharsets.UTF_8.name());
            System.setOut(sink);
            System.setErr(sink);
            Thread.currentThread().setContextClassLoader(runLoader);

            activeWarmRunWallTimeoutMs = perRunWallTimeoutMs;
            long warmStartNs = System.nanoTime();
            activeWarmRunStartNs = warmStartNs == 0L ? 1L : warmStartNs;
            sched = RewindScheduler.startSession(config);
            try {
                runTarget(target, targetKind);
            } catch (Throwable t) {
                failure = unwrap(t);
            }
        } catch (Throwable t) {
            Throwable unwrapped = unwrap(t);
            if (sched != null) {
                failure = unwrapped;
            } else {
                internalError = unwrapped.getMessage() != null ? unwrapped.getMessage() : unwrapped.toString();
            }
        } finally {
            activeWarmRunStartNs = 0L;
            activeWarmRunWallTimeoutMs = -1L;
            if (sched != null) {
                try {
                    result = sched.endSession(failure);
                } catch (Throwable endErr) {
                    if (internalError == null) {
                        internalError = endErr.getMessage() != null ? endErr.getMessage() : endErr.toString();
                    }
                }
            }
            RewindStaticMutationTracker.clearRegistry();
            if (runLoader != null) {
                try {
                    runLoader.close();
                } catch (IOException ignored) {
                }
            }
            Thread.currentThread().setContextClassLoader(savedTccl);
            TimeZone.setDefault(savedTz);
            Locale.setDefault(savedLocale);
            Properties curProps = System.getProperties();
            curProps.clear();
            curProps.putAll(savedProps);
            System.setOut(rpcOut);
            System.setErr(rpcErr);
        }

        if (result != null) {
            String workerJson = RewindScheduler.formatWorkerResultJson(result).trim();
            rpcOut.print("{\"op\":\"result\",\"ok\":true,\"result\":");
            rpcOut.print(workerJson);
            rpcOut.print("}\n");
            rpcOut.flush();
        } else {
            writeRpcError(rpcOut, internalError != null ? internalError : "Warm run failed without result");
        }
    }

    private static void writeRpcError(PrintStream rpcOut, String message) {
        StringBuilder sb = new StringBuilder(128);
        sb.append("{\"op\":\"result\",\"ok\":false,\"error\":");
        EventLog.appendJsonString(sb, message != null ? message : "unknown error");
        sb.append("}\n");
        rpcOut.print(sb.toString());
        rpcOut.flush();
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
    }

    private static ClassLoader effectiveUserLoader() {
        ClassLoader tccl = Thread.currentThread().getContextClassLoader();
        return tccl != null ? tccl : RewindRunner.class.getClassLoader();
    }

    static int endSessionSafely(RewindScheduler sched, Throwable failure) {
        int exitCode = failure == null ? 0 : 1;
        if (sched != null) {
            try {
                SessionResult result = sched.endSession(failure);
                if (result != null) {
                    exitCode = result.exitCode;
                }
            } catch (Throwable ignored) {
            }
        }
        return exitCode;
    }

    static void runTarget(String target, String targetKind) throws Throwable {
        String trimmed = target == null ? "" : target.trim();
        if (trimmed.indexOf(' ') >= 0 || trimmed.indexOf('\t') >= 0) {
            String[] parts = trimmed.split("\\s+");
            if (parts.length > 1) {
                if (!"junit".equals(targetKind) && !parts[0].contains("#")) {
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
        try {
            if ("org.testng.TestNG".equals(clazz.getName())) {
                Class<?> listenerCls = Class.forName("org.testng.ITestListener", false, clazz.getClassLoader());
                Method privateMain = clazz.getMethod("privateMain", String[].class, listenerCls);
                Object testng = privateMain.invoke(null, args, null);
                int status = (Integer) clazz.getMethod("getStatus").invoke(testng);
                if (status != 0) {
                    throw new AssertionError("org.testng.TestNG exited with status " + status);
                }
                return;
            }
            mainMethod.invoke(null, (Object) args);
        } catch (InvocationTargetException ite) {
            throw unwrap(ite);
        } finally {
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
            TestNGInvoker.tryRunSuiteXml(target, testOrderSeed, checkStateLeak);
            return;
        }

        int hashIdx = target.indexOf('#');
        String className = hashIdx >= 0 ? target.substring(0, hashIdx) : target;
        String methodName = hashIdx >= 0 ? target.substring(hashIdx + 1) : null;

        Class<?> clazz = Class.forName(className, true, effectiveUserLoader());

        boolean junitMode = "junit".equals(targetKind);
        if (methodName == null && !junitMode) {
            Method mainMethod = findPublicStaticMain(clazz);
            if (mainMethod != null) {
                invokeMainMethod(clazz, mainMethod, new String[0]);
                return;
            }
        }

        if (Modifier.isAbstract(clazz.getModifiers())) {
            return;
        }

        RewindScheduler sched = RewindScheduler.current();
        Long testOrderSeed = sched != null ? sched.getConfig().testOrderSeed : null;
        boolean checkStateLeak = sched != null && sched.getConfig().checkStateLeak;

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

        if (methodName == null) {
            if (!runJupiterFallbackClass(clazz, testOrderSeed, checkStateLeak)) {
                if (junitMode) {
                    System.err.println("[rewind-runner] Skipping JUnit class with 0 tests: " + className);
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
        try {
            for (Method bm : beforeEach) {
                tryMakeAccessible(bm);
                bm.invoke(Modifier.isStatic(bm.getModifiers()) ? null : instance);
            }
            testMethod.invoke(instance);
        } catch (Throwable t) {
            primaryFailure = unwrap(t);
        } finally {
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

        cfg.forkFromStep = longVal(m.get("forkFromStep"));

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

        Boolean failOnUnmanaged = boolVal(m.get("failOnUnmanaged"));
        if (failOnUnmanaged != null) cfg.failOnUnmanaged = failOnUnmanaged;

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
        Boolean recordBranchPoints = parseBoolOrNull(m.get("recordBranchPoints"));
        if (recordBranchPoints != null) cfg.recordBranchPoints = recordBranchPoints;
        return cfg;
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
        if (parseEnvBool("REWIND_FAIL_ON_UNMANAGED")) cfg.failOnUnmanaged = true;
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
        Boolean rbpEnv = parseBoolOrNull(System.getenv("REWIND_RECORD_BRANCH_POINTS"));
        if (rbpEnv != null) {
            cfg.recordBranchPoints = rbpEnv;
        }
        return cfg;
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

    private static boolean resolveStdinSentinel() {
        String raw = envOrProp("REWIND_STDIN_SENTINEL", "rewind.stdinSentinel");
        return raw != null && ("1".equals(raw) || "true".equalsIgnoreCase(raw));
    }

    private static void startParentGuard(
            final long parentPid,
            final long defaultWallTimeoutMs,
            final boolean warmWorkerMode
    ) {
        Thread guard = new Thread(new Runnable() {
            @Override
            public void run() {
                final long guardStartNs = System.nanoTime();
                while (true) {
                    try {
                        Thread.sleep(PARENT_GUARD_POLL_MS);
                    } catch (InterruptedException ignored) {
                        return;
                    }
                    if (parentPid > 0L && !RewindProcessSupport.isProcessAlive(parentPid)) {
                        Runtime.getRuntime().halt(137);
                    }
                    if (warmWorkerMode) {
                        long startNs = activeWarmRunStartNs;
                        if (startNs > 0L) {
                            long perRun = activeWarmRunWallTimeoutMs;
                            long effWallTimeoutMs = perRun >= 0L ? perRun : defaultWallTimeoutMs;
                            if (effWallTimeoutMs > 0L) {
                                long elapsedMs = (System.nanoTime() - startNs) / 1_000_000L;
                                if (elapsedMs > effWallTimeoutMs && activeWarmRunStartNs == startNs) {
                                    Runtime.getRuntime().halt(137);
                                }
                            }
                        }
                    } else if (defaultWallTimeoutMs > 0L) {
                        long elapsedMs = (System.nanoTime() - guardStartNs) / 1_000_000L;
                        if (elapsedMs > defaultWallTimeoutMs) {
                            Runtime.getRuntime().halt(137);
                        }
                    }
                }
            }
        }, "rewind-parent-guard");
        guard.setDaemon(true);
        guard.start();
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
