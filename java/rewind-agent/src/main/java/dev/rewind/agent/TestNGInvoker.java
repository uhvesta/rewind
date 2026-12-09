package dev.rewind.agent;

import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.SplitMix64;
import dev.rewind.rt.StateSnapshot;
import org.testng.IConfigurationListener;
import org.testng.IMethodInstance;
import org.testng.IMethodInterceptor;
import org.testng.ITestContext;
import org.testng.ITestListener;
import org.testng.ITestResult;
import org.testng.TestNG;
import org.testng.annotations.Test;
import org.testng.xml.XmlClass;
import org.testng.xml.XmlInclude;
import org.testng.xml.XmlSuite;
import org.testng.xml.XmlTest;

import java.lang.reflect.Method;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Comparator;
import java.util.IdentityHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;

/**
 * Executes TestNG targets (including @BeforeMethod/@AfterMethod, @BeforeClass/@AfterClass,
 * @Test, @Test(expectedExceptions=...), and single-method targeting) inside RewindRunner.
 */
final class TestNGInvoker {
    private TestNGInvoker() {}

    static boolean tryRun(Class<?> clazz, String methodName) throws Throwable {
        return tryRun(clazz, methodName, null, false);
    }

    static boolean tryRun(Class<?> clazz, String methodName, Long testOrderSeed, boolean checkStateLeak)
            throws Throwable {
        if (!hasTestNGTests(clazz)) {
            return false;
        }
        if (methodName != null && !hasNamedMethod(clazz, methodName)) {
            throw new NoSuchMethodException("Method " + methodName + " not found on " + clazz.getName());
        }
        if (testOrderSeed != null) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.recordTestOrderShuffle(testOrderSeed);
            }
        }

        XmlSuite suite = new XmlSuite();
        suite.setName("rewind-testng-suite");
        suite.setParallel(XmlSuite.ParallelMode.NONE);

        XmlTest test = new XmlTest(suite);
        test.setName("rewind-testng-test");

        XmlClass xmlClass = new XmlClass(clazz);
        if (methodName != null) {
            xmlClass.setIncludedMethods(Collections.singletonList(new XmlInclude(methodName)));
        }
        test.setXmlClasses(Collections.singletonList(xmlClass));

        TestNG testng = new TestNG();
        testng.setUseDefaultListeners(false);
        testng.setVerbose(0);
        testng.setXmlSuites(Collections.singletonList(suite));
        if (testOrderSeed != null) {
            final long seed = testOrderSeed;
            testng.addListener((IMethodInterceptor) (methods, context) -> {
                List<IMethodInstance> copy = new ArrayList<>(methods);
                copy.sort(Comparator.comparing(m ->
                        m.getMethod().getRealClass().getName() + "#" + m.getMethod().getMethodName()));
                if (copy.size() > 1) {
                    SplitMix64 rng = new SplitMix64(seed ^ 0x524557494E44544FL);
                    for (int i = copy.size() - 1; i > 0; i--) {
                        int j = rng.nextIntBound(i + 1);
                        Collections.swap(copy, i, j);
                    }
                }
                return copy;
            });
        }

        AtomicInteger executedOrSkipped = new AtomicInteger(0);
        AtomicReference<Throwable> firstFailure = new AtomicReference<>();

        ResultCaptureListener listener = new ResultCaptureListener(executedOrSkipped, firstFailure, checkStateLeak);
        testng.addListener(listener);
        testng.run();

        Throwable failure = firstFailure.get();
        if (failure != null) {
            throw failure;
        }
        return executedOrSkipped.get() > 0;
    }

    private static boolean hasTestNGTests(Class<?> clazz) {
        Class<?> cur = clazz;
        while (cur != null && cur != Object.class) {
            if (cur.isAnnotationPresent(Test.class)) {
                return true;
            }
            for (Method m : cur.getDeclaredMethods()) {
                if (m.isAnnotationPresent(Test.class)) {
                    return true;
                }
            }
            cur = cur.getSuperclass();
        }
        return false;
    }

    private static boolean hasNamedMethod(Class<?> clazz, String methodName) {
        Class<?> cur = clazz;
        while (cur != null && cur != Object.class) {
            for (Method m : cur.getDeclaredMethods()) {
                if (m.getName().equals(methodName)) {
                    return true;
                }
            }
            cur = cur.getSuperclass();
        }
        return false;
    }

    private static final class ResultCaptureListener implements ITestListener, IConfigurationListener {
        private final AtomicInteger executedOrSkipped;
        private final AtomicReference<Throwable> firstFailure;
        private final Map<ITestResult, StateSnapshot> snapshots;

        ResultCaptureListener(
                AtomicInteger executedOrSkipped,
                AtomicReference<Throwable> firstFailure,
                boolean checkStateLeak) {
            this.executedOrSkipped = executedOrSkipped;
            this.firstFailure = firstFailure;
            this.snapshots = checkStateLeak ? Collections.synchronizedMap(new IdentityHashMap<>()) : null;
        }

        @Override
        public void onTestStart(ITestResult result) {
            if (snapshots != null) {
                snapshots.put(result, StateSnapshot.capture());
            }
        }

        @Override
        public void onTestSuccess(ITestResult result) {
            executedOrSkipped.incrementAndGet();
            checkLeak(result, false);
        }

        @Override
        public void onTestFailure(ITestResult result) {
            executedOrSkipped.incrementAndGet();
            recordFailure(result, "Test failed: " + result.getName());
            checkLeak(result, true);
        }

        @Override
        public void onTestSkipped(ITestResult result) {
            if (snapshots != null) {
                snapshots.remove(result);
            }
            executedOrSkipped.incrementAndGet();
        }

        @Override
        public void onTestFailedButWithinSuccessPercentage(ITestResult result) {
            executedOrSkipped.incrementAndGet();
            checkLeak(result, false);
        }

        @Override
        public void onTestFailedWithTimeout(ITestResult result) {
            executedOrSkipped.incrementAndGet();
            recordFailure(result, "Test timed out: " + result.getName());
            checkLeak(result, true);
        }

        @Override
        public void onConfigurationFailure(ITestResult itr) {
            recordFailure(itr, "Configuration failed: " + itr.getName());
        }

        @Override
        public void onFinish(ITestContext context) {
        }

        private void checkLeak(ITestResult result, boolean alreadyFailed) {
            if (snapshots == null) {
                return;
            }
            StateSnapshot before = snapshots.remove(result);
            if (before == null) {
                return;
            }
            String diff = before.diff(StateSnapshot.capture());
            if (diff != null) {
                String testId = result.getTestClass().getName() + "#" + result.getName();
                RewindScheduler sched = RewindScheduler.current();
                if (sched != null) {
                    sched.recordStateLeak(testId, diff);
                }
                if (!alreadyFailed) {
                    firstFailure.compareAndSet(null, new AssertionError(
                            "State leak detected after " + testId + ": " + diff));
                }
            }
        }

        private void recordFailure(ITestResult result, String fallbackMessage) {
            Throwable err = result.getThrowable();
            if (err == null) {
                err = new AssertionError(fallbackMessage);
            }
            firstFailure.compareAndSet(null, err);
        }
    }
}
