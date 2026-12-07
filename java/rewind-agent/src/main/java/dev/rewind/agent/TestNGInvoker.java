package dev.rewind.agent;

import org.testng.IConfigurationListener;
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
import java.util.Collections;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;

/**
 * Executes TestNG targets (including @BeforeMethod/@AfterMethod, @BeforeClass/@AfterClass,
 * @Test, @Test(expectedExceptions=...), and single-method targeting) inside RewindRunner.
 */
final class TestNGInvoker {
    private TestNGInvoker() {}

    static boolean tryRun(Class<?> clazz, String methodName) throws Throwable {
        if (!hasTestNGTests(clazz)) {
            return false;
        }
        if (methodName != null && !hasNamedMethod(clazz, methodName)) {
            throw new NoSuchMethodException("Method " + methodName + " not found on " + clazz.getName());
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

        AtomicInteger executedOrSkipped = new AtomicInteger(0);
        AtomicReference<Throwable> firstFailure = new AtomicReference<>();

        ResultCaptureListener listener = new ResultCaptureListener(executedOrSkipped, firstFailure);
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

        ResultCaptureListener(AtomicInteger executedOrSkipped, AtomicReference<Throwable> firstFailure) {
            this.executedOrSkipped = executedOrSkipped;
            this.firstFailure = firstFailure;
        }

        @Override
        public void onTestSuccess(ITestResult result) {
            executedOrSkipped.incrementAndGet();
        }

        @Override
        public void onTestFailure(ITestResult result) {
            executedOrSkipped.incrementAndGet();
            recordFailure(result, "Test failed: " + result.getName());
        }

        @Override
        public void onTestSkipped(ITestResult result) {
            executedOrSkipped.incrementAndGet();
        }

        @Override
        public void onTestFailedButWithinSuccessPercentage(ITestResult result) {
            executedOrSkipped.incrementAndGet();
        }

        @Override
        public void onTestFailedWithTimeout(ITestResult result) {
            executedOrSkipped.incrementAndGet();
            recordFailure(result, "Test timed out: " + result.getName());
        }

        @Override
        public void onConfigurationFailure(ITestResult itr) {
            recordFailure(itr, "Configuration failed: " + itr.getName());
        }

        @Override
        public void onFinish(ITestContext context) {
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
