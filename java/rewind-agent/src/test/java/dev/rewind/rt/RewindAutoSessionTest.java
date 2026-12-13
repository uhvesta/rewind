package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.testng.TestNG;

import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.concurrent.atomic.AtomicBoolean;

import static org.junit.jupiter.api.Assertions.*;

/**
 * Unit tests for {@link RewindAutoSession}, the agent-only framework integration behind A1:FW-01..03.
 * The bytecode hooks that call it are covered end to end by {@code dev.rewind.agent.AgentOnlyAutoSessionTest}.
 */
public class RewindAutoSessionTest {

    public static class NgTarget {
        static final AtomicBoolean SAW_ACTIVE = new AtomicBoolean();

        @org.testng.annotations.Test
        public void probe() {
            SAW_ACTIVE.set(RewindScheduler.isActive());
        }
    }

    @Test
    void activationFollowsSharedProperty() {
        String prev = System.getProperty("rewind.active");
        try {
            System.setProperty("rewind.active", "true");
            assertTrue(RewindAutoSession.isActivationRequested());
            System.setProperty("rewind.active", " TRUE ");
            assertTrue(RewindAutoSession.isActivationRequested());
            System.setProperty("rewind.active", "false");
            assertEquals(isEnvActive(), RewindAutoSession.isActivationRequested());
        } finally {
            restore("rewind.active", prev);
        }
    }

    @Test
    void testNgRunEnterRegistersListenerThatStartsSessions() {
        String prev = System.getProperty("rewind.active");
        try {
            System.setProperty("rewind.active", "true");
            NgTarget.SAW_ACTIVE.set(false);
            TestNG ng = new TestNG();
            ng.setUseDefaultListeners(false);
            ng.setVerbose(0);
            ng.setTestClasses(new Class<?>[]{NgTarget.class});
            RewindAutoSession.onTestNGRunEnter(ng);
            ng.run();
            assertFalse(ng.hasFailure());
            assertTrue(NgTarget.SAW_ACTIVE.get(), "TestNG test body must run inside a Rewind session");
            assertTrue(RewindAutoSession.toJson().contains("\"testng\":\"registered\""), RewindAutoSession.toJson());
            assertNull(RewindScheduler.current());
        } finally {
            restore("rewind.active", prev);
        }
    }

    public static class NgMultiSeedTarget {
        static final java.util.concurrent.atomic.AtomicInteger ACTIVE_RUNS = new java.util.concurrent.atomic.AtomicInteger();

        @org.testng.annotations.Test
        public void probe() {
            if (RewindScheduler.isActive()) {
                ACTIVE_RUNS.incrementAndGet();
            }
        }
    }

    /**
     * Gradle's TestNGOptions.listeners (and RewindRunner) add RewindTestNGListener before TestNG.run(); the hook must not
     * add a second instance: TestNG 7 keeps the first invoked-method listener but the last IHookable, which split the
     * multi-seed state so -Prewind.seeds=N never started a session (RewindPluginTest useTestNG ... seeds).
     */
    @Test
    void testNgRunEnterKeepsAnAlreadyRegisteredListenerSoMultiSeedStillRuns() {
        String prevActive = System.getProperty("rewind.active");
        String prevSeeds = System.getProperty("rewind.seeds");
        try {
            System.setProperty("rewind.active", "true");
            System.setProperty("rewind.seeds", "3");
            NgMultiSeedTarget.ACTIVE_RUNS.set(0);
            TestNG ng = new TestNG();
            ng.setUseDefaultListeners(false);
            ng.setVerbose(0);
            ng.setTestClasses(new Class<?>[]{NgMultiSeedTarget.class});
            ng.addListener(new dev.rewind.testng.RewindTestNGListener());
            RewindAutoSession.onTestNGRunEnter(ng);
            ng.run();
            assertFalse(ng.hasFailure());
            assertTrue(RewindAutoSession.toJson().contains("\"testng\":\"already-registered\""),
                    RewindAutoSession.toJson());
            assertEquals(3, NgMultiSeedTarget.ACTIVE_RUNS.get(), "every seed must run inside its own session");
        } finally {
            restore("rewind.active", prevActive);
            restore("rewind.seeds", prevSeeds);
        }
    }

    @Test
    void inactiveLaunchDoesNotRegisterOrFlagAnything() {
        String prev = System.getProperty("rewind.active");
        try {
            System.clearProperty("rewind.active");
            if (isEnvActive()) {
                return;
            }
            long before = RewindAutoSession.unmanagedTestStarts();
            RewindAutoSession.onJUnit4TestStarted("t(fx.Inactive)");
            assertEquals(before, RewindAutoSession.unmanagedTestStarts());
        } finally {
            restore("rewind.active", prev);
        }
    }

    @Test
    void junit4StartOutsideManagedLeafIsUnmanagedButInsideIsNot(@TempDir Path dir) throws Exception {
        String prev = System.getProperty("rewind.active");
        try {
            System.setProperty("rewind.active", "true");
            long before = RewindAutoSession.unmanagedTestStarts();
            RewindAutoSession.enterManagedJUnit4Leaf();
            try {
                RewindAutoSession.onJUnit4TestStarted("t(fx.Managed)");
            } finally {
                RewindAutoSession.exitManagedJUnit4Leaf();
            }
            assertEquals(before, RewindAutoSession.unmanagedTestStarts());

            RewindAutoSession.onJUnit4TestStarted("t(fx.\"Custom\")");
            assertEquals(before + 1, RewindAutoSession.unmanagedTestStarts());

            Path report = dir.resolve("nested/report.json");
            RewindAutoSession.writeReport(report);
            String json = new String(Files.readAllBytes(report), StandardCharsets.UTF_8);
            assertTrue(json.startsWith("{\"schema\":\"rewind-session-report/v1\""), json);
            assertTrue(json.contains("\"unmanagedTestStarts\":" + (before + 1)), json);
            assertTrue(json.contains("junit4:t(fx.\\\"Custom\\\")"), json);
            assertFalse(Files.exists(dir.resolve("nested/report.json.tmp")));
        } finally {
            restore("rewind.active", prev);
        }
    }

    private static boolean isEnvActive() {
        String env = System.getenv("REWIND_ACTIVE");
        return env != null && ("true".equalsIgnoreCase(env.trim()) || "1".equals(env.trim()));
    }

    private static void restore(String key, String prev) {
        if (prev == null) {
            System.clearProperty(key);
        } else {
            System.setProperty(key, prev);
        }
    }
}
