package dev.rewind.agent;

import org.testng.annotations.AfterMethod;
import org.testng.annotations.BeforeMethod;
import org.testng.annotations.Test;

import java.util.ArrayList;
import java.util.List;

import static org.junit.jupiter.api.Assertions.*;

class TestNGInvokerTest {

    public static class SampleTestNGTarget {
        static final List<String> EVENTS = new ArrayList<>();
        static Thread executionThread;

        @BeforeMethod
        public void setUp() {
            EVENTS.add("before");
        }

        @AfterMethod
        public void tearDown() {
            EVENTS.add("after");
        }

        @Test
        public void singleMethodTarget() {
            executionThread = Thread.currentThread();
            EVENTS.add("single");
        }

        @Test
        public void secondaryTest() {
            EVENTS.add("secondary");
        }

        @Test(expectedExceptions = IllegalStateException.class)
        public void expectedExceptionPasses() {
            EVENTS.add("expected");
            throw new IllegalStateException("expected");
        }
    }

    @Test
    public static class ClassAnnotatedTestNGTarget {
        static int calls = 0;

        public void implicitTestMethod() {
            calls++;
        }
    }

    public static class FailingTestNGTarget {
        @Test
        public void failsWithCustomError() {
            throw new IllegalArgumentException("boom from testng");
        }
    }

    public static class PlainNonTestNGClass {
        public void notATest() {}
    }

    @org.junit.jupiter.api.Test
    void runsSingleMethodWithBeforeAndAfterMethodOnCallerThread() throws Throwable {
        SampleTestNGTarget.EVENTS.clear();
        SampleTestNGTarget.executionThread = null;

        assertTrue(TestNGInvoker.tryRun(SampleTestNGTarget.class, "singleMethodTarget"));
        assertSame(Thread.currentThread(), SampleTestNGTarget.executionThread);
        assertEquals(List.of("before", "single", "after"), SampleTestNGTarget.EVENTS);
    }

    @org.junit.jupiter.api.Test
    void runsAllMethodsAndHonorsExpectedExceptions() throws Throwable {
        SampleTestNGTarget.EVENTS.clear();

        assertTrue(TestNGInvoker.tryRun(SampleTestNGTarget.class, null));
        assertTrue(SampleTestNGTarget.EVENTS.contains("single"));
        assertTrue(SampleTestNGTarget.EVENTS.contains("secondary"));
        assertTrue(SampleTestNGTarget.EVENTS.contains("expected"));
        assertEquals(3, SampleTestNGTarget.EVENTS.stream().filter("before"::equals).count());
        assertEquals(3, SampleTestNGTarget.EVENTS.stream().filter("after"::equals).count());
    }

    @org.junit.jupiter.api.Test
    void detectsClassLevelTestAnnotationAndCapturesFailures() throws Throwable {
        ClassAnnotatedTestNGTarget.calls = 0;
        assertTrue(TestNGInvoker.tryRun(ClassAnnotatedTestNGTarget.class, null));
        assertEquals(1, ClassAnnotatedTestNGTarget.calls);

        IllegalArgumentException thrown = assertThrows(
                IllegalArgumentException.class,
                () -> TestNGInvoker.tryRun(FailingTestNGTarget.class, null)
        );
        assertEquals("boom from testng", thrown.getMessage());

        assertFalse(TestNGInvoker.tryRun(PlainNonTestNGClass.class, null));
    }
}
