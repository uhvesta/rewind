package dev.rewind.agent;

import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindStaticMutationTracker;
import dev.rewind.rt.StateSnapshot;
import dev.rewind.testng.RewindTestNGListener;
import org.testng.IConfigurationListener;
import org.testng.IInvokedMethod;
import org.testng.IInvokedMethodListener;
import org.testng.IMethodInterceptor;
import org.testng.ITestContext;
import org.testng.ITestListener;
import org.testng.ITestNGMethod;
import org.testng.ITestResult;
import org.testng.TestNG;
import org.testng.annotations.Factory;
import org.testng.annotations.Test;
import org.testng.xml.XmlClass;
import org.testng.xml.XmlInclude;
import org.testng.xml.XmlSuite;
import org.testng.xml.XmlTest;

import java.io.FileNotFoundException;
import java.lang.reflect.Constructor;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.Collection;
import java.util.Collections;
import java.util.List;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;

/**
 * Executes TestNG targets (including @BeforeMethod/@AfterMethod, @BeforeClass/@AfterClass,
 * @Factory, @DataProvider, @Test, @Test(expectedExceptions=...), XML suites, group filters,
 * and single-method targeting) inside RewindRunner.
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

        XmlSuite suite = new XmlSuite();
        suite.setName("rewind-testng-suite");
        setParallelNone(suite);
        suite.setThreadCount(1);
        suite.setDataProviderThreadCount(1);

        XmlTest test = new XmlTest(suite);
        test.setName("rewind-testng-test");
        setParallelNone(test);
        test.setThreadCount(1);

        XmlClass xmlClass = new XmlClass(clazz);
        if (methodName != null) {
            xmlClass.setIncludedMethods(Collections.singletonList(new XmlInclude(methodName)));
        }
        test.setXmlClasses(Collections.singletonList(xmlClass));

        TestNG testng = new TestNG();
        testng.setXmlSuites(Collections.singletonList(suite));
        return runTestNG(testng, testOrderSeed, checkStateLeak);
    }

    static boolean tryRunSuiteXml(String xmlPath, Long testOrderSeed, boolean checkStateLeak) throws Throwable {
        if (isBlank(xmlPath)) {
            throw new IllegalArgumentException("TestNG XML suite path must not be blank");
        }
        Path path = Paths.get(xmlPath);
        if (!Files.isRegularFile(path)) {
            throw new FileNotFoundException("TestNG XML suite file not found: " + xmlPath);
        }

        List<XmlSuite> suites = parseXmlSuites(path.toString());
        if (suites == null || suites.isEmpty()) {
            return false;
        }
        for (XmlSuite suite : suites) {
            forceSequentialSuite(suite);
        }

        TestNG testng = new TestNG();
        testng.setXmlSuites(suites);
        return runTestNG(testng, testOrderSeed, checkStateLeak);
    }

    private static boolean runTestNG(TestNG testng, Long testOrderSeed, boolean checkStateLeak) throws Throwable {
        testng.setUseDefaultListeners(false);
        testng.setVerbose(0);
        setParallelNone(testng);
        testng.setThreadCount(1);
        testng.setDataProviderThreadCount(1);

        String includedGroups = normalizeGroupList(System.getProperty("rewind.testngGroups"));
        if (!includedGroups.isEmpty()) {
            testng.setGroups(includedGroups);
        }
        String excludedGroups = normalizeGroupList(System.getProperty("rewind.testngExcludedGroups"));
        if (!excludedGroups.isEmpty()) {
            testng.setExcludedGroups(excludedGroups);
        }

        if (testOrderSeed != null) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.recordTestOrderShuffle(testOrderSeed);
            }
            final long seed = testOrderSeed;
            addTestNGListener(testng, (IMethodInterceptor) (methods, context) ->
                    RewindTestNGListener.shuffleMethods(methods, seed));
        }

        AtomicInteger executedOrSkipped = new AtomicInteger(0);
        AtomicReference<Throwable> firstFailure = new AtomicReference<>();
        AtomicBoolean targetStarted = new AtomicBoolean(false);

        ResultCaptureListener listener = new ResultCaptureListener(
                executedOrSkipped, firstFailure, checkStateLeak, targetStarted);
        addTestNGListener(testng, listener);
        boolean ok = false;
        try {
            testng.run();

            Throwable failure = firstFailure.get();
            if (failure != null) {
                throw failure;
            }
            if (hasTestNGFailure(testng)) {
                int status = getTestNGStatus(testng);
                throw new AssertionError("TestNG reported failure (status=" + status + ")");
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

    private static void setParallelNone(Object target) {
        if (target == null) {
            return;
        }
        Class<?> cls = target.getClass();
        try {
            Class<?> modeEnum = Class.forName("org.testng.xml.XmlSuite$ParallelMode", false, cls.getClassLoader());
            Object noneVal = null;
            Object[] constants = modeEnum.getEnumConstants();
            if (constants != null) {
                for (Object c : constants) {
                    if (c instanceof Enum<?> && "NONE".equals(((Enum<?>) c).name())) {
                        noneVal = c;
                        break;
                    }
                }
            }
            if (noneVal != null) {
                Method m = cls.getMethod("setParallel", modeEnum);
                m.invoke(target, noneVal);
                return;
            }
        } catch (Throwable ignored) {
        }
        try {
            Method m = cls.getMethod("setParallel", String.class);
            m.invoke(target, "none");
        } catch (Throwable ignored) {
        }
    }

    @SuppressWarnings("unchecked")
    private static List<XmlSuite> parseXmlSuites(String path) throws Throwable {
        ClassLoader cl = XmlSuite.class.getClassLoader();
        if (cl == null) {
            cl = TestNGInvoker.class.getClassLoader();
        }
        String[] parserClasses = {
                "org.testng.xml.internal.Parser",
                "org.testng.xml.Parser"
        };
        Throwable lastError = null;
        for (String clsName : parserClasses) {
            try {
                Class<?> parserCls = Class.forName(clsName, true, cl);
                Object parser = parserCls.getConstructor(String.class).newInstance(path);
                try {
                    Method parseToList = parserCls.getMethod("parseToList");
                    Object res = parseToList.invoke(parser);
                    if (res instanceof List<?>) {
                        return (List<XmlSuite>) res;
                    }
                } catch (NoSuchMethodException ignored) {
                    Method parse = parserCls.getMethod("parse");
                    Object res = parse.invoke(parser);
                    if (res instanceof List<?>) {
                        return (List<XmlSuite>) res;
                    }
                    if (res instanceof Collection<?>) {
                        return new ArrayList<>((Collection<XmlSuite>) res);
                    }
                }
            } catch (ClassNotFoundException | NoClassDefFoundError e) {
                lastError = e;
            } catch (InvocationTargetException ite) {
                throw ite.getCause() != null ? ite.getCause() : ite;
            }
        }
        if (lastError != null) {
            throw lastError;
        }
        return Collections.emptyList();
    }

    private static void addTestNGListener(TestNG testng, Object listener) throws Throwable {
        Class<?> testngCls = testng.getClass();
        try {
            Class<?> listenerIf = Class.forName("org.testng.ITestNGListener", false, testngCls.getClassLoader());
            if (listenerIf.isInstance(listener)) {
                Method m = testngCls.getMethod("addListener", listenerIf);
                m.invoke(testng, listener);
                return;
            }
        } catch (ClassNotFoundException | NoSuchMethodException ignored) {
        } catch (InvocationTargetException ite) {
            throw ite.getCause() != null ? ite.getCause() : ite;
        }
        try {
            Method m = testngCls.getMethod("addListener", Object.class);
            m.invoke(testng, listener);
        } catch (InvocationTargetException ite) {
            throw ite.getCause() != null ? ite.getCause() : ite;
        }
    }

    private static boolean hasTestNGFailure(TestNG testng) {
        try {
            Method hasFailure = testng.getClass().getMethod("hasFailure");
            Object res = hasFailure.invoke(testng);
            if (res instanceof Boolean) {
                return (Boolean) res;
            }
        } catch (NoSuchMethodException ignored) {
            return (getTestNGStatus(testng) & 1) != 0;
        } catch (Throwable ignored) {
        }
        return false;
    }

    private static int getTestNGStatus(TestNG testng) {
        try {
            Method getStatus = testng.getClass().getMethod("getStatus");
            Object res = getStatus.invoke(testng);
            if (res instanceof Integer) {
                return (Integer) res;
            }
        } catch (Throwable ignored) {
        }
        return 1;
    }

    private static void forceSequentialSuite(XmlSuite suite) {
        if (suite == null) {
            return;
        }
        setParallelNone(suite);
        suite.setThreadCount(1);
        suite.setDataProviderThreadCount(1);
        for (XmlTest xmlTest : suite.getTests()) {
            setParallelNone(xmlTest);
            xmlTest.setThreadCount(1);
        }
        for (XmlSuite child : suite.getChildSuites()) {
            forceSequentialSuite(child);
        }
    }

    private static String normalizeGroupList(String raw) {
        if (isBlank(raw)) {
            return "";
        }
        List<String> parts = new ArrayList<>();
        for (String part : raw.split(",")) {
            String trimmed = part.trim();
            if (!trimmed.isEmpty()) {
                parts.add(trimmed);
            }
        }
        return String.join(",", parts);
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

    private static boolean hasTestNGTests(Class<?> clazz) {
        Class<?> cur = clazz;
        while (cur != null && cur != Object.class) {
            if (cur.isAnnotationPresent(Test.class)) {
                return true;
            }
            for (Constructor<?> ctor : cur.getDeclaredConstructors()) {
                if (ctor.isAnnotationPresent(Factory.class)) {
                    return true;
                }
            }
            for (Method m : cur.getDeclaredMethods()) {
                if (m.isAnnotationPresent(Test.class) || m.isAnnotationPresent(Factory.class)) {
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

    private static final class PendingLeak {
        final StateSnapshot baseline;
        final RewindStaticMutationTracker.Snapshot staticBaseline;
        String testId;
        int expectedAfterMethods;
        boolean testInvoked;
        boolean hadFailure;

        PendingLeak(StateSnapshot baseline, RewindStaticMutationTracker.Snapshot staticBaseline) {
            this.baseline = baseline;
            this.staticBaseline = staticBaseline;
        }
    }

    private static final class ResultCaptureListener
            implements ITestListener, IConfigurationListener, IInvokedMethodListener {
        private final AtomicInteger executedOrSkipped;
        private final AtomicReference<Throwable> firstFailure;
        private final boolean checkStateLeak;
        private final AtomicBoolean targetStarted;
        private final ThreadLocal<PendingLeak> pendingLeak = new ThreadLocal<>();

        ResultCaptureListener(
                AtomicInteger executedOrSkipped,
                AtomicReference<Throwable> firstFailure,
                boolean checkStateLeak,
                AtomicBoolean targetStarted) {
            this.executedOrSkipped = executedOrSkipped;
            this.firstFailure = firstFailure;
            this.checkStateLeak = checkStateLeak;
            this.targetStarted = targetStarted;
        }

        private static RewindStaticMutationTracker.Snapshot captureStaticBaseline(boolean trackStatic) {
            if (!trackStatic) {
                return null;
            }
            RewindStaticMutationTracker.Snapshot snap = RewindStaticMutationTracker.captureSnapshot();
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null && sched.getSessionStaticSnapshot() == null) {
                sched.setSessionStaticSnapshot(snap);
            }
            return snap;
        }

        @Override
        public void beforeInvocation(IInvokedMethod method, ITestResult testResult) {
            if (method == null || testResult == null) {
                return;
            }
            ITestNGMethod tm = method.getTestMethod();
            if (method.isTestMethod()
                    || (tm != null && (tm.isBeforeClassConfiguration() || tm.isBeforeMethodConfiguration()))) {
                RewindScheduler sched = RewindScheduler.current();
                if (sched != null && targetStarted.compareAndSet(false, true)) {
                    String className = (testResult.getTestClass() != null && testResult.getTestClass().getName() != null)
                            ? testResult.getTestClass().getName()
                            : (tm != null && tm.getRealClass() != null ? tm.getRealClass().getName() : "");
                    String methodName = tm != null ? tm.getMethodName() : "";
                    String testId = (!className.isEmpty() && !methodName.isEmpty())
                            ? (className + "#" + methodName)
                            : className;
                    String targetName = sched.getTargetName();
                    sched.markTargetStart(targetName != null ? targetName : testId, "testng");
                }
            }
            boolean trackStatic = RewindScheduler.isCheckStaticMutationActive();
            boolean trackAny = checkStateLeak || trackStatic;
            if (tm != null && tm.isBeforeMethodConfiguration()) {
                if (!trackAny) {
                    return;
                }
                PendingLeak existing = pendingLeak.get();
                if (existing != null) {
                    if (existing.testInvoked) {
                        finalizeLeak(existing, null);
                    }
                    pendingLeak.remove();
                }
                pendingLeak.set(new PendingLeak(
                        checkStateLeak ? StateSnapshot.capture() : null,
                        captureStaticBaseline(trackStatic)));
                return;
            }
            if (method.isTestMethod()) {
                String className = (testResult.getTestClass() != null && testResult.getTestClass().getName() != null)
                        ? testResult.getTestClass().getName()
                        : tm.getRealClass().getName();
                String testId = className + "#" + tm.getMethodName();
                RewindScheduler sched = RewindScheduler.current();
                if (sched != null) {
                    sched.setCurrentTestId(testId);
                }
                if (!trackAny) {
                    return;
                }
                PendingLeak current = pendingLeak.get();
                if (current != null && (current.testInvoked || current.hadFailure)) {
                    if (current.testInvoked) {
                        finalizeLeak(current, null);
                    }
                    pendingLeak.remove();
                    current = null;
                }
                if (current == null) {
                    current = new PendingLeak(
                            checkStateLeak ? StateSnapshot.capture() : null,
                            captureStaticBaseline(trackStatic));
                    pendingLeak.set(current);
                }
                current.testId = testId;
                current.expectedAfterMethods = RewindTestNGListener.countApplicableAfterMethods(
                        testResult.getTestClass(), tm);
                current.testInvoked = true;
            }
        }

        @Override
        public void afterInvocation(IInvokedMethod method, ITestResult testResult) {
            if (method == null || testResult == null) {
                return;
            }
            PendingLeak current = pendingLeak.get();
            if (current == null) {
                return;
            }
            ITestNGMethod tm = method.getTestMethod();
            boolean failed = testResult.getStatus() == ITestResult.FAILURE || testResult.getThrowable() != null;
            if (failed) {
                current.hadFailure = true;
            }

            if (tm.isBeforeMethodConfiguration()) {
                return;
            }
            if (method.isTestMethod()) {
                if (current.expectedAfterMethods == 0) {
                    finalizeLeak(current, testResult);
                    pendingLeak.remove();
                }
                return;
            }
            if (tm.isAfterMethodConfiguration()) {
                current.expectedAfterMethods--;
                if (current.expectedAfterMethods <= 0) {
                    finalizeLeak(current, testResult);
                    pendingLeak.remove();
                }
            }
        }

        @Override
        public void onTestStart(ITestResult result) {
            // Required explicitly for TestNG 6.x where ITestListener methods are not default.
        }

        @Override
        public void onTestSuccess(ITestResult result) {
            executedOrSkipped.incrementAndGet();
            TestRunCounts.executed();
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.markAssertionEntry(resolveTestId(result), null);
            }
        }

        @Override
        public void onTestFailure(ITestResult result) {
            executedOrSkipped.incrementAndGet();
            TestRunCounts.executed();
            PendingLeak current = pendingLeak.get();
            if (current != null) {
                current.hadFailure = true;
            }
            recordFailure(result, "Test failed: " + result.getName());
        }

        @Override
        public void onTestSkipped(ITestResult result) {
            executedOrSkipped.incrementAndGet();
            TestRunCounts.skipped();
        }

        @Override
        public void onTestFailedButWithinSuccessPercentage(ITestResult result) {
            executedOrSkipped.incrementAndGet();
            TestRunCounts.executed();
        }

        @Override
        public void onTestFailedWithTimeout(ITestResult result) {
            executedOrSkipped.incrementAndGet();
            TestRunCounts.executed();
            PendingLeak current = pendingLeak.get();
            if (current != null) {
                current.hadFailure = true;
            }
            recordFailure(result, "Test timed out: " + result.getName());
        }

        @Override
        public void onConfigurationSuccess(ITestResult itr) {
            // Required explicitly for TestNG 6.x where IConfigurationListener methods are not default.
        }

        @Override
        public void onConfigurationFailure(ITestResult itr) {
            PendingLeak current = pendingLeak.get();
            if (current != null) {
                current.hadFailure = true;
            }
            recordFailure(itr, "Configuration failed: " + itr.getName());
        }

        @Override
        public void onConfigurationSkip(ITestResult itr) {
            // Required explicitly for TestNG 6.x where IConfigurationListener methods are not default.
        }

        @Override
        public void onStart(ITestContext context) {
            // Required explicitly for TestNG 6.x where ITestListener methods are not default.
        }

        @Override
        public void onFinish(ITestContext context) {
            PendingLeak current = pendingLeak.get();
            if (current != null) {
                if (current.testInvoked) {
                    finalizeLeak(current, null);
                }
                pendingLeak.remove();
            }
        }

        private void finalizeLeak(PendingLeak state, ITestResult resultToMark) {
            if (state == null) {
                return;
            }
            String testId = state.testId != null ? state.testId : "unknown";
            RewindScheduler sched = RewindScheduler.current();
            if (state.staticBaseline != null && RewindScheduler.isCheckStaticMutationActive() && sched != null) {
                List<String> mutations = RewindStaticMutationTracker.diff(
                        state.staticBaseline, RewindStaticMutationTracker.captureSnapshot(), testId);
                if (!mutations.isEmpty()) {
                    sched.recordStaticMutation(testId, mutations);
                }
            }
            if (!checkStateLeak || state.baseline == null) {
                return;
            }
            String diff = state.baseline.diff(StateSnapshot.capture());
            if (diff == null) {
                return;
            }
            if (sched != null) {
                sched.recordStateLeak(testId, diff);
            }
            if (!state.hadFailure) {
                AssertionError err = new AssertionError("State leak detected after " + testId + ": " + diff);
                firstFailure.compareAndSet(null, err);
                if (resultToMark != null) {
                    resultToMark.setStatus(ITestResult.FAILURE);
                    resultToMark.setThrowable(err);
                }
            }
        }

        private static String resolveTestId(ITestResult result) {
            if (result == null) {
                return "";
            }
            String cls = result.getTestClass() != null ? result.getTestClass().getName() : null;
            String name = result.getName();
            if (cls != null && !cls.isEmpty() && name != null && !name.isEmpty()) {
                return cls + "#" + name;
            }
            return name != null ? name : "";
        }

        private void recordFailure(ITestResult result, String fallbackMessage) {
            Throwable err = result.getThrowable();
            if (err == null) {
                err = new AssertionError(fallbackMessage);
            }
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null && RewindScheduler.isAssertionThrowable(err)) {
                sched.markAssertionEntry(resolveTestId(result), err);
            }
            firstFailure.compareAndSet(null, err);
        }
    }
}
