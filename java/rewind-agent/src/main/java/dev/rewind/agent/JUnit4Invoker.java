package dev.rewind.agent;

import org.junit.Ignore;
import org.junit.Test;
import org.junit.rules.TestRule;
import org.junit.rules.Timeout;
import org.junit.runner.Description;
import org.junit.runner.JUnitCore;
import org.junit.runner.Request;
import org.junit.runner.Result;
import org.junit.runner.RunWith;
import org.junit.runner.Runner;
import org.junit.runner.manipulation.Filter;
import org.junit.runner.manipulation.NoTestsRemainException;
import org.junit.runners.BlockJUnit4ClassRunner;
import org.junit.runners.JUnit4;
import org.junit.runners.model.FrameworkMethod;
import org.junit.runners.model.InitializationError;
import org.junit.runners.model.Statement;

import java.lang.reflect.Method;
import java.util.List;

/**
 * Executes JUnit 4 targets (including @Before/@After, @BeforeClass/@AfterClass,
 * @Rule/@ClassRule, @Test(expected=...), and @RunWith) inside RewindRunner.
 * Strips JUnit's Timeout wrapper so test bodies execute on the Rewind-managed T0 thread.
 */
final class JUnit4Invoker {
    private JUnit4Invoker() {}

    static boolean tryRun(Class<?> clazz, String methodName) throws Throwable {
        if (clazz.isAnnotationPresent(Ignore.class)) {
            return true;
        }
        RunWith runWith = clazz.getAnnotation(RunWith.class);
        if (runWith != null) {
            Class<? extends Runner> runnerCls = runWith.value();
            if (runnerCls != BlockJUnit4ClassRunner.class && runnerCls != JUnit4.class) {
                Request request = (methodName == null)
                        ? Request.aClass(clazz)
                        : Request.method(clazz, methodName);
                return executeRequest(request);
            }
        }

        if (!hasJUnit4Tests(clazz)) {
            return false;
        }

        RewindJUnit4Runner runner;
        try {
            runner = new RewindJUnit4Runner(clazz);
        } catch (InitializationError e) {
            throw e;
        }

        if (methodName != null) {
            try {
                runner.filter(new Filter() {
                    @Override
                    public boolean shouldRun(Description description) {
                        if (description.isTest()) {
                            return methodName.equals(description.getMethodName());
                        }
                        for (Description child : description.getChildren()) {
                            if (shouldRun(child)) {
                                return true;
                            }
                        }
                        return false;
                    }

                    @Override
                    public String describe() {
                        return "method " + methodName;
                    }
                });
            } catch (NoTestsRemainException e) {
                return false;
            }
        }

        return executeRequest(Request.runner(runner));
    }

    private static boolean executeRequest(Request request) throws Throwable {
        JUnitCore core = new JUnitCore();
        Result result = core.run(request);
        if (result.getFailureCount() > 0) {
            throw result.getFailures().get(0).getException();
        }
        return result.getRunCount() > 0 || result.getIgnoreCount() > 0;
    }

    private static boolean hasJUnit4Tests(Class<?> clazz) {
        Class<?> cur = clazz;
        while (cur != null && cur != Object.class) {
            for (Method m : cur.getDeclaredMethods()) {
                if (m.isAnnotationPresent(Test.class)) {
                    return true;
                }
            }
            cur = cur.getSuperclass();
        }
        return false;
    }

    private static final class RewindJUnit4Runner extends BlockJUnit4ClassRunner {
        RewindJUnit4Runner(Class<?> klass) throws InitializationError {
            super(klass);
        }

        @Override
        @SuppressWarnings("deprecation")
        protected Statement withPotentialTimeout(FrameworkMethod method, Object test, Statement next) {
            // RewindScheduler enforces virtual timeout on the managed T0 thread;
            // JUnit's FailOnTimeout would offload execution to an unmanaged thread.
            return next;
        }

        @Override
        protected List<TestRule> getTestRules(Object target) {
            List<TestRule> rules = super.getTestRules(target);
            rules.removeIf(rule -> rule instanceof Timeout);
            return rules;
        }

        @Override
        protected List<TestRule> classRules() {
            List<TestRule> rules = super.classRules();
            rules.removeIf(rule -> rule instanceof Timeout);
            return rules;
        }
    }
}
