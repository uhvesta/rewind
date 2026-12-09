package dev.rewind.testng;

import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import dev.rewind.rt.RewindScheduler.Strategy;
import dev.rewind.rt.SplitMix64;
import dev.rewind.rt.StateSnapshot;
import org.testng.IHookCallBack;
import org.testng.IHookable;
import org.testng.IInvokedMethod;
import org.testng.IInvokedMethodListener;
import org.testng.IMethodInstance;
import org.testng.IMethodInterceptor;
import org.testng.ITestClass;
import org.testng.ITestContext;
import org.testng.ITestNGMethod;
import org.testng.ITestResult;
import org.testng.TestException;
import org.testng.annotations.AfterMethod;
import org.testng.annotations.Test;

import java.io.IOException;
import java.io.UncheckedIOException;
import java.lang.reflect.Method;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Comparator;
import java.util.HashSet;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.PriorityQueue;
import java.util.Set;

/**
 * TestNG listener (IInvokedMethodListener + IMethodInterceptor + IHookable) that wraps
 * each {@code @Test} method in one or more deterministic {@link RewindScheduler} sessions
 * when {@code -Drewind.active=true} is set and no outer Rewind session is already active.
 */
public final class RewindTestNGListener implements IInvokedMethodListener, IMethodInterceptor, IHookable {

    private static final long TEST_ORDER_XOR = 0x524557494E44544FL;

    private static final class PendingLeak {
        final StateSnapshot baseline;
        final boolean fromBeforeMethod;
        String testId;
        int expectedAfterMethods;
        boolean testInvoked;
        boolean hadFailure;

        PendingLeak(StateSnapshot baseline, boolean fromBeforeMethod) {
            this.baseline = baseline;
            this.fromBeforeMethod = fromBeforeMethod;
        }
    }

    private static final class ListenerState {
        RewindScheduler activeSession;
        String activeTestId;
        boolean multiSeedActive;
        long multiSeedCount;
        Throwable multiSeedSessionFailure;
        PendingLeak pendingLeak;
    }

    private final ThreadLocal<ListenerState> threadState = ThreadLocal.withInitial(ListenerState::new);

    public RewindTestNGListener() {
    }

    private static RewindScheduler startSessionUnchecked(SessionConfig cfg) {
        try {
            return RewindScheduler.startSession(cfg);
        } catch (IOException e) {
            throw new UncheckedIOException("Failed to start RewindScheduler session", e);
        }
    }

    private static boolean isRewindActive() {
        return Boolean.getBoolean("rewind.active");
    }

    private static long parseSeedsCount() {
        String raw = System.getProperty("rewind.seeds",
                System.getenv().getOrDefault("REWIND_SEEDS", "1")).trim();
        if (raw.isEmpty()) {
            return 1L;
        }
        try {
            long parsed = Long.parseLong(raw);
            return parsed > 1L ? parsed : 1L;
        } catch (NumberFormatException ignored) {
            return 1L;
        }
    }

    private static long parseBaseSeed() {
        String raw = System.getProperty("rewind.seed",
                System.getenv().getOrDefault("REWIND_SEED", "0")).trim();
        if (raw.isEmpty()) {
            return 0L;
        }
        return Long.parseUnsignedLong(raw);
    }

    @Override
    public void beforeInvocation(IInvokedMethod method, ITestResult testResult) {
        if (!isRewindActive() || method == null || testResult == null) {
            return;
        }
        ListenerState state = threadState.get();
        // If an outer session (e.g. TestNGInvoker / RewindRunner) is already running, do not interfere.
        if (state.activeSession == null && !state.multiSeedActive && RewindScheduler.current() != null) {
            return;
        }

        ITestNGMethod testMethod = method.getTestMethod();
        boolean checkStateLeak = Boolean.parseBoolean(System.getProperty("rewind.checkStateLeak", "false"));

        if (testMethod.isBeforeMethodConfiguration()) {
            if (checkStateLeak) {
                if (state.pendingLeak != null) {
                    if (state.pendingLeak.testInvoked && !state.pendingLeak.hadFailure) {
                        state.pendingLeak.baseline.diff(StateSnapshot.capture(null));
                    }
                    state.pendingLeak = null;
                }
                state.pendingLeak = new PendingLeak(StateSnapshot.capture(null), true);
            }
            return;
        }

        if (!method.isTestMethod()) {
            return;
        }

        int expectedAfter = countApplicableAfterMethods(testResult.getTestClass(), testMethod);
        String className = resolveClassName(testMethod, testResult);
        String methodName = testMethod.getMethodName();
        String testId = className + "#" + methodName;

        if (checkStateLeak) {
            if (state.pendingLeak != null && (state.pendingLeak.testInvoked || state.pendingLeak.hadFailure)) {
                state.pendingLeak = null;
            }
            if (state.pendingLeak == null) {
                state.pendingLeak = new PendingLeak(StateSnapshot.capture(null), false);
            }
            state.pendingLeak.testId = testId;
            state.pendingLeak.expectedAfterMethods = expectedAfter;
            state.pendingLeak.testInvoked = true;
        } else {
            state.pendingLeak = null;
        }

        long seeds = parseSeedsCount();
        if (seeds > 1L) {
            state.multiSeedActive = true;
            state.multiSeedCount = seeds;
            state.multiSeedSessionFailure = null;
            state.activeTestId = testId;
            return;
        }

        SessionConfig cfg = buildSessionConfig(testMethod, testResult, parseBaseSeed());
        if (cfg.checkStateLeak && expectedAfter > 0) {
            // Defer leak check until after @AfterMethod completes so setup/teardown pairs don't false-positive.
            cfg.checkStateLeak = false;
        }

        RewindScheduler sched = startSessionUnchecked(cfg);
        state.activeSession = sched;
        state.activeTestId = testId;
    }

    @Override
    public void run(IHookCallBack callBack, ITestResult testResult) {
        if (callBack == null) {
            return;
        }
        if (!isRewindActive() || testResult == null) {
            callBack.runTestMethod(testResult);
            return;
        }
        ListenerState state = threadState.get();
        if (!state.multiSeedActive || state.activeSession != null || RewindScheduler.current() != null) {
            callBack.runTestMethod(testResult);
            return;
        }

        ITestNGMethod testMethod = testResult.getMethod();
        String className = resolveClassName(testMethod, testResult);
        String methodName = testMethod.getMethodName();
        String testId = className + "#" + methodName;

        long seeds = state.multiSeedCount;
        long baseSeed = parseBaseSeed();
        int expectedAfter = countApplicableAfterMethods(testResult.getTestClass(), testMethod);
        Class<?>[] expectedExceptions = getExpectedExceptions(testMethod);

        long executedSeeds = 0L;
        for (long i = 0L; i < seeds; i++) {
            long curSeed = baseSeed + i;
            executedSeeds = i + 1L;
            SessionConfig cfg = buildSessionConfig(testMethod, testResult, curSeed);
            if (cfg.checkStateLeak && expectedAfter > 0) {
                cfg.checkStateLeak = false;
            }

            RewindScheduler sched = startSessionUnchecked(cfg);
            SessionResult result;
            Throwable iterFailure = null;
            boolean iterFailed = false;
            try {
                callBack.runTestMethod(testResult);
                Throwable thrown = testResult.getThrowable();
                if (expectedExceptions.length == 0) {
                    if (thrown != null) {
                        iterFailed = true;
                        iterFailure = thrown;
                    }
                } else {
                    if (thrown == null) {
                        iterFailed = true;
                        iterFailure = new TestException("Method " + testMethod.getMethodName()
                                + " should have thrown an exception of type " + java.util.Arrays.toString(expectedExceptions));
                    } else if (!matchesExpectedException(thrown, expectedExceptions)) {
                        iterFailed = true;
                        iterFailure = thrown;
                    }
                }
            } catch (Throwable t) {
                iterFailed = true;
                iterFailure = t;
            } finally {
                result = sched.endSession(iterFailure);
            }

            if (iterFailed || !"pass".equals(result.status)) {
                printMultiSeedFailure(testId, curSeed, result);
                if (!iterFailed) {
                    state.multiSeedSessionFailure = buildSessionFailureThrowable(result, curSeed);
                }
                break;
            }
        }

        if (state.multiSeedSessionFailure == null && testResult.getThrowable() == null) {
            System.out.println("[rewind] " + testId + " status=pass seeds=" + executedSeeds + "/" + seeds);
        }
    }

    @Override
    public void afterInvocation(IInvokedMethod method, ITestResult testResult) {
        if (!isRewindActive() || method == null || testResult == null) {
            return;
        }
        ListenerState state = threadState.get();
        ITestNGMethod testMethod = method.getTestMethod();

        if (testMethod.isBeforeMethodConfiguration()) {
            if (state.activeSession == null && !state.multiSeedActive && RewindScheduler.current() != null) {
                return;
            }
            if (state.pendingLeak != null && isResultFailed(testResult)) {
                state.pendingLeak.hadFailure = true;
            }
            return;
        }

        if (method.isTestMethod()) {
            if (state.multiSeedActive) {
                state.multiSeedActive = false;
                state.multiSeedCount = 0L;
                state.activeTestId = null;

                Throwable sessionFailure = state.multiSeedSessionFailure;
                state.multiSeedSessionFailure = null;

                boolean testFailed = isResultFailed(testResult);
                if (sessionFailure != null) {
                    if (state.pendingLeak != null) {
                        state.pendingLeak.hadFailure = true;
                    }
                    if (!testFailed) {
                        testResult.setStatus(ITestResult.FAILURE);
                        testResult.setThrowable(sessionFailure);
                        testFailed = true;
                    }
                } else if (testFailed && state.pendingLeak != null) {
                    state.pendingLeak.hadFailure = true;
                }

                if (state.pendingLeak != null && state.pendingLeak.expectedAfterMethods == 0) {
                    if (state.pendingLeak.fromBeforeMethod && !testFailed && !state.pendingLeak.hadFailure) {
                        String diff = state.pendingLeak.baseline.diff(StateSnapshot.capture(null));
                        if (diff != null) {
                            AssertionError leakErr = new AssertionError(
                                    "State leak detected after " + state.pendingLeak.testId + ": " + diff);
                            testResult.setStatus(ITestResult.FAILURE);
                            testResult.setThrowable(leakErr);
                        }
                    }
                    state.pendingLeak = null;
                }
                return;
            }

            RewindScheduler sched = state.activeSession;
            if (sched == null) {
                return;
            }
            String testId = state.activeTestId;
            state.activeSession = null;
            state.activeTestId = null;

            boolean testFailed = isResultFailed(testResult);
            Throwable failure = testFailed
                    ? (testResult.getThrowable() != null
                            ? testResult.getThrowable()
                            : new AssertionError("Test failed: " + testResult.getName()))
                    : null;

            if (state.pendingLeak != null && state.pendingLeak.expectedAfterMethods == 0) {
                if (state.pendingLeak.fromBeforeMethod) {
                    String diff = state.pendingLeak.baseline.diff(StateSnapshot.capture(sched));
                    if (diff != null) {
                        sched.recordStateLeak(state.pendingLeak.testId, diff);
                        if (failure == null && !state.pendingLeak.hadFailure) {
                            AssertionError leakErr = new AssertionError(
                                    "State leak detected after " + state.pendingLeak.testId + ": " + diff);
                            failure = leakErr;
                            testResult.setStatus(ITestResult.FAILURE);
                            testResult.setThrowable(leakErr);
                            testFailed = true;
                        }
                    }
                }
                state.pendingLeak = null;
            }

            SessionResult result = sched.endSession(failure);
            printSummary(testId, result);

            if (!"pass".equals(result.status)) {
                if (state.pendingLeak != null) {
                    state.pendingLeak.hadFailure = true;
                }
                if (!testFailed) {
                    Throwable sessionErr = buildSessionFailureThrowable(result, null);
                    testResult.setStatus(ITestResult.FAILURE);
                    testResult.setThrowable(sessionErr);
                }
            } else if (testFailed && state.pendingLeak != null) {
                state.pendingLeak.hadFailure = true;
            }
            return;
        }

        if (testMethod.isAfterMethodConfiguration()) {
            if (state.activeSession == null && !state.multiSeedActive && RewindScheduler.current() != null) {
                return;
            }
            PendingLeak pending = state.pendingLeak;
            if (pending == null) {
                return;
            }
            if (isResultFailed(testResult)) {
                pending.hadFailure = true;
            }
            pending.expectedAfterMethods--;
            if (pending.expectedAfterMethods <= 0) {
                String diff = pending.baseline.diff(StateSnapshot.capture(null));
                if (diff != null && !pending.hadFailure) {
                    AssertionError err = new AssertionError(
                            "State leak detected after " + pending.testId + ": " + diff);
                    testResult.setStatus(ITestResult.FAILURE);
                    testResult.setThrowable(err);
                }
                state.pendingLeak = null;
            }
        }
    }

    @Override
    public List<IMethodInstance> intercept(List<IMethodInstance> methods, ITestContext context) {
        if (!isRewindActive() || RewindScheduler.current() != null || methods == null || methods.size() <= 1) {
            return methods;
        }
        String orderSeedProp = System.getProperty("rewind.testOrderSeed");
        if (orderSeedProp == null || orderSeedProp.isBlank()) {
            return methods;
        }
        long orderSeed = Long.parseUnsignedLong(orderSeedProp.trim());
        return shuffleMethods(methods, orderSeed);
    }

    /**
     * Deterministically shuffles TestNG method instances using {@link SplitMix64}
     * while respecting {@code dependsOnMethods} and {@code dependsOnGroups}.
     */
    public static List<IMethodInstance> shuffleMethods(List<IMethodInstance> methods, long seed) {
        if (methods == null || methods.size() <= 1) {
            return methods == null ? Collections.emptyList() : new ArrayList<>(methods);
        }

        final int n = methods.size();
        class IndexedInstance {
            final IMethodInstance instance;
            final int origIndex;
            final String sortKey;

            IndexedInstance(IMethodInstance instance, int origIndex) {
                this.instance = instance;
                this.origIndex = origIndex;
                ITestNGMethod m = instance.getMethod();
                this.sortKey = m.getRealClass().getName() + "#" + m.getMethodName();
            }
        }

        List<IndexedInstance> sorted = new ArrayList<>(n);
        for (int i = 0; i < n; i++) {
            sorted.add(new IndexedInstance(methods.get(i), i));
        }
        sorted.sort(Comparator
                .comparing((IndexedInstance x) -> x.sortKey)
                .thenComparingInt(x -> x.origIndex));

        List<Set<Integer>> dependents = new ArrayList<>(n);
        int[] inDegree = new int[n];
        for (int i = 0; i < n; i++) {
            dependents.add(new LinkedHashSet<>());
        }

        for (int v = 0; v < n; v++) {
            ITestNGMethod mv = sorted.get(v).instance.getMethod();
            String[] depMethods = mv.getMethodsDependedUpon();
            String[] depGroups = mv.getGroupsDependedUpon();
            Set<ITestNGMethod> upstream = mv.upstreamDependencies();

            for (int u = 0; u < n; u++) {
                if (u == v) {
                    continue;
                }
                ITestNGMethod mu = sorted.get(u).instance.getMethod();
                boolean depends = (upstream != null && upstream.contains(mu))
                        || matchesAnyMethodDependency(depMethods, mu, mv)
                        || matchesAnyGroupDependency(depGroups, mu.getGroups());
                if (depends && dependents.get(u).add(v)) {
                    inDegree[v]++;
                }
            }
        }

        SplitMix64 rng = new SplitMix64(seed ^ TEST_ORDER_XOR);
        long[] priorities = new long[n];
        for (int i = 0; i < n; i++) {
            priorities[i] = rng.nextU64();
        }

        PriorityQueue<Integer> ready = new PriorityQueue<>((a, b) -> {
            int cmp = Long.compareUnsigned(priorities[a], priorities[b]);
            return cmp != 0 ? cmp : Integer.compare(a, b);
        });
        for (int i = 0; i < n; i++) {
            if (inDegree[i] == 0) {
                ready.add(i);
            }
        }

        List<IMethodInstance> out = new ArrayList<>(n);
        boolean[] emitted = new boolean[n];
        while (!ready.isEmpty()) {
            int cur = ready.poll();
            emitted[cur] = true;
            out.add(sorted.get(cur).instance);
            for (int dep : dependents.get(cur)) {
                inDegree[dep]--;
                if (inDegree[dep] == 0) {
                    ready.add(dep);
                }
            }
        }

        if (out.size() < n) {
            List<Integer> remaining = new ArrayList<>();
            for (int i = 0; i < n; i++) {
                if (!emitted[i]) {
                    remaining.add(i);
                }
            }
            remaining.sort((a, b) -> {
                int cmp = Long.compareUnsigned(priorities[a], priorities[b]);
                return cmp != 0 ? cmp : Integer.compare(a, b);
            });
            for (int idx : remaining) {
                out.add(sorted.get(idx).instance);
            }
        }

        return out;
    }

    public static int countApplicableAfterMethods(org.testng.IClass testClass, ITestNGMethod testMethod) {
        ITestClass resolved = (testMethod != null && testMethod.getTestClass() != null)
                ? testMethod.getTestClass()
                : (testClass instanceof ITestClass ? (ITestClass) testClass : null);
        if (resolved == null) {
            return 0;
        }
        ITestNGMethod[] afterMethods = resolved.getAfterTestMethods();
        if (afterMethods == null || afterMethods.length == 0) {
            return 0;
        }
        Set<String> testGroups = new HashSet<>();
        if (testMethod != null && testMethod.getGroups() != null) {
            Collections.addAll(testGroups, testMethod.getGroups());
        }
        int count = 0;
        for (ITestNGMethod am : afterMethods) {
            if (am == null || !am.getEnabled()) {
                continue;
            }
            String[] onlyForGroups = getAfterMethodOnlyForGroups(am);
            if (onlyForGroups != null && onlyForGroups.length > 0) {
                boolean matches = false;
                for (String g : onlyForGroups) {
                    if (testGroups.contains(g)) {
                        matches = true;
                        break;
                    }
                }
                if (!matches) {
                    continue;
                }
            }
            count++;
        }
        return count;
    }

    private static String[] getAfterMethodOnlyForGroups(ITestNGMethod method) {
        try {
            Method m = method.getConstructorOrMethod().getMethod();
            if (m != null) {
                AfterMethod ann = m.getAnnotation(AfterMethod.class);
                if (ann != null) {
                    return ann.onlyForGroups();
                }
            }
        } catch (Throwable ignored) {
        }
        return null;
    }

    private static Class<?>[] getExpectedExceptions(ITestNGMethod method) {
        try {
            Method m = method.getConstructorOrMethod().getMethod();
            if (m != null) {
                Test ann = m.getAnnotation(Test.class);
                if (ann != null && ann.expectedExceptions().length > 0) {
                    return ann.expectedExceptions();
                }
            }
        } catch (Throwable ignored) {
        }
        return new Class<?>[0];
    }

    private static boolean matchesExpectedException(Throwable thrown, Class<?>[] expectedExceptions) {
        if (thrown == null) {
            return false;
        }
        for (Class<?> cls : expectedExceptions) {
            if (cls != null && cls.isInstance(thrown)) {
                return true;
            }
        }
        return false;
    }

    private static boolean matchesAnyMethodDependency(
            String[] depMethods, ITestNGMethod candidate, ITestNGMethod dependent) {
        if (depMethods == null || depMethods.length == 0) {
            return false;
        }
        String candName = candidate.getMethodName();
        String candQual = stripParens(candidate.getQualifiedName());
        String candRealClassMethod = candidate.getRealClass().getName() + "." + candName;
        String candDeclClassMethod = null;
        try {
            candDeclClassMethod = candidate.getConstructorOrMethod().getDeclaringClass().getName() + "." + candName;
        } catch (Throwable ignored) {
        }

        for (String raw : depMethods) {
            if (raw == null) {
                continue;
            }
            String dep = stripParens(raw.trim());
            if (dep.isEmpty()) {
                continue;
            }
            if (dep.equals(candQual) || dep.equals(candRealClassMethod) || dep.equals(candDeclClassMethod)) {
                return true;
            }
            if (dep.indexOf('.') < 0 && dep.equals(candName)) {
                Class<?> candCls = candidate.getRealClass();
                Class<?> depCls = dependent.getRealClass();
                if (candCls.equals(depCls) || candCls.isAssignableFrom(depCls) || depCls.isAssignableFrom(candCls)) {
                    return true;
                }
            }
        }
        return false;
    }

    private static boolean matchesAnyGroupDependency(String[] depGroups, String[] candidateGroups) {
        if (depGroups == null || depGroups.length == 0 || candidateGroups == null || candidateGroups.length == 0) {
            return false;
        }
        for (String dg : depGroups) {
            if (dg == null) {
                continue;
            }
            for (String cg : candidateGroups) {
                if (dg.equals(cg)) {
                    return true;
                }
            }
        }
        return false;
    }

    private static String stripParens(String name) {
        if (name == null) {
            return null;
        }
        int idx = name.indexOf('(');
        return idx >= 0 ? name.substring(0, idx) : name;
    }

    private static SessionConfig buildSessionConfig(ITestNGMethod testMethod, ITestResult testResult, long seed) {
        SessionConfig cfg = new SessionConfig();
        cfg.mode = Mode.RUN;

        String strat = System.getProperty("rewind.strategy", System.getenv().getOrDefault("REWIND_STRATEGY", "pct"));
        cfg.strategy = Strategy.parse(strat);
        cfg.seed = seed;
        cfg.depth = Integer.parseInt(
                System.getProperty("rewind.depth", System.getenv().getOrDefault("REWIND_DEPTH", "3")).trim());
        cfg.maxSteps = Long.parseLong(System.getProperty("rewind.maxSteps", "100000").trim());
        cfg.timeoutVirtualNs = Long.parseLong(System.getProperty("rewind.timeoutVirtualMs", "30000").trim()) * 1_000_000L;
        cfg.unmanagedBlockMs = Long.parseLong(System.getProperty("rewind.unmanagedBlockMs",
                System.getenv().getOrDefault("REWIND_UNMANAGED_BLOCK_MS", "2000")).trim());

        String granularity = System.getProperty("rewind.granularity");
        if (granularity != null && !granularity.isBlank()) {
            System.setProperty("rewind.granularity", granularity.trim());
        }
        String recordEvents = System.getProperty("rewind.recordEvents");
        if (recordEvents != null && !recordEvents.isBlank()) {
            System.setProperty("rewind.recordEvents", recordEvents.trim());
        }

        cfg.clockChaos = Boolean.parseBoolean(System.getProperty("rewind.clockChaos", "false"));
        String clockPreset = System.getProperty("rewind.clockEpochPreset");
        if (clockPreset != null && !clockPreset.isBlank()) {
            cfg.clockEpochPreset = clockPreset.trim();
        }
        cfg.listdirShuffle = Boolean.parseBoolean(System.getProperty("rewind.listdirShuffle", "false"));
        cfg.hermeticFs = Boolean.parseBoolean(System.getProperty("rewind.hermeticFs", "false"));
        cfg.failOnUnhermeticFs = Boolean.parseBoolean(System.getProperty("rewind.failOnUnhermeticFs", "false"));
        cfg.gcChaos = Boolean.parseBoolean(System.getProperty("rewind.gcChaos", "false"));
        cfg.checkStateLeak = Boolean.parseBoolean(System.getProperty("rewind.checkStateLeak", "false"));
        cfg.detectSubprocess = Boolean.parseBoolean(System.getProperty("rewind.detectSubprocess", "false"));
        cfg.detectExternalIo = Boolean.parseBoolean(System.getProperty("rewind.detectExternalIo", "false"));
        cfg.failOnExternalIo = Boolean.parseBoolean(System.getProperty("rewind.failOnExternalIo", "false"));

        String faultInjectProp = System.getProperty("rewind.faultInject");
        if (faultInjectProp != null && !faultInjectProp.isBlank()) {
            List<String> faults = new ArrayList<>();
            for (String f : faultInjectProp.split(",")) {
                String trimmed = f.trim();
                if (!trimmed.isEmpty()) {
                    faults.add(trimmed);
                }
            }
            cfg.faultInject = faults;
        }

        String testOrderSeedProp = System.getProperty("rewind.testOrderSeed");
        if (testOrderSeedProp != null && !testOrderSeedProp.isBlank()) {
            cfg.testOrderSeed = Long.parseUnsignedLong(testOrderSeedProp.trim());
        }
        String projectRootProp = System.getProperty("rewind.projectRoot");
        if (projectRootProp != null && !projectRootProp.isBlank()) {
            cfg.projectRoot = Path.of(projectRootProp.trim());
        }

        String storeDir = System.getProperty("rewind.storeDir", System.getenv("REWIND_STORE_DIR"));
        if (storeDir != null && !storeDir.isBlank()) {
            String className = resolveClassName(testMethod, testResult);
            String methodName = testMethod.getMethodName();
            String testSlug = className + "_" + methodName + "_seed" + Long.toUnsignedString(cfg.seed);
            cfg.runDir = Path.of(storeDir).resolve(testSlug).toAbsolutePath();
            cfg.runId = testSlug;
        }
        return cfg;
    }

    private static String resolveClassName(ITestNGMethod method, ITestResult testResult) {
        if (testResult.getTestClass() != null && testResult.getTestClass().getName() != null) {
            return testResult.getTestClass().getName();
        }
        return method.getRealClass().getName();
    }

    private static boolean isResultFailed(ITestResult result) {
        return result.getStatus() == ITestResult.FAILURE || result.getThrowable() != null;
    }

    private static Throwable buildSessionFailureThrowable(SessionResult result, Long failingSeed) {
        String seedSuffix = failingSeed != null ? (" (seed=" + Long.toUnsignedString(failingSeed) + ")") : "";
        if (result.failure != null) {
            String detail = result.failure.message != null && !result.failure.message.isBlank()
                    ? result.failure.message
                    : result.status;
            return new AssertionError("[rewind:" + result.failure.kind + "]" + seedSuffix + " " + detail);
        }
        return new AssertionError("[rewind] Session failed with status=" + result.status + seedSuffix);
    }

    private static void printSummary(String testId, SessionResult result) {
        StringBuilder msg = new StringBuilder();
        msg.append("[rewind] ").append(testId)
                .append(" status=").append(result.status)
                .append(" steps=").append(result.steps);
        if (result.runDir != null) {
            msg.append(" events=file://").append(result.runDir.resolve("events.jsonl").toAbsolutePath())
                    .append(" schedule=file://").append(result.runDir.resolve("schedule.bin").toAbsolutePath());
        }
        System.out.println(msg);
    }

    private static void printMultiSeedFailure(String testId, long seed, SessionResult result) {
        StringBuilder msg = new StringBuilder();
        msg.append("[rewind] FAIL ").append(testId)
                .append(" seed=").append(Long.toUnsignedString(seed))
                .append(" status=").append(result.status)
                .append(" steps=").append(result.steps);
        if (result.runDir != null) {
            msg.append(" events=file://").append(result.runDir.resolve("events.jsonl").toAbsolutePath())
                    .append(" schedule=file://").append(result.runDir.resolve("schedule.bin").toAbsolutePath());
        }
        System.out.println(msg);
    }
}
