package dev.rewind.agent;

import org.junit.platform.engine.DiscoverySelector;
import org.junit.platform.engine.TestExecutionResult;
import org.junit.platform.engine.discovery.DiscoverySelectors;
import org.junit.platform.launcher.Launcher;
import org.junit.platform.launcher.LauncherDiscoveryRequest;
import org.junit.platform.launcher.TestExecutionListener;
import org.junit.platform.launcher.TestIdentifier;
import org.junit.platform.launcher.TestPlan;
import org.junit.platform.launcher.core.LauncherDiscoveryRequestBuilder;
import org.junit.platform.launcher.core.LauncherFactory;

import java.lang.reflect.Method;
import java.lang.reflect.Modifier;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;

/**
 * Executes JUnit Platform targets (including @TestTemplate, @ParameterizedTest,
 * @RepeatedTest, @Nested, @BeforeAll/@AfterAll, and JUnit extensions) inside RewindRunner
 * when junit-platform-launcher is available on the test classpath.
 */
final class JUnitPlatformInvoker {
    private JUnitPlatformInvoker() {}

    static boolean tryRun(Class<?> clazz, String methodName) throws Throwable {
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

        LauncherDiscoveryRequest request = LauncherDiscoveryRequestBuilder.request()
                .selectors(selectors)
                .build();

        Launcher launcher = LauncherFactory.create();
        TestPlan plan = launcher.discover(request);
        if (!plan.containsTests()) {
            return false;
        }

        AtomicInteger executedOrSkipped = new AtomicInteger(0);
        AtomicReference<Throwable> firstFailure = new AtomicReference<>();

        launcher.execute(plan, new TestExecutionListener() {
            @Override
            public void executionSkipped(TestIdentifier testIdentifier, String reason) {
                if (testIdentifier.isTest()
                        || (testIdentifier.isContainer() && testIdentifier.getParentId().isPresent())) {
                    executedOrSkipped.incrementAndGet();
                }
            }

            @Override
            public void executionFinished(TestIdentifier testIdentifier, TestExecutionResult testExecutionResult) {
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

    private static List<Method> findMethodsByNameAnyArity(Class<?> clazz, String name) {
        List<Method> matches = new ArrayList<>();
        Class<?> cur = clazz;
        while (cur != null && cur != Object.class) {
            for (Method m : cur.getDeclaredMethods()) {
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
