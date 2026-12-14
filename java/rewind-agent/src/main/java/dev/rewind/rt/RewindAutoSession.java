package dev.rewind.rt;

import java.io.IOException;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.StandardCopyOption;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.TreeMap;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicLong;

/**
 * Agent-only ("auto session") framework integration for launches that are not driven by
 * {@code RewindRunner}, e.g. {@code rewind bazel-wrap}, which only adds
 * {@code -javaagent:... -Drewind.active=true} to an arbitrary test launcher.
 *
 * <p>Bytecode hooks injected by {@code RewindClassTransformer} call into this class to register the
 * Jupiter extension and the TestNG listener, and to detect JUnit 4 tests that start outside a
 * managed {@code ParentRunner.runLeaf} session (custom runners). It also keeps a process-wide
 * session ledger and, when {@code -Drewind.sessionReport=<path>} is set, writes it at JVM exit so
 * the launcher can tell "N tests ran inside sessions" from "0 sessions".
 *
 * <p>Lives in the bootstrap-appended runtime: it must never link JUnit or TestNG types directly.
 */
public final class RewindAutoSession {
    public static final String REPORT_PROPERTY = "rewind.sessionReport";
    public static final String REPORT_SCHEMA = "rewind-session-report/v1";

    private static final int MAX_SAMPLES = 20;
    private static final AtomicLong SESSIONS_STARTED = new AtomicLong();
    private static final AtomicLong SESSIONS_ENDED = new AtomicLong();
    private static final AtomicLong UNMANAGED_TEST_STARTS = new AtomicLong();
    private static final Map<String, Long> STATUS_COUNTS = new TreeMap<String, Long>();
    private static final List<String> UNMANAGED_SAMPLES = new ArrayList<String>();
    private static final Map<String, String> INTEGRATIONS = new TreeMap<String, String>();
    private static final AtomicBoolean REPORT_HOOK_INSTALLED = new AtomicBoolean();
    private static final ThreadLocal<int[]> MANAGED_RUNNER_DEPTH = new ThreadLocal<int[]>() {
        @Override
        protected int[] initialValue() {
            return new int[1];
        }
    };

    private RewindAutoSession() {
    }

    /** Shared activation parsing for every framework integration. */
    public static boolean isActivationRequested() {
        try {
            if (Boolean.parseBoolean(System.getProperty("rewind.active", "false").trim())) {
                return true;
            }
            String env = System.getenv("REWIND_ACTIVE");
            if (env == null) {
                return false;
            }
            env = env.trim();
            return "true".equalsIgnoreCase(env) || "1".equals(env);
        } catch (Throwable ignored) {
            return false;
        }
    }

    public static void onSessionStarted() {
        SESSIONS_STARTED.incrementAndGet();
    }

    public static void onSessionEnded(String status) {
        SESSIONS_ENDED.incrementAndGet();
        String key = status == null || status.isEmpty() ? "unknown" : status;
        synchronized (STATUS_COUNTS) {
            Long prev = STATUS_COUNTS.get(key);
            STATUS_COUNTS.put(key, prev == null ? 1L : prev + 1L);
        }
    }

    public static long sessionsStarted() {
        return SESSIONS_STARTED.get();
    }

    public static long sessionsEnded() {
        return SESSIONS_ENDED.get();
    }

    public static long unmanagedTestStarts() {
        return UNMANAGED_TEST_STARTS.get();
    }

    /** Records a test that executed while activation was requested but no session wrapped it. */
    public static void onUnmanagedTestStart(String framework, String testId, String reason) {
        UNMANAGED_TEST_STARTS.incrementAndGet();
        String entry = framework + ":" + testId + (reason == null ? "" : " (" + reason + ")");
        boolean first;
        synchronized (UNMANAGED_SAMPLES) {
            first = UNMANAGED_SAMPLES.size() < MAX_SAMPLES;
            if (first) {
                UNMANAGED_SAMPLES.add(entry);
            }
        }
        if (first) {
            System.err.println("[rewind] WARNING: test ran outside a Rewind scheduler session: " + entry
                    + ". The result of this test is not an instrumented (deterministic) result.");
        }
    }

    private static void recordIntegration(String framework, String state) {
        synchronized (INTEGRATIONS) {
            INTEGRATIONS.put(framework, state);
        }
    }

    // ---------------------------------------------------------------------------------------------
    // JUnit 4: ParentRunner.runLeaf marks the thread as "inside a managed leaf"; RunNotifier.fireTestStarted
    // outside of one (custom Runner implementations) is reported as unmanaged.
    // ---------------------------------------------------------------------------------------------

    public static void enterManagedJUnit4Leaf() {
        MANAGED_RUNNER_DEPTH.get()[0]++;
    }

    public static void exitManagedJUnit4Leaf() {
        int[] depth = MANAGED_RUNNER_DEPTH.get();
        if (depth[0] > 0) {
            depth[0]--;
        }
    }

    /** Injected at the start of {@code org.junit.runner.notification.RunNotifier.fireTestStarted}. */
    public static void onJUnit4TestStarted(Object description) {
        try {
            if (MANAGED_RUNNER_DEPTH.get()[0] > 0
                    || RewindScheduler.current() != null
                    || !isActivationRequested()) {
                return;
            }
            onUnmanagedTestStart("junit4", String.valueOf(description),
                    "custom JUnit 4 Runner bypassed ParentRunner.runLeaf");
        } catch (Throwable ignored) {
        }
    }

    // ---------------------------------------------------------------------------------------------
    // JUnit Jupiter: register dev.rewind.junit.RewindExtension on the engine's root extension registry.
    // ---------------------------------------------------------------------------------------------

    /**
     * Injected before {@code MutableExtensionRegistry.createRegistryWithDefaultExtensions} returns.
     * {@code registerExtension(Class)} de-duplicates against extensions that were already registered
     * (auto-detected via {@code rewind-junit.jar} or declared with {@code @ExtendWith}).
     */
    public static void onJupiterRegistryCreated(Object registry) {
        if (registry == null || RewindScheduler.current() != null || !isActivationRequested()) {
            return;
        }
        try {
            ClassLoader cl = loaderOf(registry);
            Class<?> extension = loadIntegrationClass("dev.rewind.junit.RewindExtension", cl);
            Class<?> extensionApi = Class.forName("org.junit.jupiter.api.extension.Extension", false, cl);
            if (!extensionApi.isAssignableFrom(extension)) {
                throw new IllegalStateException(
                        "dev.rewind.junit.RewindExtension is not loadable from the Jupiter class loader");
            }
            Method register = findMethod(registry.getClass(), "registerExtension", Class.class);
            if (register == null) {
                throw new NoSuchMethodException("MutableExtensionRegistry.registerExtension(Class)");
            }
            register.setAccessible(true);
            register.invoke(registry, extension);
            recordIntegration("jupiter", "registered");
        } catch (Throwable t) {
            recordIntegration("jupiter", "unavailable: " + t);
            System.err.println("[rewind] WARNING: could not register the Rewind Jupiter extension; Jupiter tests"
                    + " will run outside Rewind sessions: " + t);
        }
    }

    // ---------------------------------------------------------------------------------------------
    // TestNG: add dev.rewind.testng.RewindTestNGListener when TestNG.run() starts.
    // ---------------------------------------------------------------------------------------------

    /** Injected at the start of {@code org.testng.TestNG.run()}. */
    public static void onTestNGRunEnter(Object testng) {
        if (testng == null || RewindScheduler.current() != null || !isActivationRequested()) {
            return;
        }
        try {
            ClassLoader cl = loaderOf(testng);
            Class<?> listener = loadIntegrationClass("dev.rewind.testng.RewindTestNGListener", cl);
            Class<?> listenerApi = Class.forName("org.testng.ITestNGListener", false, cl);
            if (!listenerApi.isAssignableFrom(listener)) {
                throw new IllegalStateException(
                        "dev.rewind.testng.RewindTestNGListener is not loadable from the TestNG class loader");
            }
            if (holdsInstanceOf(testng, listener)) {
                // Already added by the launcher (Gradle plugin TestNGOptions.listeners, RewindRunner). A second
                // instance would split state: TestNG 7 keeps the first IInvokedMethodListener per class but the last
                // IHookable, so multi-seed runs would never start a session.
                recordIntegration("testng", "already-registered");
                return;
            }
            Method add = findMethod(testng.getClass(), "addListener", listenerApi);
            if (add == null) {
                add = findMethod(testng.getClass(), "addListener", Object.class);
            }
            if (add == null) {
                throw new NoSuchMethodException("TestNG.addListener(ITestNGListener)");
            }
            add.setAccessible(true);
            add.invoke(testng, listener.getConstructor().newInstance());
            recordIntegration("testng", "registered");
        } catch (Throwable t) {
            recordIntegration("testng", "unavailable: " + t);
            System.err.println("[rewind] WARNING: could not register the Rewind TestNG listener; TestNG tests"
                    + " will run outside Rewind sessions: " + t);
        }
    }

    /** Whether any field of {@code owner} (or a collection/map in one) holds an instance of {@code type}. */
    private static boolean holdsInstanceOf(Object owner, Class<?> type) {
        for (Class<?> c = owner.getClass(); c != null && c != Object.class; c = c.getSuperclass()) {
            for (java.lang.reflect.Field f : c.getDeclaredFields()) {
                if (java.lang.reflect.Modifier.isStatic(f.getModifiers()) || f.getType().isPrimitive()) {
                    continue;
                }
                Object v;
                try {
                    f.setAccessible(true);
                    v = f.get(owner);
                } catch (Throwable ignored) {
                    continue;
                }
                if (type.isInstance(v)) {
                    return true;
                }
                Iterable<?> items = v instanceof Map ? ((Map<?, ?>) v).values()
                        : v instanceof Iterable ? (Iterable<?>) v : null;
                if (items != null) {
                    try {
                        for (Object item : items) {
                            if (type.isInstance(item)) {
                                return true;
                            }
                        }
                    } catch (Throwable ignored) {
                    }
                }
            }
        }
        return false;
    }

    private static ClassLoader loaderOf(Object o) {
        ClassLoader cl = o.getClass().getClassLoader();
        return cl != null ? cl : ClassLoader.getSystemClassLoader();
    }

    private static Class<?> loadIntegrationClass(String name, ClassLoader cl) throws ClassNotFoundException {
        try {
            return Class.forName(name, true, cl);
        } catch (ClassNotFoundException e) {
            return Class.forName(name, true, ClassLoader.getSystemClassLoader());
        }
    }

    private static Method findMethod(Class<?> type, String name, Class<?> param) {
        for (Class<?> c = type; c != null; c = c.getSuperclass()) {
            try {
                return c.getDeclaredMethod(name, param);
            } catch (NoSuchMethodException ignored) {
            }
        }
        return null;
    }

    // ---------------------------------------------------------------------------------------------
    // Per-process session report (handshake for rewind bazel-wrap).
    // ---------------------------------------------------------------------------------------------

    /** Registers a JVM-exit writer for {@code -Drewind.sessionReport=<path>}; no-op when unset. */
    public static void installReportOnExitIfRequested() {
        final String raw = System.getProperty(REPORT_PROPERTY);
        if (raw == null || raw.trim().isEmpty() || !REPORT_HOOK_INSTALLED.compareAndSet(false, true)) {
            return;
        }
        final Path path = Paths.get(raw.trim());
        try {
            writeReport(path);
        } catch (Throwable ignored) {
            // Best effort: an early report proves the agent loaded even if shutdown hooks never run.
        }
        try {
            Thread reportHook = new Thread(new Runnable() {
                @Override
                public void run() {
                    try {
                        writeReport(path);
                    } catch (Throwable ignored) {
                    }
                }
            }, "rewind-session-report");
            RewindScheduler.registerRuntimeInternalThread(reportHook);
            Runtime.getRuntime().addShutdownHook(reportHook);
        } catch (Throwable ignored) {
        }
    }

    public static void writeReport(Path path) throws IOException {
        Path parent = path.toAbsolutePath().getParent();
        if (parent != null) {
            Files.createDirectories(parent);
        }
        Path tmp = path.resolveSibling(path.getFileName() + ".tmp");
        Files.write(tmp, toJson().getBytes(StandardCharsets.UTF_8));
        try {
            Files.move(tmp, path, StandardCopyOption.REPLACE_EXISTING, StandardCopyOption.ATOMIC_MOVE);
        } catch (IOException e) {
            Files.move(tmp, path, StandardCopyOption.REPLACE_EXISTING);
        }
    }

    public static String toJson() {
        StringBuilder sb = new StringBuilder(256);
        sb.append("{\"schema\":\"").append(REPORT_SCHEMA).append('"');
        sb.append(",\"activationRequested\":").append(isActivationRequested());
        sb.append(",\"sessionsStarted\":").append(SESSIONS_STARTED.get());
        sb.append(",\"sessionsEnded\":").append(SESSIONS_ENDED.get());
        sb.append(",\"statusCounts\":{");
        synchronized (STATUS_COUNTS) {
            boolean first = true;
            for (Map.Entry<String, Long> e : STATUS_COUNTS.entrySet()) {
                if (!first) {
                    sb.append(',');
                }
                first = false;
                appendString(sb, e.getKey());
                sb.append(':').append(e.getValue());
            }
        }
        sb.append("},\"unmanagedTestStarts\":").append(UNMANAGED_TEST_STARTS.get());
        sb.append(",\"unmanagedTests\":[");
        synchronized (UNMANAGED_SAMPLES) {
            for (int i = 0; i < UNMANAGED_SAMPLES.size(); i++) {
                if (i > 0) {
                    sb.append(',');
                }
                appendString(sb, UNMANAGED_SAMPLES.get(i));
            }
        }
        sb.append("],\"integrations\":{");
        synchronized (INTEGRATIONS) {
            boolean first = true;
            for (Map.Entry<String, String> e : INTEGRATIONS.entrySet()) {
                if (!first) {
                    sb.append(',');
                }
                first = false;
                appendString(sb, e.getKey());
                sb.append(':');
                appendString(sb, e.getValue());
            }
        }
        sb.append("}}\n");
        return sb.toString();
    }

    private static void appendString(StringBuilder sb, String s) {
        sb.append('"');
        for (int i = 0; i < s.length(); i++) {
            char c = s.charAt(i);
            switch (c) {
                case '"':
                    sb.append("\\\"");
                    break;
                case '\\':
                    sb.append("\\\\");
                    break;
                case '\n':
                    sb.append("\\n");
                    break;
                case '\r':
                    sb.append("\\r");
                    break;
                case '\t':
                    sb.append("\\t");
                    break;
                default:
                    if (c < 0x20) {
                        sb.append(String.format("\\u%04x", (int) c));
                    } else {
                        sb.append(c);
                    }
            }
        }
        sb.append('"');
    }
}
