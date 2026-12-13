package dev.rewind.junit4;

import dev.rewind.rt.RewindProfileRecorder;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import dev.rewind.rt.RewindSyncSketchRecorder;
import org.junit.AssumptionViolatedException;
import org.junit.rules.TestRule;
import org.junit.runner.Description;
import org.junit.runners.model.Statement;

import java.nio.file.Paths;

/**
 * JUnit 4 {@link TestRule} that wraps each test method in one or more deterministic
 * {@link RewindScheduler} sessions when {@code -Drewind.active=true} (or {@code REWIND_ACTIVE})
 * is set and no outer Rewind session is already active.
 */
public final class RewindJUnit4Rule implements TestRule {

    public RewindJUnit4Rule() {
    }

    /**
     * Reflective entry point used by {@code RewindHooks.wrapJUnit4StatementIfActive} so JUnit 4
     * tests run under {@code rewind bazel-wrap} or {@code -Drewind.active=true} automatically
     * execute inside deterministic {@link RewindScheduler} sessions without manual {@code @Rule}.
     */
    public static Object wrapStatement(Object base, Object description) {
        if (!(base instanceof Statement)) {
            return base;
        }
        Description desc = (description instanceof Description) ? (Description) description : null;
        return new RewindJUnit4Rule().apply((Statement) base, desc);
    }

    private static boolean isRewindEnabled() {
        if (Boolean.parseBoolean(System.getProperty("rewind.active", "false"))) {
            return true;
        }
        String env = System.getenv("REWIND_ACTIVE");
        return "true".equalsIgnoreCase(env) || "1".equals(env);
    }

    private static long parseSeedsCount() {
        String raw = System.getProperty("rewind.seeds",
                System.getenv().getOrDefault("REWIND_SEEDS", "1")).trim();
        if (raw.isEmpty()) {
            return 1L;
        }
        try {
            long parsed = Long.parseLong(raw);
            return parsed > 1L ? parsed : 1L;
        } catch (NumberFormatException ignored) {
            return 1L;
        }
    }

    private static long parseBaseSeed() {
        String raw = System.getProperty("rewind.seed",
                System.getenv().getOrDefault("REWIND_SEED", "0")).trim();
        if (raw.isEmpty()) {
            return 0L;
        }
        return Long.parseUnsignedLong(raw);
    }

    @Override
    public Statement apply(Statement base, Description description) {
        if (!isRewindEnabled()) {
            if (RewindProfileRecorder.isEnabled() || RewindSyncSketchRecorder.isEnabled()) {
                return new Statement() {
                    @Override
                    public void evaluate() throws Throwable {
                        try {
                            base.evaluate();
                        } catch (AssumptionViolatedException ave) {
                            throw ave;
                        } catch (Throwable t) {
                            forwardProfileFailure(description, t);
                            throw t;
                        }
                    }
                };
            }
            return base;
        }
        if (RewindScheduler.current() != null) {
            return base;
        }
        return new Statement() {
            @Override
            public void evaluate() throws Throwable {
                if (!isRewindEnabled() || RewindScheduler.current() != null) {
                    base.evaluate();
                    return;
                }
                executeWithRewind(base, description);
            }
        };
    }

    private static void forwardProfileFailure(Description description, Throwable t) {
        try {
            String target = resolveClassName(description) + "#" + resolveMethodName(description);
            if (RewindProfileRecorder.isEnabled()) {
                RewindProfileRecorder.markFailure(target, t);
            }
            if (RewindSyncSketchRecorder.isEnabled()) {
                RewindSyncSketchRecorder.markFailure(target, t);
            }
        } catch (Throwable ignored) {
        }
    }

    private static void executeWithRewind(Statement base, Description description) throws Throwable {
        String className = resolveClassName(description);
        String methodName = resolveMethodName(description);
        String testId = className + "#" + methodName;

        long baseSeed = parseBaseSeed();
        long seeds = parseSeedsCount();
        if (seeds <= 1L) {
            SessionConfig cfg = buildSessionConfig(className, methodName, baseSeed);
            RewindScheduler sched = RewindScheduler.startSession(cfg);
            Throwable failure = null;
            boolean assumptionViolated = false;
            SessionResult result;
            try {
                base.evaluate();
            } catch (AssumptionViolatedException ave) {
                assumptionViolated = true;
                throw ave;
            } catch (Throwable t) {
                failure = t;
                throw t;
            } finally {
                result = sched.endSession(assumptionViolated ? null : failure);
                printSummary(testId, result);
            }
            if (!"pass".equals(result.status)) {
                throw buildSessionFailureThrowable(result, null);
            }
            return;
        }

        long executedSeeds = 0L;
        for (long i = 0L; i < seeds; i++) {
            long curSeed = baseSeed + i;
            executedSeeds = i + 1L;
            SessionConfig cfg = buildSessionConfig(className, methodName, curSeed);
            RewindScheduler sched = RewindScheduler.startSession(cfg);
            Throwable iterFailure = null;
            boolean assumptionViolated = false;
            SessionResult result;
            try {
                base.evaluate();
            } catch (AssumptionViolatedException ave) {
                assumptionViolated = true;
                throw ave;
            } catch (Throwable t) {
                iterFailure = t;
            } finally {
                result = sched.endSession(assumptionViolated ? null : iterFailure);
            }

            if (iterFailure != null || !"pass".equals(result.status)) {
                printMultiSeedFailure(testId, curSeed, result);
                throw iterFailure != null ? iterFailure : buildSessionFailureThrowable(result, curSeed);
            }
        }
        System.out.println("[rewind] " + testId + " status=pass seeds=" + executedSeeds + "/" + seeds);
    }

    private static SessionConfig buildSessionConfig(String className, String methodName, long seed) {
        SessionConfig cfg = new SessionConfig();
        RewindScheduler.applySystemProperties(cfg);
        cfg.mode = Mode.RUN;
        cfg.seed = seed;

        String storeDir = System.getProperty("rewind.storeDir", System.getenv("REWIND_STORE_DIR"));
        if (!isBlank(storeDir)) {
            String testSlug = className + "_" + methodName + "_seed" + Long.toUnsignedString(cfg.seed);
            cfg.runDir = Paths.get(storeDir).resolve(testSlug).toAbsolutePath();
            cfg.runId = testSlug;
        }
        return cfg;
    }

    private static String resolveClassName(Description description) {
        if (description != null) {
            if (!isBlank(description.getClassName())) {
                return description.getClassName();
            }
            if (description.getTestClass() != null) {
                return description.getTestClass().getName();
            }
        }
        return "UnknownClass";
    }

    private static String resolveMethodName(Description description) {
        if (description != null && !isBlank(description.getMethodName())) {
            return description.getMethodName();
        }
        return "class";
    }

    private static Throwable buildSessionFailureThrowable(SessionResult result, Long failingSeed) {
        String seedSuffix = failingSeed != null ? (" (seed=" + Long.toUnsignedString(failingSeed) + ")") : "";
        if (result.failure != null) {
            String detail = !isBlank(result.failure.message)
                    ? result.failure.message
                    : result.status;
            return new AssertionError("[rewind:" + result.failure.kind + "]" + seedSuffix + " " + detail);
        }
        return new AssertionError("[rewind] Session failed with status=" + result.status + seedSuffix);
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

    private static void printSummary(String testId, SessionResult result) {
        StringBuilder msg = new StringBuilder();
        msg.append("[rewind] ").append(testId)
                .append(" status=").append(result.status)
                .append(" steps=").append(result.steps);
        appendRunDirLinks(msg, result);
        System.out.println(msg);
    }

    private static void printMultiSeedFailure(String testId, long seed, SessionResult result) {
        StringBuilder msg = new StringBuilder();
        msg.append("[rewind] FAIL ").append(testId)
                .append(" seed=").append(Long.toUnsignedString(seed))
                .append(" status=").append(result.status)
                .append(" steps=").append(result.steps);
        appendRunDirLinks(msg, result);
        System.out.println(msg);
    }

    private static void appendRunDirLinks(StringBuilder msg, SessionResult result) {
        if (result.runDir != null) {
            msg.append(" events=file://").append(result.runDir.resolve("events.jsonl").toAbsolutePath())
                    .append(" schedule=file://").append(result.runDir.resolve("schedule.bin").toAbsolutePath());
        }
    }
}
