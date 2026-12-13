package dev.rewind.agent;

import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindStaticMutationTracker;
import dev.rewind.rt.StateSnapshot;
import org.junit.platform.engine.ConfigurationParameters;
import org.junit.platform.engine.DiscoveryFilter;
import org.junit.platform.engine.DiscoverySelector;
import org.junit.platform.engine.EngineDiscoveryRequest;
import org.junit.platform.engine.EngineExecutionListener;
import org.junit.platform.engine.ExecutionRequest;
import org.junit.platform.engine.TestDescriptor;
import org.junit.platform.engine.TestEngine;
import org.junit.platform.engine.TestExecutionResult;
import org.junit.platform.engine.TestSource;
import org.junit.platform.engine.UniqueId;
import org.junit.platform.engine.discovery.DiscoverySelectors;
import org.junit.platform.engine.support.descriptor.MethodSource;

import java.lang.reflect.Method;
import java.lang.reflect.Modifier;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.Comparator;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.ServiceLoader;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;

/**
 * Executes JUnit Platform targets (including @TestTemplate, @ParameterizedTest,
 * @RepeatedTest, @Nested, @BeforeAll/@AfterAll, @RegisterExtension, and @Disabled) inside RewindRunner.
 * Uses LauncherFactory when junit-platform-launcher is present, and falls back to
 * ServiceLoader<TestEngine> when only junit-platform-engine is on the classpath.
 */
final class JUnitPlatformInvoker {
    private JUnitPlatformInvoker() {}

    /** ABORTED (assumption failure) is a skip, not an executed test. */
    static void countFinished(TestExecutionResult result) {
        if (result.getStatus() == TestExecutionResult.Status.ABORTED) {
            TestRunCounts.skipped();
        } else {
            TestRunCounts.executed();
        }
    }

    static boolean tryRun(Class<?> clazz, String methodName) throws Throwable {
        return tryRun(clazz, methodName, null, false);
    }

    static boolean tryRun(Class<?> clazz, String methodName, Long testOrderSeed, boolean checkStateLeak)
            throws Throwable {
        if (testOrderSeed != null) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.recordTestOrderShuffle(testOrderSeed);
            }
        }
        List<DiscoverySelector> selectors = buildSelectors(clazz, methodName);
        if (isLauncherAvailable()) {
            return LauncherBridge.run(selectors, testOrderSeed, checkStateLeak);
        }
        return tryRunWithServiceLoader(selectors, testOrderSeed, checkStateLeak);
    }

    static boolean tryRunWithServiceLoader(Class<?> clazz, String methodName) throws Throwable {
        return tryRunWithServiceLoader(buildSelectors(clazz, methodName), null, false);
    }

    static boolean tryRunWithServiceLoader(
            Class<?> clazz, String methodName, Long testOrderSeed, boolean checkStateLeak) throws Throwable {
        if (testOrderSeed != null) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.recordTestOrderShuffle(testOrderSeed);
            }
        }
        return tryRunWithServiceLoader(buildSelectors(clazz, methodName), testOrderSeed, checkStateLeak);
    }

    private static List<DiscoverySelector> buildSelectors(Class<?> clazz, String methodName) throws NoSuchMethodException {
        List<DiscoverySelector> selectors = new ArrayList<>();
        if (methodName == null) {
            selectors.add(DiscoverySelectors.selectClass(clazz));
        } else {
            List<Method> matches = findMethodsByNameAnyArity(clazz, methodName);
            if (matches.isEmpty()) {
                throw new NoSuchMethodException("Method " + methodName + " not found on " + clazz.getName());
            }
            boolean nestedInner = isNestedInnerClass(clazz);
            List<Class<?>> enclosing = nestedInner ? enclosingClassesFor(clazz) : Collections.emptyList();
            for (Method m : matches) {
                if (nestedInner) {
                    selectors.add(DiscoverySelectors.selectNestedMethod(enclosing, clazz, m));
                } else {
                    selectors.add(DiscoverySelectors.selectMethod(clazz, m));
                }
            }
        }
        return selectors;
    }

    private static boolean isLauncherAvailable() {
        ClassLoader cl = JUnitPlatformInvoker.class.getClassLoader();
        String[] classes = {
                "org.junit.platform.launcher.core.LauncherFactory",
                "org.junit.platform.launcher.core.LauncherDiscoveryRequestBuilder",
                "org.junit.platform.launcher.Launcher",
                "org.junit.platform.launcher.TestPlan"
        };
        for (String name : classes) {
            try {
                Class.forName(name, false, cl);
            } catch (ClassNotFoundException | NoClassDefFoundError ignored) {
                return false;
            }
        }
        return true;
    }

    @SuppressWarnings("deprecation")
    private static boolean tryRunWithServiceLoader(
            List<DiscoverySelector> selectors, Long testOrderSeed, boolean checkStateLeak) throws Throwable {
        Map<String, String> paramMap = new LinkedHashMap<>();
        paramMap.put("junit.jupiter.execution.parallel.enabled", "false");
        if (testOrderSeed != null) {
            paramMap.put("junit.jupiter.testmethod.order.default", "org.junit.jupiter.api.MethodOrderer$Random");
            paramMap.put("junit.jupiter.execution.order.random.seed", Long.toString(testOrderSeed));
            paramMap.put("junit.jupiter.testclass.order.default", "org.junit.jupiter.api.ClassOrderer$Random");
        }
        ConfigurationParameters configParams = new ConfigurationParameters() {
            @Override
            public Optional<String> get(String key) {
                return Optional.ofNullable(paramMap.get(key));
            }

            @Override
            public Optional<Boolean> getBoolean(String key) {
                String v = paramMap.get(key);
                return v != null ? Optional.of(Boolean.parseBoolean(v)) : Optional.empty();
            }

            @Override
            public int size() {
                return paramMap.size();
            }

            @Override
            public Set<String> keySet() {
                return Collections.unmodifiableSet(paramMap.keySet());
            }
        };

        EngineDiscoveryRequest discoveryRequest = new EngineDiscoveryRequest() {
            @Override
            public <T extends DiscoverySelector> List<T> getSelectorsByType(Class<T> selectorType) {
                List<T> matching = new ArrayList<>();
                for (DiscoverySelector selector : selectors) {
                    if (selectorType.isInstance(selector)) {
                        matching.add(selectorType.cast(selector));
                    }
                }
                return matching;
            }

            @Override
            public <T extends DiscoveryFilter<?>> List<T> getFiltersByType(Class<T> filterType) {
                return Collections.emptyList();
            }

            @Override
            public ConfigurationParameters getConfigurationParameters() {
                return configParams;
            }
        };

        List<TestEngine> engines = new ArrayList<>();
        for (TestEngine engine : ServiceLoader.load(TestEngine.class)) {
            engines.add(engine);
        }
        if (engines.isEmpty()) {
            for (TestEngine engine : ServiceLoader.load(TestEngine.class, JUnitPlatformInvoker.class.getClassLoader())) {
                engines.add(engine);
            }
        }
        if (engines.isEmpty()) {
            return false;
        }
        engines.sort(Comparator.comparing(TestEngine::getId));

        AtomicInteger executedOrSkipped = new AtomicInteger(0);
        AtomicReference<Throwable> firstFailure = new AtomicReference<>();
        AtomicBoolean targetStarted = new AtomicBoolean(false);
        Map<UniqueId, StateSnapshot> snapshots = checkStateLeak ? new ConcurrentHashMap<>() : null;
        Map<UniqueId, RewindStaticMutationTracker.Snapshot> staticSnapshots = new ConcurrentHashMap<>();

        EngineExecutionListener listener = new EngineExecutionListener() {
            @Override
            public void executionStarted(TestDescriptor testDescriptor) {
                if (testDescriptor.isTest()
                        || (testDescriptor.isContainer() && testDescriptor.getSource().isPresent())) {
                    String testId = resolveTestId(testDescriptor);
                    RewindScheduler sched = RewindScheduler.current();
                    if (sched != null && targetStarted.compareAndSet(false, true)) {
                        String targetName = sched.getTargetName();
                        sched.markTargetStart(targetName != null ? targetName : testId, "junit5");
                    }
                }
                if (testDescriptor.isTest()) {
                    String testId = resolveTestId(testDescriptor);
                    RewindScheduler sched = RewindScheduler.current();
                    if (sched != null) {
                        sched.setCurrentTestId(testId);
                        if (RewindScheduler.isCheckStaticMutationActive()) {
                            RewindStaticMutationTracker.Snapshot snap = RewindStaticMutationTracker.captureSnapshot();
                            if (sched.getSessionStaticSnapshot() == null) {
                                sched.setSessionStaticSnapshot(snap);
                            }
                            staticSnapshots.put(testDescriptor.getUniqueId(), snap);
                        }
                    }
                    if (snapshots != null) {
                        snapshots.put(testDescriptor.getUniqueId(), StateSnapshot.capture());
                    }
                }
            }

            @Override
            public void executionSkipped(TestDescriptor testDescriptor, String reason) {
                if (snapshots != null) {
                    snapshots.remove(testDescriptor.getUniqueId());
                }
                staticSnapshots.remove(testDescriptor.getUniqueId());
                if (testDescriptor.isTest()
                        || (testDescriptor.isContainer() && testDescriptor.getParent().isPresent())) {
                    executedOrSkipped.incrementAndGet();
                    TestRunCounts.skipped();
                }
            }

            @Override
            public void executionFinished(TestDescriptor testDescriptor, TestExecutionResult testExecutionResult) {
                StateSnapshot before = (snapshots != null && testDescriptor.isTest())
                        ? snapshots.remove(testDescriptor.getUniqueId())
                        : null;
                RewindStaticMutationTracker.Snapshot staticBefore = testDescriptor.isTest()
                        ? staticSnapshots.remove(testDescriptor.getUniqueId())
                        : null;
                if (testDescriptor.isTest()) {
                    executedOrSkipped.incrementAndGet();
                    countFinished(testExecutionResult);
                }
                if (testExecutionResult.getStatus() == TestExecutionResult.Status.FAILED) {
                    Throwable err = testExecutionResult.getThrowable()
                            .orElseGet(() -> new AssertionError("Test failed: " + testDescriptor.getDisplayName()));
                    RewindScheduler sched = RewindScheduler.current();
                    if (sched != null && RewindScheduler.isAssertionThrowable(err)) {
                        sched.markAssertionEntry(resolveTestId(testDescriptor), err);
                    }
                    firstFailure.compareAndSet(null, err);
                } else if (testDescriptor.isTest()
                        && testExecutionResult.getStatus() == TestExecutionResult.Status.SUCCESSFUL) {
                    RewindScheduler sched = RewindScheduler.current();
                    if (sched != null) {
                        sched.markAssertionEntry(resolveTestId(testDescriptor), null);
                    }
                }
                if (staticBefore != null && RewindScheduler.isCheckStaticMutationActive()) {
                    RewindScheduler sched = RewindScheduler.current();
                    if (sched != null) {
                        String testId = resolveTestId(testDescriptor);
                        List<String> mutations = RewindStaticMutationTracker.diff(
                                staticBefore, RewindStaticMutationTracker.captureSnapshot(), testId);
                        if (!mutations.isEmpty()) {
                            sched.recordStaticMutation(testId, mutations);
                        }
                    }
                }
                if (before != null) {
                    String diff = before.diff(StateSnapshot.capture());
                    if (diff != null) {
                        RewindScheduler sched = RewindScheduler.current();
                        if (sched != null) {
                            sched.recordStateLeak(testDescriptor.getDisplayName(), diff);
                        }
                        if (testExecutionResult.getStatus() == TestExecutionResult.Status.SUCCESSFUL) {
                            firstFailure.compareAndSet(null, new AssertionError(
                                    "State leak detected after " + testDescriptor.getDisplayName() + ": " + diff));
                        }
                    }
                }
            }
        };

        boolean ok = false;
        try {
            for (TestEngine engine : engines) {
                TestDescriptor root = engine.discover(discoveryRequest, UniqueId.forEngine(engine.getId()));
                if (TestDescriptor.containsTests(root)) {
                    engine.execute(new ExecutionRequest(root, listener, configParams));
                }
            }

            Throwable failure = firstFailure.get();
            if (failure != null) {
                throw failure;
            }
            ok = true;
            return executedOrSkipped.get() > 0;
        } finally {
            if (targetStarted.get()) {
                RewindScheduler sched = RewindScheduler.current();
                if (sched != null) {
                    sched.markTargetEnd(sched.getTargetName(), ok);
                }
            }
        }
    }

    private static final class LauncherBridge {
        private LauncherBridge() {}

        static boolean run(List<DiscoverySelector> selectors, Long testOrderSeed, boolean checkStateLeak)
                throws Throwable {
            org.junit.platform.launcher.core.LauncherDiscoveryRequestBuilder builder =
                    org.junit.platform.launcher.core.LauncherDiscoveryRequestBuilder.request()
                            .selectors(selectors)
                            .configurationParameter("junit.jupiter.execution.parallel.enabled", "false");
            if (testOrderSeed != null) {
                builder.configurationParameter(
                                "junit.jupiter.testmethod.order.default",
                                "org.junit.jupiter.api.MethodOrderer$Random")
                        .configurationParameter(
                                "junit.jupiter.execution.order.random.seed",
                                Long.toString(testOrderSeed))
                        .configurationParameter(
                                "junit.jupiter.testclass.order.default",
                                "org.junit.jupiter.api.ClassOrderer$Random");
            }
            org.junit.platform.launcher.LauncherDiscoveryRequest request = builder.build();

            org.junit.platform.launcher.Launcher launcher =
                    org.junit.platform.launcher.core.LauncherFactory.create();
            org.junit.platform.launcher.TestPlan plan = launcher.discover(request);
            if (!plan.containsTests()) {
                return false;
            }

            AtomicInteger executedOrSkipped = new AtomicInteger(0);
            AtomicReference<Throwable> firstFailure = new AtomicReference<>();
            AtomicBoolean targetStarted = new AtomicBoolean(false);
            Map<String, StateSnapshot> snapshots = checkStateLeak ? new ConcurrentHashMap<>() : null;
            Map<String, RewindStaticMutationTracker.Snapshot> staticSnapshots = new ConcurrentHashMap<>();

            boolean ok = false;
            try {
                launcher.execute(plan, new org.junit.platform.launcher.TestExecutionListener() {
                    @Override
                    public void executionStarted(org.junit.platform.launcher.TestIdentifier testIdentifier) {
                        if (testIdentifier.isTest()
                                || (testIdentifier.isContainer() && testIdentifier.getSource().isPresent())) {
                            String testId = resolveTestId(testIdentifier);
                            RewindScheduler sched = RewindScheduler.current();
                            if (sched != null && targetStarted.compareAndSet(false, true)) {
                                String targetName = sched.getTargetName();
                                sched.markTargetStart(targetName != null ? targetName : testId, "junit5");
                            }
                        }
                        if (testIdentifier.isTest()) {
                        String testId = resolveTestId(testIdentifier);
                        RewindScheduler sched = RewindScheduler.current();
                        if (sched != null) {
                            sched.setCurrentTestId(testId);
                            if (RewindScheduler.isCheckStaticMutationActive()) {
                                RewindStaticMutationTracker.Snapshot snap = RewindStaticMutationTracker.captureSnapshot();
                                if (sched.getSessionStaticSnapshot() == null) {
                                    sched.setSessionStaticSnapshot(snap);
                                }
                                staticSnapshots.put(testIdentifier.getUniqueId(), snap);
                            }
                        }
                        if (snapshots != null) {
                            snapshots.put(testIdentifier.getUniqueId(), StateSnapshot.capture());
                        }
                    }
                }

                @Override
                public void executionSkipped(org.junit.platform.launcher.TestIdentifier testIdentifier, String reason) {
                    if (snapshots != null) {
                        snapshots.remove(testIdentifier.getUniqueId());
                    }
                    staticSnapshots.remove(testIdentifier.getUniqueId());
                    if (testIdentifier.isTest()
                            || (testIdentifier.isContainer() && testIdentifier.getParentId().isPresent())) {
                        executedOrSkipped.incrementAndGet();
                        TestRunCounts.skipped();
                    }
                }

                @Override
                public void executionFinished(
                        org.junit.platform.launcher.TestIdentifier testIdentifier,
                        TestExecutionResult testExecutionResult) {
                    StateSnapshot before = (snapshots != null && testIdentifier.isTest())
                            ? snapshots.remove(testIdentifier.getUniqueId())
                            : null;
                    RewindStaticMutationTracker.Snapshot staticBefore = testIdentifier.isTest()
                            ? staticSnapshots.remove(testIdentifier.getUniqueId())
                            : null;
                    if (testIdentifier.isTest()) {
                        executedOrSkipped.incrementAndGet();
                        countFinished(testExecutionResult);
                    }
                    if (testExecutionResult.getStatus() == TestExecutionResult.Status.FAILED) {
                        Throwable err = testExecutionResult.getThrowable()
                                .orElseGet(() -> new AssertionError("Test failed: " + testIdentifier.getDisplayName()));
                        RewindScheduler sched = RewindScheduler.current();
                        if (sched != null && RewindScheduler.isAssertionThrowable(err)) {
                            sched.markAssertionEntry(resolveTestId(testIdentifier), err);
                        }
                        firstFailure.compareAndSet(null, err);
                    } else if (testIdentifier.isTest()
                            && testExecutionResult.getStatus() == TestExecutionResult.Status.SUCCESSFUL) {
                        RewindScheduler sched = RewindScheduler.current();
                        if (sched != null) {
                            sched.markAssertionEntry(resolveTestId(testIdentifier), null);
                        }
                    }
                    if (staticBefore != null && RewindScheduler.isCheckStaticMutationActive()) {
                        RewindScheduler sched = RewindScheduler.current();
                        if (sched != null) {
                            String testId = resolveTestId(testIdentifier);
                            List<String> mutations = RewindStaticMutationTracker.diff(
                                    staticBefore, RewindStaticMutationTracker.captureSnapshot(), testId);
                            if (!mutations.isEmpty()) {
                                sched.recordStaticMutation(testId, mutations);
                            }
                        }
                    }
                    if (before != null) {
                        String diff = before.diff(StateSnapshot.capture());
                        if (diff != null) {
                            RewindScheduler sched = RewindScheduler.current();
                            if (sched != null) {
                                sched.recordStateLeak(testIdentifier.getDisplayName(), diff);
                            }
                            if (testExecutionResult.getStatus() == TestExecutionResult.Status.SUCCESSFUL) {
                                firstFailure.compareAndSet(null, new AssertionError(
                                        "State leak detected after " + testIdentifier.getDisplayName() + ": " + diff));
                            }
                        }
                    }
                }
                });

                Throwable failure = firstFailure.get();
                if (failure != null) {
                    throw failure;
                }
                ok = true;
                return executedOrSkipped.get() > 0;
            } finally {
                if (targetStarted.get()) {
                    RewindScheduler sched = RewindScheduler.current();
                    if (sched != null) {
                        sched.markTargetEnd(sched.getTargetName(), ok);
                    }
                }
            }
        }

        private static String resolveTestId(org.junit.platform.launcher.TestIdentifier testIdentifier) {
            Optional<TestSource> source = testIdentifier.getSource();
            if (source.isPresent() && source.get() instanceof MethodSource) {
                MethodSource ms = (MethodSource) source.get();
                return ms.getClassName() + "#" + ms.getMethodName();
            }
            return testIdentifier.getDisplayName();
        }
    }

    private static String resolveTestId(TestDescriptor testDescriptor) {
        Optional<TestSource> source = testDescriptor.getSource();
        if (source.isPresent() && source.get() instanceof MethodSource) {
            MethodSource ms = (MethodSource) source.get();
            return ms.getClassName() + "#" + ms.getMethodName();
        }
        return testDescriptor.getDisplayName();
    }

    private static List<Method> findMethodsByNameAnyArity(Class<?> clazz, String name) {
        List<Method> matches = new ArrayList<>();
        Class<?> cur = clazz;
        while (cur != null && cur != Object.class) {
            Method[] declared = cur.getDeclaredMethods();
            Arrays.sort(declared, Comparator
                    .comparing(Method::getName)
                    .thenComparing(m -> Arrays.toString(m.getParameterTypes())));
            for (Method m : declared) {
                if (m.getName().equals(name)) {
                    matches.add(m);
                }
            }
            cur = cur.getSuperclass();
        }
        return matches;
    }

    private static boolean isNestedInnerClass(Class<?> clazz) {
        return clazz.getEnclosingClass() != null && !Modifier.isStatic(clazz.getModifiers());
    }

    private static List<Class<?>> enclosingClassesFor(Class<?> nestedClass) {
        List<Class<?>> enclosing = new ArrayList<>();
        Class<?> cur = nestedClass.getEnclosingClass();
        while (cur != null) {
            enclosing.add(0, cur);
            if (Modifier.isStatic(cur.getModifiers()) || cur.getEnclosingClass() == null) {
                break;
            }
            cur = cur.getEnclosingClass();
        }
        return enclosing;
    }
}
