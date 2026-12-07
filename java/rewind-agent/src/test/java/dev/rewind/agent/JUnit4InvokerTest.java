package dev.rewind.agent;

import org.junit.After;
import org.junit.Before;
import org.junit.Rule;
import org.junit.Test;
import org.junit.rules.TestRule;
import org.junit.rules.Timeout;
import org.junit.runner.Description;
import org.junit.runners.model.Statement;

import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.TimeUnit;

import static org.junit.jupiter.api.Assertions.*;

class JUnit4InvokerTest {

    public static class SampleJUnit4Target {
        static final List<String> EVENTS = new ArrayList<>();
        static Thread executionThread;

        @Rule
        public Timeout timeout = new Timeout(5, TimeUnit.SECONDS);

        @Rule
        public TestRule recorderRule = new TestRule() {
            @Override
            public Statement apply(Statement base, Description description) {
                return new Statement() {
                    @Override
                    public void evaluate() throws Throwable {
                        EVENTS.add("rule-before:" + description.getMethodName());
                        try {
                            base.evaluate();
                        } finally {
                            EVENTS.add("rule-after:" + description.getMethodName());
                        }
                    }
                };
            }
        };

        @Before
        public void setUp() {
            EVENTS.add("before");
        }

        @After
        public void tearDown() {
            EVENTS.add("after");
        }

        @Test
        public void runsOnCallerThreadWithLifecycle() {
            executionThread = Thread.currentThread();
            EVENTS.add("test");
        }

        @Test(expected = IllegalStateException.class)
        public void expectedExceptionPasses() {
            throw new IllegalStateException("expected");
        }
    }

    @org.junit.jupiter.api.Test
    void runsJUnit4MethodWithRulesAndStrippedTimeout() throws Throwable {
        SampleJUnit4Target.EVENTS.clear();
        SampleJUnit4Target.executionThread = null;

        assertTrue(JUnit4Invoker.tryRun(SampleJUnit4Target.class, "runsOnCallerThreadWithLifecycle"));
        assertSame(Thread.currentThread(), SampleJUnit4Target.executionThread);
        assertEquals(
                List.of(
                        "rule-before:runsOnCallerThreadWithLifecycle",
                        "before",
                        "test",
                        "after",
                        "rule-after:runsOnCallerThreadWithLifecycle"
                ),
                SampleJUnit4Target.EVENTS
        );
    }

    @org.junit.jupiter.api.Test
    void runsJUnit4ClassAndHonorsExpectedException() throws Throwable {
        SampleJUnit4Target.EVENTS.clear();
        assertTrue(JUnit4Invoker.tryRun(SampleJUnit4Target.class, null));
        assertTrue(SampleJUnit4Target.EVENTS.contains("test"));
        assertTrue(JUnit4Invoker.tryRun(SampleJUnit4Target.class, "expectedExceptionPasses"));
    }
}
