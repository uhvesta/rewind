package dev.rewind.agent;

import dev.rewind.rt.EventLog;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindReentrantLock;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindThread;
import dev.rewind.testng.RewindTestNGListener;
import org.testng.ITestResult;
import org.testng.TestListenerAdapter;
import org.testng.TestNG;
import org.testng.annotations.AfterMethod;
import org.testng.annotations.BeforeMethod;
import org.testng.annotations.DataProvider;
import org.testng.annotations.Factory;
import org.testng.annotations.Listeners;
import org.testng.annotations.Test;

import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.atomic.AtomicInteger;

import static org.junit.jupiter.api.Assertions.*;

public class TestNGIntegrationTest {

    public static class ConcurrentListenerTarget {
        static final AtomicInteger SUM = new AtomicInteger(0);

        @Test
        public void concurrentSum() throws Exception {
            SUM.set(0);
            RewindReentrantLock lock = new RewindReentrantLock();
            RewindThread t1 = new RewindThread(() -> {
                lock.lock();
                try {
                    SUM.addAndGet(10);
                } finally {
                    lock.unlock();
                }
            }, "worker-1");
            RewindThread t2 = new RewindThread(() -> {
                lock.lock();
                try {
                    SUM.addAndGet(20);
                } finally {
                    lock.unlock();
                }
            }, "worker-2");
            t1.start();
            t2.start();
            RewindHooks.threadJoin(t1, "TestNGIntegrationTest.java", 48);
            RewindHooks.threadJoin(t2, "TestNGIntegrationTest.java", 49);
            assertEquals(30, SUM.get());
        }
    }

    @Listeners(RewindTestNGListener.class)
    public static class AnnotatedListenerTarget {
        static RewindScheduler seenScheduler;

        @Test
        public void checksNoDoubleSession() {
            seenScheduler = RewindScheduler.current();
        }
    }

    public static class SetupTeardownLeakTarget {
        static final String SETUP_KEY = "rewind.testng.setup.prop";
        static final String LEAK_KEY = "rewind.testng.leaked.prop";
        static boolean simulateTestLeak = false;
        static boolean skipCleanup = false;
        static boolean failTest = false;

        @BeforeMethod
        public void setUp() {
            System.setProperty(SETUP_KEY, "from-before");
        }

        @Test
        public void exercise() {
            assertEquals("from-before", System.getProperty(SETUP_KEY));
            // Mutate setup property inside test; @AfterMethod will clean it up.
            System.setProperty(SETUP_KEY, "mutated-in-test");
            if (simulateTestLeak) {
                System.setProperty(LEAK_KEY, "leaked");
            }
            if (failTest) {
                throw new IllegalStateException("original testng failure");
            }
        }

        @AfterMethod
        public void tearDown() {
            if (!skipCleanup) {
                System.clearProperty(SETUP_KEY);
            }
        }
    }

    public static class FactoryTarget {
        static final List<Integer> VALUES = new ArrayList<>();
        private final int value;

        public FactoryTarget(int value) {
            this.value = value;
        }

        @Factory
        public static Object[] create() {
            return new Object[]{new FactoryTarget(1), new FactoryTarget(2), new FactoryTarget(3)};
        }

        @Test
        public void checkValue() {
            VALUES.add(value);
        }
    }

    public static class DataProviderTarget {
        static final List<String> ROWS = new ArrayList<>();

        @DataProvider(name = "items")
        public Object[][] items() {
            return new Object[][]{{"alpha", 1}, {"beta", 2}};
        }

        @Test(dataProvider = "items")
        public void testRow(String name, int num) {
            ROWS.add(name + ":" + num);
        }
    }

        // Marker: moved DependencyOrderTarget to top-level class TestNGDependencyOrderTarget
        // because TestNG 7.10.2 filters dependsOnMethods candidates by getEnclosingClass() == null.

    public static class GroupFilteredTarget {
        static final List<String> RAN = new ArrayList<>();

        @Test(groups = "fast")
        public void fastOk() {
            RAN.add("fastOk");
        }

        @Test(groups = {"fast", "flaky"})
        public void fastFlaky() {
            RAN.add("fastFlaky");
        }

        @Test(groups = "slow")
        public void slowTest() {
            RAN.add("slowTest");
        }
    }

    public static class XmlSuiteTarget {
        static final List<Thread> THREADS = new ArrayList<>();

        @Test
        public void xmlOne() {
            THREADS.add(Thread.currentThread());
        }

        @Test
        public void xmlTwo() {
            THREADS.add(Thread.currentThread());
        }
    }

    public static class ArgsCapturingMain {
        static String[] capturedArgs;

        public static void main(String[] args) {
            capturedArgs = args;
        }
    }

    public static class MultiSeedTarget {
        static final List<String> OUTCOMES = new ArrayList<>();
        static volatile boolean failOnReverseOrder = false;

        @Test
        public void raceBetweenTwoThreads() throws Exception {
            RewindReentrantLock lock = new RewindReentrantLock();
            final StringBuilder sb = new StringBuilder();
            RewindThread t1 = new RewindThread(() -> {
                RewindHooks.threadYield("TestNGIntegrationTest.java", 180);
                lock.lock();
                try {
                    sb.append("A");
                } finally {
                    lock.unlock();
                }
            }, "worker-A");
            RewindThread t2 = new RewindThread(() -> {
                RewindHooks.threadYield("TestNGIntegrationTest.java", 190);
                lock.lock();
                try {
                    sb.append("B");
                } finally {
                    lock.unlock();
                }
            }, "worker-B");
            t1.start();
            t2.start();
            RewindHooks.threadJoin(t1, "TestNGIntegrationTest.java", 198);
            RewindHooks.threadJoin(t2, "TestNGIntegrationTest.java", 199);
            String res = sb.toString();
            OUTCOMES.add(res);
            if (failOnReverseOrder && "BA".equals(res)) {
                fail("Caught BA interleaving!");
            }
        }
    }

    private static Map<String, String> saveProps(String... keys) {
        Map<String, String> prev = new HashMap<>();
        for (String k : keys) {
            prev.put(k, System.getProperty(k));
        }
        return prev;
    }

    private static void restoreProps(Map<String, String> prev) {
        for (Map.Entry<String, String> e : prev.entrySet()) {
            if (e.getValue() == null) {
                System.clearProperty(e.getKey());
            } else {
                System.setProperty(e.getKey(), e.getValue());
            }
        }
    }

    @org.junit.jupiter.api.Test
    void listenerRunsDeterministicSessionAndWritesArtifacts(@org.junit.jupiter.api.io.TempDir Path dir)
            throws Exception {
        Map<String, String> saved = saveProps(
                "rewind.active", "rewind.storeDir", "rewind.seed", "rewind.strategy", "rewind.depth");
        try {
            System.setProperty("rewind.active", "true");
            System.setProperty("rewind.storeDir", dir.toString());
            System.setProperty("rewind.seed", "42");
            System.setProperty("rewind.strategy", "pct");
            System.setProperty("rewind.depth", "3");

            TestNG testng = new TestNG();
            testng.setUseDefaultListeners(false);
            testng.setVerbose(0);
            testng.setTestClasses(new Class<?>[]{ConcurrentListenerTarget.class});
            testng.addListener(new RewindTestNGListener());
            TestListenerAdapter tla = new TestListenerAdapter();
            testng.addListener(tla);
            testng.run();

            assertEquals(1, tla.getPassedTests().size(), "Expected test to pass");
            assertTrue(tla.getFailedTests().isEmpty());
            assertNull(RewindScheduler.current(), "Session must be closed after test");

            Path runDir = dir.resolve(ConcurrentListenerTarget.class.getName() + "_concurrentSum_seed42");
            Path eventsFile = runDir.resolve("events.jsonl");
            Path schedFile = runDir.resolve("schedule.bin");
            assertTrue(Files.isRegularFile(eventsFile), "Expected events.jsonl at " + eventsFile);
            assertTrue(Files.isRegularFile(schedFile), "Expected schedule.bin at " + schedFile);

            List<EventLog.CanonicalEvent> events = EventLog.readAll(eventsFile);
            assertTrue(events.stream().anyMatch(e -> e.kind == EventLog.EventKind.RUN_START));
            assertTrue(events.stream().anyMatch(e -> e.kind == EventLog.EventKind.RUN_END));
        } finally {
            restoreProps(saved);
        }
    }

    @org.junit.jupiter.api.Test
    void listenerIsNoOpWhenInactiveOrInsideOuterSession(@org.junit.jupiter.api.io.TempDir Path dir)
            throws Throwable {
        Map<String, String> saved = saveProps("rewind.active", "rewind.storeDir", "rewind.seed");
        try {
            // 1) Inactive -> no artifacts created
            System.clearProperty("rewind.active");
            System.setProperty("rewind.storeDir", dir.toString());
            System.setProperty("rewind.seed", "9");

            TestNG inactiveNg = new TestNG();
            inactiveNg.setUseDefaultListeners(false);
            inactiveNg.setVerbose(0);
            inactiveNg.setTestClasses(new Class<?>[]{AnnotatedListenerTarget.class});
            inactiveNg.run();
            assertNull(AnnotatedListenerTarget.seenScheduler);
            assertEquals(0, Files.list(dir).count());

            // 2) Active, but inside an outer TestNGInvoker session -> same outer scheduler instance
            System.setProperty("rewind.active", "true");
            RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
            cfg.runDir = dir.resolve("outer");
            cfg.seed = 7L;
            RewindScheduler outer = RewindScheduler.startSession(cfg);
            Throwable err = null;
            try {
                assertTrue(TestNGInvoker.tryRun(AnnotatedListenerTarget.class, null));
                assertSame(outer, AnnotatedListenerTarget.seenScheduler);
            } catch (Throwable t) {
                err = t;
                throw t;
            } finally {
                assertEquals("pass", outer.endSession(err).status);
            }
        } finally {
            restoreProps(saved);
        }
    }

    @org.junit.jupiter.api.Test
    void listenerCheckStateLeakRespectsBeforeAndAfterMethodAndCatchesRealLeaks(
            @org.junit.jupiter.api.io.TempDir Path dir) {
        Map<String, String> saved = saveProps(
                "rewind.active", "rewind.storeDir", "rewind.seed", "rewind.checkStateLeak",
                SetupTeardownLeakTarget.SETUP_KEY, SetupTeardownLeakTarget.LEAK_KEY);
        try {
            System.setProperty("rewind.active", "true");
            System.setProperty("rewind.storeDir", dir.toString());
            System.setProperty("rewind.seed", "11");
            System.setProperty("rewind.checkStateLeak", "true");

            // Clean @BeforeMethod/@AfterMethod pair passes
            SetupTeardownLeakTarget.simulateTestLeak = false;
            SetupTeardownLeakTarget.skipCleanup = false;
            SetupTeardownLeakTarget.failTest = false;
            TestNG clean = new TestNG();
            clean.setUseDefaultListeners(false);
            clean.setVerbose(0);
            clean.setTestClasses(new Class<?>[]{SetupTeardownLeakTarget.class});
            clean.addListener(new RewindTestNGListener());
            TestListenerAdapter cleanTla = new TestListenerAdapter();
            clean.addListener(cleanTla);
            clean.run();
            assertEquals(1, cleanTla.getPassedTests().size());
            assertTrue(cleanTla.getFailedTests().isEmpty());
            assertTrue(cleanTla.getConfigurationFailures().isEmpty());

            // Real leak not cleaned by @AfterMethod fails
            SetupTeardownLeakTarget.simulateTestLeak = true;
            TestNG leaky = new TestNG();
            leaky.setUseDefaultListeners(false);
            leaky.setVerbose(0);
            leaky.setTestClasses(new Class<?>[]{SetupTeardownLeakTarget.class});
            leaky.addListener(new RewindTestNGListener());
            TestListenerAdapter leakyTla = new TestListenerAdapter();
            leaky.addListener(leakyTla);
            leaky.run();
            assertTrue(leaky.hasFailure(), "Expected TestNG to fail on state leak");
            assertEquals(1, leakyTla.getConfigurationFailures().size());
            Throwable leakErr = leakyTla.getConfigurationFailures().get(0).getThrowable();
            assertNotNull(leakErr);
            assertTrue(leakErr.getMessage().contains("State leak detected"), leakErr.getMessage());
            System.clearProperty(SetupTeardownLeakTarget.LEAK_KEY);
        } finally {
            System.clearProperty(SetupTeardownLeakTarget.SETUP_KEY);
            System.clearProperty(SetupTeardownLeakTarget.LEAK_KEY);
            restoreProps(saved);
        }
    }

    @org.junit.jupiter.api.Test
    void invokerSupportsFactoryAndDataProvider(@org.junit.jupiter.api.io.TempDir Path dir) throws Throwable {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("factory-dp");
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            FactoryTarget.VALUES.clear();
            assertTrue(TestNGInvoker.tryRun(FactoryTarget.class, null));
            assertEquals(3, FactoryTarget.VALUES.size());
            assertTrue(FactoryTarget.VALUES.containsAll(List.of(1, 2, 3)));

            DataProviderTarget.ROWS.clear();
            assertTrue(TestNGInvoker.tryRun(DataProviderTarget.class, null));
            assertEquals(List.of("alpha:1", "beta:2"), DataProviderTarget.ROWS);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @org.junit.jupiter.api.Test
    void invokerCheckStateLeakHandlesBeforeAfterMethodAndPreservesOriginalFailure(
            @org.junit.jupiter.api.io.TempDir Path dir) throws Throwable {
        Map<String, String> saved = saveProps(SetupTeardownLeakTarget.SETUP_KEY, SetupTeardownLeakTarget.LEAK_KEY);
        try {
            // 1) Clean setup/teardown passes under checkStateLeak=true
            SetupTeardownLeakTarget.simulateTestLeak = false;
            SetupTeardownLeakTarget.skipCleanup = false;
            SetupTeardownLeakTarget.failTest = false;
            RewindScheduler.SessionConfig cleanCfg = new RewindScheduler.SessionConfig();
            cleanCfg.runDir = dir.resolve("clean");
            cleanCfg.checkStateLeak = true;
            RewindScheduler cleanSched = RewindScheduler.startSession(cleanCfg);
            Throwable err1 = null;
            try {
                assertTrue(TestNGInvoker.tryRun(SetupTeardownLeakTarget.class, null, null, true));
            } catch (Throwable t) {
                err1 = t;
                throw t;
            } finally {
                RewindScheduler.SessionResult r1 = cleanSched.endSession(err1);
                assertEquals("pass", r1.status, () -> r1.failure != null ? r1.failure.message : "");
            }

            // 2) Real leak fails with AssertionError and records state.leak event
            SetupTeardownLeakTarget.simulateTestLeak = true;
            RewindScheduler.SessionConfig leakCfg = new RewindScheduler.SessionConfig();
            leakCfg.runDir = dir.resolve("leak");
            leakCfg.checkStateLeak = true;
            RewindScheduler leakSched = RewindScheduler.startSession(leakCfg);
            Throwable caughtLeak = null;
            try {
                AssertionError ae = assertThrows(AssertionError.class, () ->
                        TestNGInvoker.tryRun(SetupTeardownLeakTarget.class, null, null, true));
                assertTrue(ae.getMessage().contains("State leak detected"), ae.getMessage());
                caughtLeak = ae;
            } finally {
                System.clearProperty(SetupTeardownLeakTarget.LEAK_KEY);
                System.clearProperty(SetupTeardownLeakTarget.SETUP_KEY);
                leakSched.endSession(caughtLeak);
            }
            assertTrue(EventLog.readAll(leakCfg.runDir.resolve("events.jsonl")).stream()
                    .anyMatch(e -> e.kind == EventLog.EventKind.STEP && "state.leak".equals(e.op)));

            // 3) Failing test that also leaks preserves original test failure
            SetupTeardownLeakTarget.failTest = true;
            RewindScheduler.SessionConfig failCfg = new RewindScheduler.SessionConfig();
            failCfg.runDir = dir.resolve("fail-with-leak");
            failCfg.checkStateLeak = true;
            RewindScheduler failSched = RewindScheduler.startSession(failCfg);
            Throwable caughtFail = null;
            try {
                IllegalStateException ise = assertThrows(IllegalStateException.class, () ->
                        TestNGInvoker.tryRun(SetupTeardownLeakTarget.class, null, null, true));
                assertEquals("original testng failure", ise.getMessage());
                caughtFail = ise;
            } finally {
                System.clearProperty(SetupTeardownLeakTarget.LEAK_KEY);
                System.clearProperty(SetupTeardownLeakTarget.SETUP_KEY);
                failSched.endSession(caughtFail);
            }
        } finally {
            restoreProps(saved);
        }
    }

    @org.junit.jupiter.api.Test
    void invokerTestOrderSeedPreservesDependsOnMethodsAndGroups(@org.junit.jupiter.api.io.TempDir Path dir)
            throws Throwable {
        Set<List<String>> distinctOrders = new HashSet<>();
        List<String> seed5First = null;
        for (long seed = 1L; seed <= 10L; seed++) {
            RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
            cfg.runDir = dir.resolve("order-" + seed);
            cfg.testOrderSeed = seed;
            RewindScheduler sched = RewindScheduler.startSession(cfg);
            Throwable err = null;
            try {
                TestNGDependencyOrderTarget.ORDER.clear();
                assertTrue(TestNGInvoker.tryRun(TestNGDependencyOrderTarget.class, null, seed, false));
                List<String> runOrder = new ArrayList<>(TestNGDependencyOrderTarget.ORDER);
                assertEquals(6, runOrder.size());
                assertTrue(runOrder.indexOf("step1") < runOrder.indexOf("step2"),
                        "step1 must precede step2: " + runOrder);
                assertTrue(runOrder.indexOf("indepA") < runOrder.indexOf("afterGroupG1"),
                        "indepA (group g1) must precede afterGroupG1: " + runOrder);
                assertTrue(runOrder.indexOf("indepB") < runOrder.indexOf("afterGroupG1"),
                        "indepB (group g1) must precede afterGroupG1: " + runOrder);
                distinctOrders.add(runOrder);
                if (seed == 5L) {
                    seed5First = runOrder;
                }
            } catch (Throwable t) {
                err = t;
                throw t;
            } finally {
                RewindScheduler.SessionResult res = sched.endSession(err);
                if (err == null) {
                    assertEquals("pass", res.status, () -> "Unexpected session failure: "
                            + (res.failure != null ? res.failure.kind + ": " + res.failure.message : res.status));
                }
            }
        }
        assertTrue(distinctOrders.size() > 1, "Different seeds must produce multiple valid topological orders");

        // Verify reproducibility for seed=5
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("order-5-repeat");
        cfg.testOrderSeed = 5L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            TestNGDependencyOrderTarget.ORDER.clear();
            assertTrue(TestNGInvoker.tryRun(TestNGDependencyOrderTarget.class, null, 5L, false));
            assertEquals(seed5First, TestNGDependencyOrderTarget.ORDER);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @org.junit.jupiter.api.Test
    void invokerSupportsGroupFilteringAndXmlSuiteFiles(@org.junit.jupiter.api.io.TempDir Path dir)
            throws Throwable {
        Map<String, String> saved = saveProps("rewind.testngGroups", "rewind.testngExcludedGroups");
        try {
            // 1) Group filtering
            System.setProperty("rewind.testngGroups", "fast");
            System.setProperty("rewind.testngExcludedGroups", "flaky");
            RewindScheduler.SessionConfig grpCfg = new RewindScheduler.SessionConfig();
            grpCfg.runDir = dir.resolve("groups");
            RewindScheduler grpSched = RewindScheduler.startSession(grpCfg);
            Throwable err1 = null;
            try {
                GroupFilteredTarget.RAN.clear();
                assertTrue(TestNGInvoker.tryRun(GroupFilteredTarget.class, null));
                assertEquals(List.of("fastOk"), GroupFilteredTarget.RAN);
            } catch (Throwable t) {
                err1 = t;
                throw t;
            } finally {
                assertEquals("pass", grpSched.endSession(err1).status);
            }
            System.clearProperty("rewind.testngGroups");
            System.clearProperty("rewind.testngExcludedGroups");

            // 2) XML suite file with parallel="methods" forced sequential via RewindRunner.runTarget
            Path xmlFile = dir.resolve("testng.xml");
            String xml = "<!DOCTYPE suite SYSTEM \"https://testng.org/testng-1.0.dtd\">\n"
                    + "<suite name=\"SampleSuite\" parallel=\"methods\" thread-count=\"4\">\n"
                    + "  <test name=\"SampleTest\">\n"
                    + "    <classes>\n"
                    + "      <class name=\"" + XmlSuiteTarget.class.getName() + "\"/>\n"
                    + "    </classes>\n"
                    + "  </test>\n"
                    + "</suite>\n";
            Files.writeString(xmlFile, xml, StandardCharsets.UTF_8);

            RewindScheduler.SessionConfig xmlCfg = new RewindScheduler.SessionConfig();
            xmlCfg.runDir = dir.resolve("xml-suite");
            RewindScheduler xmlSched = RewindScheduler.startSession(xmlCfg);
            Throwable err2 = null;
            try {
                XmlSuiteTarget.THREADS.clear();
                RewindRunner.runTarget(xmlFile.toString(), "auto");
                assertEquals(2, XmlSuiteTarget.THREADS.size());
                for (Thread t : XmlSuiteTarget.THREADS) {
                    assertSame(Thread.currentThread(), t,
                            "XML suite with parallel=\"methods\" must be forced to run sequentially on caller thread");
                }
            } catch (Throwable t) {
                err2 = t;
                throw t;
            } finally {
                assertEquals("pass", xmlSched.endSession(err2).status);
            }
        } finally {
            restoreProps(saved);
        }
    }

    @org.junit.jupiter.api.Test
    void runTargetForwardsMainArgsAndTestNGXmlSuite(@org.junit.jupiter.api.io.TempDir Path dir) throws Throwable {
        // 1) Custom main(String[]) receives forwarded arguments
        ArgsCapturingMain.capturedArgs = null;
        RewindRunner.runTarget(ArgsCapturingMain.class.getName() + " arg1 arg2", "main");
        assertArrayEquals(new String[]{"arg1", "arg2"}, ArgsCapturingMain.capturedArgs);

        // 2) org.testng.TestNG <suite.xml> forwards suite XML path without killing the JVM
        Path xmlFile = dir.resolve("suite.xml");
        String xml = "<!DOCTYPE suite SYSTEM \"https://testng.org/testng-1.0.dtd\">\n"
                + "<suite name=\"MainForwardSuite\">\n"
                + "  <test name=\"MainForwardTest\">\n"
                + "    <classes>\n"
                + "      <class name=\"" + XmlSuiteTarget.class.getName() + "\"/>\n"
                + "    </classes>\n"
                + "  </test>\n"
                + "</suite>\n";
        Files.writeString(xmlFile, xml, StandardCharsets.UTF_8);

        XmlSuiteTarget.THREADS.clear();
        Path outDir = dir.resolve("testng-out");
        RewindRunner.runTarget(
                "org.testng.TestNG -usedefaultlisteners false -d " + outDir.toAbsolutePath() + " " + xmlFile.toAbsolutePath(),
                "main");
        assertEquals(2, XmlSuiteTarget.THREADS.size());
    }

    @org.junit.jupiter.api.Test
    void listenerMultiSeedExploresMultipleSchedulesAndCatchesRace(@org.junit.jupiter.api.io.TempDir Path dir) {
        Map<String, String> saved = saveProps(
                "rewind.active", "rewind.storeDir", "rewind.seed", "rewind.seeds", "rewind.strategy", "rewind.depth");
        try {
            System.setProperty("rewind.active", "true");
            System.setProperty("rewind.storeDir", dir.toString());
            System.setProperty("rewind.seed", "100");
            System.setProperty("rewind.seeds", "8");
            System.setProperty("rewind.strategy", "random");
            System.setProperty("rewind.depth", "3");

            // 1) All 8 seeds run and explore both AB and BA interleavings
            MultiSeedTarget.OUTCOMES.clear();
            MultiSeedTarget.failOnReverseOrder = false;
            TestNG passNg = new TestNG();
            passNg.setUseDefaultListeners(false);
            passNg.setVerbose(0);
            passNg.setTestClasses(new Class<?>[]{MultiSeedTarget.class});
            passNg.addListener(new RewindTestNGListener());
            TestListenerAdapter passTla = new TestListenerAdapter();
            passNg.addListener(passTla);
            passNg.run();

            assertEquals(1, passTla.getPassedTests().size());
            assertEquals(8, MultiSeedTarget.OUTCOMES.size());
            assertTrue(MultiSeedTarget.OUTCOMES.contains("AB"), "Expected AB in " + MultiSeedTarget.OUTCOMES);
            assertTrue(MultiSeedTarget.OUTCOMES.contains("BA"), "Expected BA in " + MultiSeedTarget.OUTCOMES);
            for (int i = 0; i < 8; i++) {
                Path seedDir = dir.resolve(MultiSeedTarget.class.getName() + "_raceBetweenTwoThreads_seed" + (100 + i));
                assertTrue(Files.isRegularFile(seedDir.resolve("events.jsonl")), "Missing events.jsonl for seed " + (100 + i));
                assertTrue(Files.isRegularFile(seedDir.resolve("schedule.bin")), "Missing schedule.bin for seed " + (100 + i));
            }

            // 2) Racy assertion fails as soon as BA interleaving is hit
            MultiSeedTarget.OUTCOMES.clear();
            MultiSeedTarget.failOnReverseOrder = true;
            System.setProperty("rewind.seeds", "16");
            TestNG failNg = new TestNG();
            failNg.setUseDefaultListeners(false);
            failNg.setVerbose(0);
            failNg.setTestClasses(new Class<?>[]{MultiSeedTarget.class});
            failNg.addListener(new RewindTestNGListener());
            TestListenerAdapter failTla = new TestListenerAdapter();
            failNg.addListener(failTla);
            failNg.run();

            assertEquals(1, failTla.getFailedTests().size());
            assertTrue(MultiSeedTarget.OUTCOMES.size() < 16 || MultiSeedTarget.OUTCOMES.contains("BA"));
            Throwable err = failTla.getFailedTests().get(0).getThrowable();
            assertNotNull(err);
            assertTrue(err.getMessage().contains("Caught BA interleaving"), err.getMessage());
        } finally {
            MultiSeedTarget.failOnReverseOrder = false;
            restoreProps(saved);
        }
    }
}

class TestNGDependencyOrderTarget {
    static final List<String> ORDER = new ArrayList<>();

    @Test(groups = "g1")
    public void indepA() {
        ORDER.add("indepA");
    }

    @Test(groups = "g1")
    public void indepB() {
        ORDER.add("indepB");
    }

    @Test
    public void indepC() {
        ORDER.add("indepC");
    }

    @Test
    public void step1() {
        ORDER.add("step1");
    }

    @Test(dependsOnMethods = "step1")
    public void step2() {
        ORDER.add("step2");
    }

    @Test(dependsOnGroups = "g1")
    public void afterGroupG1() {
        ORDER.add("afterGroupG1");
    }
}
