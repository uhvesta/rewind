package dev.rewind.agent;

import org.junit.platform.engine.ConfigurationParameters;
import org.junit.platform.engine.DiscoveryFilter;
import org.junit.platform.engine.DiscoverySelector;
import org.junit.platform.engine.EngineDiscoveryRequest;
import org.junit.platform.engine.EngineExecutionListener;
import org.junit.platform.engine.ExecutionRequest;
import org.junit.platform.engine.TestDescriptor;
import org.junit.platform.engine.TestEngine;
import org.junit.platform.engine.TestExecutionResult;
import org.junit.platform.engine.UniqueId;
import org.junit.platform.engine.discovery.DiscoverySelectors;

import java.lang.reflect.Method;
import java.lang.reflect.Modifier;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.Comparator;
import java.util.List;
import java.util.Optional;
import java.util.ServiceLoader;
import java.util.Set;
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

    static boolean tryRun(Class<?> clazz, String methodName) throws Throwable {
        List<DiscoverySelector> selectors = buildSelectors(clazz, methodName);
        if (isLauncherAvailable()) {
            return LauncherBridge.run(selectors);
        }
        return tryRunWithServiceLoader(selectors);
    }

    static boolean tryRunWithServiceLoader(Class<?> clazz, String methodName) throws Throwable {
        return tryRunWithServiceLoader(buildSelectors(clazz, methodName));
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
            List<Class<?>> enclosing = nestedInner ? enclosingClassesFor(clazz) : List.of();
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
    private static boolean tryRunWithServiceLoader(List<DiscoverySelector> selectors) throws Throwable {
        ConfigurationParameters configParams = new ConfigurationParameters() {
            @Override
            public Optional<String> get(String key) {
                return Optional.empty();
            }

            @Override
            public Optional<Boolean> getBoolean(String key) {
                return Optional.empty();
            }

            @Override
            public int size() {
                return 0;
            }

            @Override
            public Set<String> keySet() {
                return Collections.emptySet();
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

        EngineExecutionListener listener = new EngineExecutionListener() {
            @Override
            public void executionSkipped(TestDescriptor testDescriptor, String reason) {
                if (testDescriptor.isTest()
                        || (testDescriptor.isContainer() && testDescriptor.getParent().isPresent())) {
                    executedOrSkipped.incrementAndGet();
                }
            }

            @Override
            public void executionFinished(TestDescriptor testDescriptor, TestExecutionResult testExecutionResult) {
                if (testDescriptor.isTest()) {
                    executedOrSkipped.incrementAndGet();
                }
                if (testExecutionResult.getStatus() == TestExecutionResult.Status.FAILED) {
                    Throwable err = testExecutionResult.getThrowable()
                            .orElseGet(() -> new AssertionError("Test failed: " + testDescriptor.getDisplayName()));
                    firstFailure.compareAndSet(null, err);
                }
            }
        };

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
        return executedOrSkipped.get() > 0;
    }

    private static final class LauncherBridge {
        private LauncherBridge() {}

        static boolean run(List<DiscoverySelector> selectors) throws Throwable {
            org.junit.platform.launcher.LauncherDiscoveryRequest request =
                    org.junit.platform.launcher.core.LauncherDiscoveryRequestBuilder.request()
                            .selectors(selectors)
                            .configurationParameter("junit.jupiter.execution.parallel.enabled", "false")
                            .build();

            org.junit.platform.launcher.Launcher launcher =
                    org.junit.platform.launcher.core.LauncherFactory.create();
            org.junit.platform.launcher.TestPlan plan = launcher.discover(request);
            if (!plan.containsTests()) {
                return false;
            }

            AtomicInteger executedOrSkipped = new AtomicInteger(0);
            AtomicReference<Throwable> firstFailure = new AtomicReference<>();

            launcher.execute(plan, new org.junit.platform.launcher.TestExecutionListener() {
                @Override
                public void executionSkipped(org.junit.platform.launcher.TestIdentifier testIdentifier, String reason) {
                    if (testIdentifier.isTest()
                            || (testIdentifier.isContainer() && testIdentifier.getParentId().isPresent())) {
                        executedOrSkipped.incrementAndGet();
                    }
                }

                @Override
                public void executionFinished(
                        org.junit.platform.launcher.TestIdentifier testIdentifier,
                        TestExecutionResult testExecutionResult) {
                    if (testIdentifier.isTest()) {
                        executedOrSkipped.incrementAndGet();
                    }
                    if (testExecutionResult.getStatus() == TestExecutionResult.Status.FAILED) {
                        Throwable err = testExecutionResult.getThrowable()
                                .orElseGet(() -> new AssertionError("Test failed: " + testIdentifier.getDisplayName()));
                        firstFailure.compareAndSet(null, err);
                    }
                }
            });

            Throwable failure = firstFailure.get();
            if (failure != null) {
                throw failure;
            }
            return executedOrSkipped.get() > 0;
        }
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
