package dev.rewind.agent;

import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Disabled;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.List;

import static org.junit.jupiter.api.Assertions.*;

/**
 * F-FRAME-11 (audit A1:FW-05, A1:FW-06): a target in which zero tests executed must never come back
 * as a pass, and {@code --junit5/--junit4/--testng} must select exactly that adapter.
 */
class ZeroTestTargetAndFrameworkFlagTest {

    public static class HelperWithoutTests {
        public static int helper() {
            return 1;
        }
    }

    public abstract static class AbstractJupiterBase {
        @Test
        void inherited() {
        }
    }

    public static class AllDisabledJupiter {
        @Disabled("fixture")
        @Test
        void a() {
        }

        @Disabled("fixture")
        @Test
        void b() {
        }
    }

    public static class PassingJupiter {
        @Test
        void passes() {
            assertEquals(2, 1 + 1);
        }
    }

    /** One method per framework; records which adapter actually ran it. */
    public static class TriFramework {
        static final List<String> RAN = Collections.synchronizedList(new ArrayList<>());

        @Test
        void jupiterMethod() {
            RAN.add("junit5");
        }

        @org.junit.Test
        public void junit4Method() {
            RAN.add("junit4");
        }

        @org.testng.annotations.Test
        public void testngMethod() {
            RAN.add("testng");
        }
    }

    public static class TestNGGrouped {
        @org.testng.annotations.Test(groups = "g1")
        public void grouped() {
        }
    }

    @BeforeEach
    void clear() {
        TriFramework.RAN.clear();
    }

    @Test
    void classWithoutTestsInJunitModeIsNoTestsNotPass() {
        RewindRunner.NoTestsExecutedException e = assertThrows(RewindRunner.NoTestsExecutedException.class,
                () -> RewindRunner.runTarget(HelperWithoutTests.class.getName(), "junit"));
        assertTrue(e.getMessage().startsWith("No tests were executed for target " + HelperWithoutTests.class.getName()),
                e.getMessage());
        assertTrue(e.getMessage().contains("0 tests executed"), e.getMessage());
    }

    @Test
    void abstractTargetIsNoTestsWithReason() {
        RewindRunner.NoTestsExecutedException e = assertThrows(RewindRunner.NoTestsExecutedException.class,
                () -> RewindRunner.runTarget(AbstractJupiterBase.class.getName(), "junit"));
        assertTrue(e.getMessage().contains("is an abstract class and cannot be run"), e.getMessage());
        assertTrue(e.getMessage().contains("0 tests executed"), e.getMessage());
    }

    @Test
    void allSkippedTargetIsReportedAsSkippedNotPass() {
        RewindRunner.NoTestsExecutedException e = assertThrows(RewindRunner.NoTestsExecutedException.class,
                () -> RewindRunner.runTarget(AllDisabledJupiter.class.getName(), "junit"));
        assertTrue(e.getMessage().contains("all 2 tests in " + AllDisabledJupiter.class.getName()
                + " were skipped or disabled; nothing was executed"), e.getMessage());
    }

    @Test
    void testngSuiteXmlSelectingNoTestsIsNoTests(@TempDir Path dir) throws Exception {
        Path xml = dir.resolve("empty-suite.xml");
        String body = "<!DOCTYPE suite SYSTEM \"https://testng.org/testng-1.0.dtd\">\n"
                + "<suite name=\"s\"><test name=\"t\">"
                + "<groups><run><include name=\"no-such-group\"/></run></groups>"
                + "<classes><class name=\"" + TestNGGrouped.class.getName() + "\"/></classes>"
                + "</test></suite>\n";
        Files.write(xml, body.getBytes(StandardCharsets.UTF_8));
        RewindRunner.NoTestsExecutedException e = assertThrows(RewindRunner.NoTestsExecutedException.class,
                () -> RewindRunner.runTarget(xml.toString(), "auto"));
        assertTrue(e.getMessage().contains("0 tests executed"), e.getMessage());
    }

    @Test
    void partOfMultiTargetWithoutTestsDoesNotFailRunThatExecutedTests() throws Throwable {
        RewindRunner.runTarget(HelperWithoutTests.class.getName() + " " + PassingJupiter.class.getName(), "junit");
    }

    @Test
    void frameworkFlagsMapToDistinctKinds() {
        assertEquals("junit5", RewindRunner.frameworkKindForFlag("--junit5"));
        assertEquals("junit4", RewindRunner.frameworkKindForFlag("--junit4"));
        assertEquals("testng", RewindRunner.frameworkKindForFlag("--testng"));
        assertNull(RewindRunner.frameworkKindForFlag("--junit"));
    }

    @Test
    void explicitFrameworkKindRunsOnlyThatAdapter() throws Throwable {
        RewindRunner.runTarget(TriFramework.class.getName(), "junit4");
        assertEquals(Arrays.asList("junit4"), new ArrayList<>(TriFramework.RAN));

        TriFramework.RAN.clear();
        RewindRunner.runTarget(TriFramework.class.getName(), "testng");
        assertEquals(Arrays.asList("testng"), new ArrayList<>(TriFramework.RAN));

        TriFramework.RAN.clear();
        RewindRunner.runTarget(TriFramework.class.getName(), "junit5");
        assertEquals(Arrays.asList("junit5"), new ArrayList<>(TriFramework.RAN));

        TriFramework.RAN.clear();
        RewindRunner.runTarget(TriFramework.class.getName(), "junit");
        assertEquals(Arrays.asList("junit5"), new ArrayList<>(TriFramework.RAN), "auto keeps Platform-first order");
    }

    @Test
    void explicitFrameworkWithNoMatchingTestsIsNoTests() {
        RewindRunner.NoTestsExecutedException e = assertThrows(RewindRunner.NoTestsExecutedException.class,
                () -> RewindRunner.runTarget(PassingJupiter.class.getName(), "testng"));
        assertTrue(e.getMessage().contains("TestNG (--testng) found no tests"), e.getMessage());
    }

    @Test
    void zeroTestSessionResultIsTypedNoTestsExecutedNotFailure(@TempDir Path dir) throws Exception {
        // Each sub-case ends as the typed non-evidence outcome, never pass and never a product failure.
        String[][] cases = {
                {HelperWithoutTests.class.getName(), "junit", "no JUnit Platform, JUnit 4, TestNG, sbt or ScalaTest tests found"},
                {AbstractJupiterBase.class.getName(), "junit", "is an abstract class and cannot be run; target a concrete subclass"},
                {AllDisabledJupiter.class.getName(), "junit", "were skipped or disabled; nothing was executed"},
                {PassingJupiter.class.getName(), "testng", "TestNG (--testng) found no tests"},
                {PassingJupiter.class.getName() + "#noSuchMethod", "junit", "noSuchMethod"},
        };
        int i = 0;
        for (String[] c : cases) {
            SessionConfig cfg = new SessionConfig();
            cfg.runDir = dir.resolve("run-" + (i++));
            cfg.seed = 7L;
            cfg.targetName = c[0];
            RewindScheduler sched = RewindScheduler.startSession(cfg);
            Throwable failure = null;
            try {
                RewindRunner.runTarget(c[0], c[1]);
            } catch (Throwable t) {
                failure = t;
            }
            SessionResult res = sched.endSession(failure);
            assertInstanceOf(RewindRunner.NoTestsExecutedException.class, failure, c[0]);
            assertEquals("error", res.status, c[0]);
            assertEquals(1, res.exitCode, c[0]);
            assertFalse(res.targetReached, c[0]);
            assertFalse(res.validCompletion, c[0]);
            assertNull(res.firstBlocker, c[0]);
            assertNotNull(res.failure, c[0]);
            assertEquals("no_tests_executed", res.failure.kind, c[0]);
            assertTrue(res.failure.message.startsWith("No tests were executed for target " + c[0]), res.failure.message);
            assertTrue(res.failure.message.contains(c[2]), res.failure.message);
            String json = RewindScheduler.formatWorkerResultJson(res);
            assertTrue(json.contains("\"status\":\"error\""), json);
            assertTrue(json.contains("\"targetReached\":false"), json);
            assertTrue(json.contains("\"validCompletion\":false"), json);
            assertTrue(json.contains("\"kind\":\"no_tests_executed\""), json);
        }
    }
}
