package dev.rewind.agent;

import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import dev.rewind.rt.RewindScheduler.Strategy;
import dev.rewind.rt.SplitMix64;
import dev.rewind.rt.StateSnapshot;

import java.io.IOException;
import java.lang.annotation.Annotation;
import java.lang.reflect.Constructor;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.lang.reflect.Modifier;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.Comparator;
import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;

/**
 * Standalone worker entrypoint invoked by `rewindjvm` CLI:
 * `java -javaagent:rewind-agent.jar -cp <cp> dev.rewind.agent.RewindRunner`
 * Reads REWIND_CONFIG JSON, runs ClassName#methodName (JUnit or plain), writes .worker_result.json.
 */
public final class RewindRunner {
    private RewindRunner() {}

    public static void main(String[] args) {
        boolean forceJunit = false;
        String cliTarget = null;
        for (String arg : args) {
            if ("--junit".equals(arg)) {
                forceJunit = true;
            } else if (!arg.startsWith("--") && cliTarget == null) {
                cliTarget = arg;
            }
        }

        String configPathEnv = System.getenv("REWIND_CONFIG");
        SessionConfig config;
        String target;
        String targetKind = forceJunit ? "junit" : "auto";
        try {
            if (configPathEnv != null && !configPathEnv.isBlank()) {
                String json = Files.readString(Path.of(configPathEnv), StandardCharsets.UTF_8);
                Map<String, Object> map = parseFlatJsonObject(json);
                config = buildConfig(map);
                target = strVal(map.get("target"));
                if (target == null && cliTarget != null) {
                    target = cliTarget;
                }
                String tk = strVal(map.get("targetKind"));
                if (tk != null && !forceJunit) {
                    targetKind = tk;
                }
            } else {
                config = buildEnvConfig();
                target = cliTarget;
            }
        } catch (Throwable t) {
            System.err.println("[rewind-runner] Configuration error: " + t.getMessage());
            t.printStackTrace(System.err);
            System.exit(1);
            return;
        }

        if (target == null || target.isBlank()) {
            System.err.println("[rewind-runner] Missing target");
            System.exit(1);
            return;
        }
        config.haltOnUnwindTimeout = true;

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
            return Class.forName(name, false, RewindRunner.class.getClassLoader());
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

        Class<?> clazz = Class.forName(className);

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

    private static Object instantiateTestClass(Class<?> clazz) throws Exception {
        Class<?> enclosing = clazz.getEnclosingClass();
        if (enclosing != null && !Modifier.isStatic(clazz.getModifiers())) {
            Object enclosingInstance = instantiateTestClass(enclosing);
            Constructor<?> ctor = clazz.getDeclaredConstructor(enclosing);
            ctor.setAccessible(true);
            return ctor.newInstance(enclosingInstance);
        }
        Constructor<?> ctor = clazz.getDeclaredConstructor();
        ctor.setAccessible(true);
        return ctor.newInstance();
    }

    private static void invokeLifecycleAndTest(Class<?> clazz, Method testMethod, boolean checkStateLeak)
            throws Throwable {
        testMethod.setAccessible(true);
        boolean isStatic = Modifier.isStatic(testMethod.getModifiers());
        Object instance = isStatic ? null : instantiateTestClass(clazz);

        List<Method> beforeEach = findLifecycleMethods(clazz, "org.junit.jupiter.api.BeforeEach");
        List<Method> afterEach = findLifecycleMethods(clazz, "org.junit.jupiter.api.AfterEach");

        StateSnapshot before = checkStateLeak ? StateSnapshot.capture() : null;
        Throwable primaryFailure = null;
        try {
            for (Method bm : beforeEach) {
                bm.setAccessible(true);
                bm.invoke(Modifier.isStatic(bm.getModifiers()) ? null : instance);
            }
            testMethod.invoke(instance);
        } catch (Throwable t) {
            primaryFailure = unwrap(t);
        } finally {
            for (int i = afterEach.size() - 1; i >= 0; i--) {
                Method am = afterEach.get(i);
                try {
                    am.setAccessible(true);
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
        if (before != null) {
            String diff = before.diff(StateSnapshot.capture());
            if (diff != null) {
                String testId = clazz.getName() + "#" + testMethod.getName();
                RewindScheduler sched = RewindScheduler.current();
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
            cfg.runDir = Path.of(runDir);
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
        if (pSched != null) cfg.parentSchedulePath = Path.of(pSched);

        String pEvents = strVal(m.get("parentEventsPath"));
        if (pEvents != null) cfg.parentEventsPath = Path.of(pEvents);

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
        if (tz != null && !tz.isBlank()) cfg.timezone = tz.trim();

        String loc = strVal(m.get("locale"));
        if (loc != null && !loc.isBlank()) cfg.locale = loc.trim();

        Boolean clockChaos = boolVal(m.get("clockChaos"));
        if (clockChaos != null) cfg.clockChaos = clockChaos;

        String clockPreset = strVal(m.get("clockEpochPreset"));
        if (clockPreset != null && !clockPreset.isBlank()) cfg.clockEpochPreset = clockPreset.trim();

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
        if (projectRoot != null && !projectRoot.isBlank()) cfg.projectRoot = Path.of(projectRoot);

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

        cfg.pctHorizon = longVal(m.get("pctHorizon"));

        List<String> conflictSites = strListVal(m.get("conflictSites"));
        if (!conflictSites.isEmpty()) cfg.conflictSites = new LinkedHashSet<>(conflictSites);
        return cfg;
    }

    private static boolean parseEnvBool(String name) {
        String v = System.getenv(name);
        return v != null && ("true".equalsIgnoreCase(v.trim()) || "1".equals(v.trim()));
    }

    private static SessionConfig buildEnvConfig() {
        SessionConfig cfg = new SessionConfig();
        String seedEnv = System.getenv("REWIND_SEED");
        if (seedEnv != null && !seedEnv.isBlank()) {
            cfg.seed = Long.parseUnsignedLong(seedEnv);
        }
        String stratEnv = System.getenv("REWIND_STRATEGY");
        cfg.strategy = Strategy.parse(stratEnv);
        String depthEnv = System.getenv("REWIND_DEPTH");
        if (depthEnv != null && !depthEnv.isBlank()) {
            cfg.depth = Integer.parseInt(depthEnv);
        }
        String blockEnv = System.getenv("REWIND_UNMANAGED_BLOCK_MS");
        if (blockEnv != null && !blockEnv.isBlank()) {
            cfg.unmanagedBlockMs = Long.parseLong(blockEnv);
        }
        String vCpuEnv = System.getenv("REWIND_VIRTUAL_CPUS");
        if (vCpuEnv != null && !vCpuEnv.isBlank()) {
            int parsed = Integer.parseInt(vCpuEnv.trim());
            if (parsed > 0) cfg.virtualCpus = parsed;
        }
        String tzEnv = System.getenv("REWIND_TIMEZONE");
        if (tzEnv != null && !tzEnv.isBlank()) {
            cfg.timezone = tzEnv.trim();
        }
        String locEnv = System.getenv("REWIND_LOCALE");
        if (locEnv != null && !locEnv.isBlank()) {
            cfg.locale = locEnv.trim();
        }
        if (parseEnvBool("REWIND_CLOCK_CHAOS")) cfg.clockChaos = true;
        String presetEnv = System.getenv("REWIND_CLOCK_EPOCH_PRESET");
        if (presetEnv != null && !presetEnv.isBlank()) cfg.clockEpochPreset = presetEnv.trim();
        if (parseEnvBool("REWIND_LISTDIR_SHUFFLE")) cfg.listdirShuffle = true;
        if (parseEnvBool("REWIND_HERMETIC_FS")) cfg.hermeticFs = true;
        if (parseEnvBool("REWIND_FAIL_ON_UNHERMETIC_FS")) cfg.failOnUnhermeticFs = true;
        if (parseEnvBool("REWIND_GC_CHAOS")) cfg.gcChaos = true;
        String testOrderEnv = System.getenv("REWIND_TEST_ORDER_SEED");
        if (testOrderEnv != null && !testOrderEnv.isBlank()) {
            cfg.testOrderSeed = Long.parseUnsignedLong(testOrderEnv.trim());
        }
        if (parseEnvBool("REWIND_CHECK_STATE_LEAK")) cfg.checkStateLeak = true;
        if (parseEnvBool("REWIND_DETECT_SUBPROCESS")) cfg.detectSubprocess = true;
        String projectRootEnv = System.getenv("REWIND_PROJECT_ROOT");
        if (projectRootEnv != null && !projectRootEnv.isBlank()) {
            cfg.projectRoot = Path.of(projectRootEnv.trim());
        }
        if (parseEnvBool("REWIND_DETECT_LOCK_CYCLES")) cfg.detectLockCycles = true;
        if (parseEnvBool("REWIND_DETECT_RACES")) cfg.detectRaces = true;
        if (parseEnvBool("REWIND_SPURIOUS_WAKEUPS")) cfg.spuriousWakeups = true;
        if (parseEnvBool("REWIND_STALE_READS")) cfg.staleReads = true;
        if (parseEnvBool("REWIND_TIMEOUT_CHAOS")) cfg.timeoutChaos = true;
        if (parseEnvBool("REWIND_INTERRUPT_CHAOS")) cfg.interruptChaos = true;
        if (parseEnvBool("REWIND_CHECK_RESOURCE_LEAKS")) cfg.checkResourceLeaks = true;
        if (parseEnvBool("REWIND_SEED_ENTROPY")) cfg.seedEntropy = true;
        String pctHorizonEnv = System.getenv("REWIND_PCT_HORIZON");
        if (pctHorizonEnv != null && !pctHorizonEnv.isBlank()) {
            cfg.pctHorizon = Long.parseLong(pctHorizonEnv.trim());
        }
        String conflictSitesEnv = System.getenv("REWIND_CONFLICT_SITES");
        if (conflictSitesEnv != null && !conflictSitesEnv.isBlank()) {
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
        return cfg;
    }

    private static String strVal(Object o) {
        return o instanceof String ? (String) o : null;
    }

    private static Long longVal(Object o) {
        if (o instanceof Long) return (Long) o;
        if (o instanceof Integer) return ((Integer) o).longValue();
        return null;
    }

    private static Boolean boolVal(Object o) {
        return o instanceof Boolean ? (Boolean) o : null;
    }

    private static List<String> strListVal(Object o) {
        if (!(o instanceof List<?>)) {
            return List.of();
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
        Map<String, Object> out = new LinkedHashMap<>();
        int[] pos = {0};
        skipWs(json, pos);
        if (pos[0] >= json.length() || json.charAt(pos[0]) != '{') {
            throw new IOException("Expected JSON object in REWIND_CONFIG");
        }
        pos[0]++;
        while (pos[0] < json.length()) {
            skipWs(json, pos);
            if (pos[0] < json.length() && json.charAt(pos[0]) == '}') {
                pos[0]++;
                break;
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
            }
        }
        return out;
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
