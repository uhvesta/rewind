package dev.rewind.junit;

import dev.rewind.rt.RewindProfileRecorder;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import dev.rewind.rt.RewindSyncSketchRecorder;
import org.junit.jupiter.api.extension.AfterEachCallback;
import org.junit.jupiter.api.extension.BeforeEachCallback;
import org.junit.jupiter.api.extension.ExtensionContext;
import org.junit.jupiter.api.extension.InvocationInterceptor;
import org.junit.jupiter.api.extension.LifecycleMethodExecutionExceptionHandler;
import org.junit.jupiter.api.extension.ReflectiveInvocationContext;
import org.junit.jupiter.api.extension.TestExecutionExceptionHandler;
import org.opentest4j.TestAbortedException;

import java.lang.reflect.AccessibleObject;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.nio.file.Paths;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;

/**
 * JUnit 5 auto-discovered Extension (via META-INF/services) that wraps each test
 * in one or more deterministic RewindScheduler sessions when -Drewind.active=true is set.
 */
public final class RewindExtension implements
        BeforeEachCallback,
        AfterEachCallback,
        TestExecutionExceptionHandler,
        LifecycleMethodExecutionExceptionHandler,
        InvocationInterceptor {

    private static final ExtensionContext.Namespace NS = ExtensionContext.Namespace.create(RewindExtension.class);
    private static final String KEY_SCHEDULER = "scheduler";
    private static final String KEY_FAILURE = "failure";
    private static final String KEY_MULTI_SEED = "multiSeed";

    private static boolean isRewindEnabled() {
        return dev.rewind.rt.RewindAutoSession.isActivationRequested();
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

    private static SessionConfig buildSessionConfig(ExtensionContext context, long seed) {
        SessionConfig cfg = new SessionConfig();
        RewindScheduler.applySystemProperties(cfg);
        cfg.mode = Mode.RUN;
        cfg.seed = seed;

        String storeDir = System.getProperty("rewind.storeDir", System.getenv("REWIND_STORE_DIR"));
        if (!isBlank(storeDir)) {
            String testSlug = buildTestSlug(context, cfg.seed);
            cfg.runDir = Paths.get(storeDir).resolve(testSlug).toAbsolutePath();
            cfg.runId = testSlug;
        }
        return cfg;
    }

    private static String resolveTestClassName(ExtensionContext context) {
        if (context == null) {
            return null;
        }
        java.util.Optional<Class<?>> opt = context.getTestClass();
        if (opt != null && opt.isPresent()) {
            return opt.get().getName();
        }
        try {
            Class<?> required = context.getRequiredTestClass();
            return required != null ? required.getName() : null;
        } catch (RuntimeException ignored) {
            return null;
        }
    }

    private static String resolveTestMethodName(ExtensionContext context) {
        if (context == null) {
            return null;
        }
        java.util.Optional<Method> opt = context.getTestMethod();
        if (opt != null && opt.isPresent()) {
            return opt.get().getName();
        }
        try {
            Method required = context.getRequiredTestMethod();
            return required != null ? required.getName() : null;
        } catch (RuntimeException ignored) {
            return null;
        }
    }

    private static String buildTestSlug(ExtensionContext context, long seed) {
        String className = resolveTestClassName(context);
        if (isBlank(className)) {
            className = "unknown";
        }
        String methodName = resolveTestMethodName(context);
        if (isBlank(methodName)) {
            methodName = sanitizeSlugPart(context != null ? context.getDisplayName() : null);
        }
        String base = className + "_" + methodName;
        String uniqueId = context != null ? context.getUniqueId() : null;
        if (!isBlank(uniqueId) && !isPlainUnparameterizedMethodUniqueId(uniqueId, className, methodName)) {
            base = base + "_u" + shortStableUniqueIdHash(uniqueId);
        }
        return base + "_seed" + Long.toUnsignedString(seed);
    }

    private static boolean isPlainUnparameterizedMethodUniqueId(String uniqueId, String className, String methodName) {
        String prefix = "/[class:" + className + "]/[method:" + methodName + "(";
        int idx = uniqueId.lastIndexOf(prefix);
        if (idx < 0 || !uniqueId.endsWith(")]")) {
            return false;
        }
        int paramsStart = idx + prefix.length();
        int paramsEnd = uniqueId.length() - 2;
        if (paramsEnd < paramsStart) {
            return false;
        }
        String params = uniqueId.substring(paramsStart, paramsEnd);
        return params.indexOf('/') < 0
                && params.indexOf('[') < 0
                && params.indexOf(']') < 0
                && uniqueId.indexOf("[test-template") < 0
                && uniqueId.indexOf("[dynamic-test") < 0;
    }

    private static String sanitizeSlugPart(String raw) {
        if (isBlank(raw)) {
            return "unknown";
        }
        StringBuilder sb = new StringBuilder(Math.min(raw.length(), 48));
        for (int i = 0; i < raw.length() && sb.length() < 48; i++) {
            char c = raw.charAt(i);
            if ((c >= 'a' && c <= 'z')
                    || (c >= 'A' && c <= 'Z')
                    || (c >= '0' && c <= '9')
                    || c == '.'
                    || c == '_'
                    || c == '-') {
                sb.append(c);
            } else {
                sb.append('_');
            }
        }
        return sb.length() > 0 ? sb.toString() : "unknown";
    }

    private static String shortStableUniqueIdHash(String uniqueId) {
        try {
            MessageDigest md = MessageDigest.getInstance("SHA-256");
            byte[] digest = md.digest(uniqueId.getBytes(StandardCharsets.UTF_8));
            StringBuilder hex = new StringBuilder(16);
            for (int i = 0; i < 8; i++) {
                int v = digest[i] & 0xFF;
                if (v < 0x10) {
                    hex.append('0');
                }
                hex.append(Integer.toHexString(v));
            }
            return hex.toString();
        } catch (NoSuchAlgorithmException e) {
            return Long.toHexString(uniqueId.hashCode() & 0xFFFFFFFFL);
        }
    }

    @Override
    public void beforeEach(ExtensionContext context) throws Exception {
        if (!isRewindEnabled() || RewindScheduler.current() != null) {
            return;
        }
        ExtensionContext.Store store = context.getStore(NS);
        long seeds = parseSeedsCount();
        if (seeds > 1L) {
            store.put(KEY_MULTI_SEED, Boolean.TRUE);
            return;
        }
        SessionConfig cfg = buildSessionConfig(context, parseBaseSeed());
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        store.put(KEY_SCHEDULER, sched);
    }

    @Override
    public void interceptTestMethod(
            Invocation<Void> invocation,
            ReflectiveInvocationContext<Method> invocationContext,
            ExtensionContext extensionContext
    ) throws Throwable {
        interceptWithMultiSeed(invocation, invocationContext, extensionContext);
    }

    @Override
    public void interceptTestTemplateMethod(
            Invocation<Void> invocation,
            ReflectiveInvocationContext<Method> invocationContext,
            ExtensionContext extensionContext
    ) throws Throwable {
        interceptWithMultiSeed(invocation, invocationContext, extensionContext);
    }

    private void interceptWithMultiSeed(
            Invocation<Void> invocation,
            ReflectiveInvocationContext<Method> invocationContext,
            ExtensionContext context
    ) throws Throwable {
        long seeds = parseSeedsCount();
        ExtensionContext.Store store = context.getStore(NS);
        if (!isRewindEnabled()
                || seeds <= 1L
                || store.get(KEY_SCHEDULER) != null
                || RewindScheduler.current() != null) {
            invocation.proceed();
            return;
        }

        long baseSeed = parseBaseSeed();
        String testId = resolveContextTarget(context);
        long executedSeeds = 0L;
        for (long i = 0L; i < seeds; i++) {
            long curSeed = baseSeed + i;
            executedSeeds = i + 1L;
            SessionConfig cfg = buildSessionConfig(context, curSeed);
            RewindScheduler sched = RewindScheduler.startSession(cfg);
            Throwable iterFailure = null;
            boolean aborted = false;
            SessionResult result;
            try {
                if (i == 0L || invocationContext == null || invocationContext.getExecutable() == null) {
                    invocation.proceed();
                } else {
                    invokeReflectively(invocationContext);
                }
            } catch (Throwable t) {
                if (t instanceof TestAbortedException) {
                    aborted = true;
                    throw t;
                }
                iterFailure = t;
            } finally {
                result = sched.endSession(aborted ? null : iterFailure);
            }

            if (iterFailure != null || !"pass".equals(result.status)) {
                printMultiSeedFailure(testId, curSeed, result);
                throw iterFailure != null ? iterFailure : buildSessionFailureThrowable(result, curSeed);
            }
        }
        System.out.println("[rewind] " + testId + " status=pass seeds=" + executedSeeds + "/" + seeds);
    }

    private static void tryMakeAccessible(AccessibleObject member) {
        try {
            member.setAccessible(true);
        } catch (RuntimeException ignored) {
            // Preserve access to public exported members when JDK 9+ module encapsulation blocks setAccessible.
        }
    }

    private static void invokeReflectively(ReflectiveInvocationContext<Method> invocationContext) throws Throwable {
        Method exec = invocationContext.getExecutable();
        tryMakeAccessible(exec);
        Object target = invocationContext.getTarget().orElse(null);
        Object[] args = invocationContext.getArguments().toArray();
        try {
            exec.invoke(target, args);
        } catch (InvocationTargetException ite) {
            Throwable cause = ite.getCause();
            throw cause != null ? cause : ite;
        }
    }

    @Override
    public void handleBeforeAllMethodExecutionException(ExtensionContext context, Throwable throwable) throws Throwable {
        forwardProfileFailureIfActive(context, throwable);
        throw throwable;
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

    @Override
    public void handleAfterAllMethodExecutionException(ExtensionContext context, Throwable throwable) throws Throwable {
        forwardProfileFailureIfActive(context, throwable);
        throw throwable;
    }

    private static void recordFailure(ExtensionContext context, Throwable throwable) {
        if (!isRewindEnabled()) {
            forwardProfileFailureIfActive(context, throwable);
            return;
        }
        ExtensionContext.Store store = context.getStore(NS);
        if (store.get(KEY_FAILURE, Throwable.class) == null) {
            store.put(KEY_FAILURE, throwable);
        }
    }

    private static void forwardProfileFailureIfActive(ExtensionContext context, Throwable throwable) {
        if (isRewindEnabled() || throwable instanceof TestAbortedException) {
            return;
        }
        boolean profileOn = RewindProfileRecorder.isEnabled();
        boolean sketchOn = RewindSyncSketchRecorder.isEnabled();
        if (!profileOn && !sketchOn) {
            return;
        }
        try {
            String target = resolveContextTarget(context);
            if (profileOn) {
                RewindProfileRecorder.markFailure(target, throwable);
            }
            if (sketchOn) {
                RewindSyncSketchRecorder.markFailure(target, throwable);
            }
        } catch (Throwable ignored) {
        }
    }

    private static String resolveContextTarget(ExtensionContext context) {
        if (context == null) {
            return null;
        }
        String cls = resolveTestClassName(context);
        String m = resolveTestMethodName(context);
        if (cls != null && m != null) {
            return cls + "#" + m;
        }
        if (cls != null) {
            return cls;
        }
        return context.getDisplayName();
    }

    @Override
    public void afterEach(ExtensionContext context) {
        ExtensionContext.Store store = context.getStore(NS);
        RewindScheduler sched = store.remove(KEY_SCHEDULER, RewindScheduler.class);
        Throwable failure = store.remove(KEY_FAILURE, Throwable.class);
        store.remove(KEY_MULTI_SEED);
        if (sched == null) {
            return;
        }
        boolean assumptionAborted = failure instanceof TestAbortedException;
        SessionResult result = sched.endSession(assumptionAborted ? null : failure);
        String testId = resolveContextTarget(context);
        printSummary(testId, result);
        if (failure == null && !"pass".equals(result.status)) {
            throw buildSessionFailureThrowable(result, sched.getConfig().seed);
        }
    }

    private static AssertionError buildSessionFailureThrowable(SessionResult result, Long failingSeed) {
        String seedSuffix = failingSeed != null ? (" (seed=" + Long.toUnsignedString(failingSeed) + ")") : "";
        if (result.failure != null) {
            String detail = !isBlank(result.failure.message)
                    ? result.failure.message
                    : result.status;
            return new AssertionError("[rewind:" + result.failure.kind + "]" + seedSuffix + " " + detail);
        }
        return new AssertionError("[rewind] Session failed with status=" + result.status + seedSuffix);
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

    private static void appendRunDirLinks(StringBuilder msg, SessionResult result) {
        if (result.runDir != null) {
            msg.append(" events=file://").append(result.runDir.resolve("events.jsonl").toAbsolutePath())
                    .append(" schedule=file://").append(result.runDir.resolve("schedule.bin").toAbsolutePath());
        }
    }
}
