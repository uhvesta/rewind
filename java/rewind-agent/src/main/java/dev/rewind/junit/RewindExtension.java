package dev.rewind.junit;

import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import dev.rewind.rt.RewindScheduler.Strategy;
import org.junit.jupiter.api.extension.AfterEachCallback;
import org.junit.jupiter.api.extension.BeforeEachCallback;
import org.junit.jupiter.api.extension.ExtensionContext;
import org.junit.jupiter.api.extension.LifecycleMethodExecutionExceptionHandler;
import org.junit.jupiter.api.extension.TestExecutionExceptionHandler;

import java.nio.file.Path;

/**
 * JUnit 5 auto-discovered Extension (via META-INF/services) that wraps each test
 * in a deterministic RewindScheduler session when -Drewind.active=true is set.
 */
public final class RewindExtension implements
        BeforeEachCallback,
        AfterEachCallback,
        TestExecutionExceptionHandler,
        LifecycleMethodExecutionExceptionHandler {

    private static final ExtensionContext.Namespace NS = ExtensionContext.Namespace.create(RewindExtension.class);
    private static final String KEY_SCHEDULER = "scheduler";
    private static final String KEY_FAILURE = "failure";

    private static boolean isRewindEnabled() {
        if (Boolean.parseBoolean(System.getProperty("rewind.active", "false"))) {
            return true;
        }
        String env = System.getenv("REWIND_ACTIVE");
        return "true".equalsIgnoreCase(env) || "1".equals(env);
    }

    @Override
    public void beforeEach(ExtensionContext context) throws Exception {
        if (!isRewindEnabled()) {
            return;
        }
        SessionConfig cfg = new SessionConfig();
        cfg.mode = Mode.RUN;
        String strat = System.getProperty("rewind.strategy", System.getenv().getOrDefault("REWIND_STRATEGY", "pct"));
        cfg.strategy = "random".equalsIgnoreCase(strat) ? Strategy.RANDOM : Strategy.PCT;
        cfg.seed = Long.parseUnsignedLong(System.getProperty("rewind.seed", System.getenv().getOrDefault("REWIND_SEED", "0")));
        cfg.depth = Integer.parseInt(System.getProperty("rewind.depth", System.getenv().getOrDefault("REWIND_DEPTH", "3")));
        cfg.maxSteps = Long.parseLong(System.getProperty("rewind.maxSteps", "100000"));
        cfg.timeoutVirtualNs = Long.parseLong(System.getProperty("rewind.timeoutVirtualMs", "30000")) * 1_000_000L;
        cfg.unmanagedBlockMs = Long.parseLong(System.getProperty("rewind.unmanagedBlockMs",
                System.getenv().getOrDefault("REWIND_UNMANAGED_BLOCK_MS", "2000")));

        cfg.clockChaos = Boolean.parseBoolean(System.getProperty("rewind.clockChaos", "false"));
        String clockPreset = System.getProperty("rewind.clockEpochPreset");
        if (clockPreset != null && !clockPreset.isBlank()) {
            cfg.clockEpochPreset = clockPreset.trim();
        }
        cfg.listdirShuffle = Boolean.parseBoolean(System.getProperty("rewind.listdirShuffle", "false"));
        cfg.hermeticFs = Boolean.parseBoolean(System.getProperty("rewind.hermeticFs", "false"));
        cfg.failOnUnhermeticFs = Boolean.parseBoolean(System.getProperty("rewind.failOnUnhermeticFs", "false"));
        cfg.gcChaos = Boolean.parseBoolean(System.getProperty("rewind.gcChaos", "false"));
        cfg.checkStateLeak = Boolean.parseBoolean(System.getProperty("rewind.checkStateLeak", "false"));
        cfg.detectSubprocess = Boolean.parseBoolean(System.getProperty("rewind.detectSubprocess", "false"));
        String testOrderSeedProp = System.getProperty("rewind.testOrderSeed");
        if (testOrderSeedProp != null && !testOrderSeedProp.isBlank()) {
            cfg.testOrderSeed = Long.parseUnsignedLong(testOrderSeedProp.trim());
        }
        String projectRootProp = System.getProperty("rewind.projectRoot");
        if (projectRootProp != null && !projectRootProp.isBlank()) {
            cfg.projectRoot = Path.of(projectRootProp.trim());
        }

        String storeDir = System.getProperty("rewind.storeDir", System.getenv("REWIND_STORE_DIR"));
        if (storeDir != null && !storeDir.isBlank()) {
            String testSlug = context.getRequiredTestClass().getName() + "_" + context.getRequiredTestMethod().getName()
                    + "_seed" + Long.toUnsignedString(cfg.seed);
            cfg.runDir = Path.of(storeDir).resolve(testSlug).toAbsolutePath();
            cfg.runId = testSlug;
        }

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        ExtensionContext.Store store = context.getStore(NS);
        store.put(KEY_SCHEDULER, sched);
    }

    @Override
    public void handleBeforeEachMethodExecutionException(ExtensionContext context, Throwable throwable) throws Throwable {
        recordFailure(context, throwable);
        throw throwable;
    }

    @Override
    public void handleTestExecutionException(ExtensionContext context, Throwable throwable) throws Throwable {
        recordFailure(context, throwable);
        throw throwable;
    }

    @Override
    public void handleAfterEachMethodExecutionException(ExtensionContext context, Throwable throwable) throws Throwable {
        recordFailure(context, throwable);
        throw throwable;
    }

    private static void recordFailure(ExtensionContext context, Throwable throwable) {
        ExtensionContext.Store store = context.getStore(NS);
        if (store.get(KEY_FAILURE, Throwable.class) == null) {
            store.put(KEY_FAILURE, throwable);
        }
    }

    @Override
    public void afterEach(ExtensionContext context) {
        ExtensionContext.Store store = context.getStore(NS);
        RewindScheduler sched = store.remove(KEY_SCHEDULER, RewindScheduler.class);
        Throwable failure = store.remove(KEY_FAILURE, Throwable.class);
        if (sched == null) {
            return;
        }
        SessionResult result = sched.endSession(failure);
        String testId = context.getRequiredTestClass().getName() + "#" + context.getRequiredTestMethod().getName();
        StringBuilder msg = new StringBuilder();
        msg.append("[rewind] ").append(testId)
                .append(" status=").append(result.status)
                .append(" steps=").append(result.steps);
        if (result.runDir != null) {
            msg.append(" events=file://").append(result.runDir.resolve("events.jsonl").toAbsolutePath())
                    .append(" schedule=file://").append(result.runDir.resolve("schedule.bin").toAbsolutePath());
        }
        System.out.println(msg);
    }
}
