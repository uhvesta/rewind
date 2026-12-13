package dev.rewind.agent;

import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindStaticMutationTracker;
import dev.rewind.rt.SplitMix64;
import dev.rewind.rt.StateSnapshot;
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
import org.junit.runner.manipulation.Sorter;
import org.junit.runner.notification.Failure;
import org.junit.runner.notification.RunListener;
import org.junit.runners.BlockJUnit4ClassRunner;
import org.junit.runners.JUnit4;
import org.junit.runners.model.FrameworkMethod;
import org.junit.runners.model.InitializationError;
import org.junit.runners.model.Statement;

import java.lang.reflect.Method;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Comparator;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;

/**
 * Executes JUnit 4 targets (including @Before/@After, @BeforeClass/@AfterClass,
 * @Rule/@ClassRule, @Test(expected=...), and @RunWith) inside RewindRunner.
 * Strips JUnit's Timeout wrapper so test bodies execute on the Rewind-managed T0 thread.
 */
final class JUnit4Invoker {
    private JUnit4Invoker() {}

    static boolean tryRun(Class<?> clazz, String methodName) throws Throwable {
        return tryRun(clazz, methodName, null, false);
    }

    static boolean tryRun(Class<?> clazz, String methodName, Long testOrderSeed, boolean checkStateLeak)
            throws Throwable {
        if (clazz.isAnnotationPresent(Ignore.class)) {
            TestRunCounts.skipped();
            return true;
        }
        if (testOrderSeed != null) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.recordTestOrderShuffle(testOrderSeed);
            }
        }
        RunWith runWith = clazz.getAnnotation(RunWith.class);
        if (runWith != null) {
            Class<? extends Runner> runnerCls = runWith.value();
            if (runnerCls != BlockJUnit4ClassRunner.class && runnerCls != JUnit4.class) {
                Request request = (methodName == null)
                        ? Request.aClass(clazz)
                        : Request.method(clazz, methodName);
                if (testOrderSeed != null) {
                    Runner customRunner = request.getRunner();
                    request = request.sortWith(buildShuffledComparator(customRunner.getDescription(), testOrderSeed));
                }
                return executeRequest(request, checkStateLeak);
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

        if (testOrderSeed != null) {
            runner.sort(new Sorter(buildShuffledComparator(runner.getDescription(), testOrderSeed)));
        }

        return executeRequest(Request.runner(runner), checkStateLeak);
    }

    private static Comparator<Description> buildShuffledComparator(Description root, long seed) {
        List<String> names = new ArrayList<>();
        collectTestDisplayNames(root, names);
        Collections.sort(names);
        SplitMix64 rng = new SplitMix64(seed ^ 0x524557494E44544FL);
        for (int i = names.size() - 1; i > 0; i--) {
            int j = rng.nextIntBound(i + 1);
            Collections.swap(names, i, j);
        }
        Map<String, Integer> rank = new HashMap<>(names.size() * 2);
        for (int i = 0; i < names.size(); i++) {
            rank.putIfAbsent(names.get(i), i);
        }
        return (a, b) -> {
            int c = Integer.compare(
                    rank.getOrDefault(a.getDisplayName(), Integer.MAX_VALUE),
                    rank.getOrDefault(b.getDisplayName(), Integer.MAX_VALUE));
            if (c != 0) {
                return c;
            }
            return a.getDisplayName().compareTo(b.getDisplayName());
        };
    }

    private static void collectTestDisplayNames(Description desc, List<String> out) {
        if (desc == null) return;
        if (desc.isTest()) {
            out.add(desc.getDisplayName());
            return;
        }
        for (Description child : desc.getChildren()) {
            collectTestDisplayNames(child, out);
        }
    }

    private static boolean executeRequest(Request request, boolean checkStateLeak) throws Throwable {
        JUnitCore core = new JUnitCore();
        AtomicReference<Throwable> leakFailure = new AtomicReference<>();
        AtomicBoolean targetStarted = new AtomicBoolean(false);
        Map<Description, StateSnapshot> snapshots = checkStateLeak ? new ConcurrentHashMap<>() : null;
        Map<Description, RewindStaticMutationTracker.Snapshot> staticSnapshots = new ConcurrentHashMap<>();
        Set<Description> failedDescs = ConcurrentHashMap.newKeySet();
        Set<Description> assumptionFailedDescs = ConcurrentHashMap.newKeySet();
        core.addListener(new RunListener() {
            @Override
            public void testStarted(Description description) {
                if (description.isTest()) {
                    String testId = resolveTestId(description);
                    RewindScheduler sched = RewindScheduler.current();
                    if (sched != null) {
                        if (targetStarted.compareAndSet(false, true)) {
                            String targetName = sched.getTargetName();
                            sched.markTargetStart(targetName != null ? targetName : testId, "junit4");
                        }
                        sched.setCurrentTestId(testId);
                        if (RewindScheduler.isCheckStaticMutationActive()) {
                            RewindStaticMutationTracker.Snapshot snap = RewindStaticMutationTracker.captureSnapshot();
                            if (sched.getSessionStaticSnapshot() == null) {
                                sched.setSessionStaticSnapshot(snap);
                            }
                            staticSnapshots.put(description, snap);
                        }
                    }
                    if (snapshots != null) {
                        snapshots.put(description, StateSnapshot.capture());
                    }
                }
            }

            @Override
            public void testFailure(Failure failure) {
                if (failure != null) {
                    if (failure.getDescription() != null) {
                        failedDescs.add(failure.getDescription());
                    }
                    Throwable err = failure.getException();
                    RewindScheduler sched = RewindScheduler.current();
                    if (sched != null && RewindScheduler.isAssertionThrowable(err)) {
                        String testId = failure.getDescription() != null
                                ? resolveTestId(failure.getDescription())
                                : "";
                        sched.markAssertionEntry(testId, err);
                    }
                }
            }

            @Override
            public void testAssumptionFailure(Failure failure) {
                if (failure != null && failure.getDescription() != null) {
                    assumptionFailedDescs.add(failure.getDescription());
                }
            }

            @Override
            public void testIgnored(Description description) {
                if (description != null && description.isTest()) {
                    TestRunCounts.skipped();
                }
            }

            @Override
            public void testFinished(Description description) {
                if (description != null && description.isTest()) {
                    if (assumptionFailedDescs.contains(description)) {
                        TestRunCounts.skipped();
                    } else {
                        TestRunCounts.executed();
                    }
                }
                if (description != null && description.isTest()
                        && !failedDescs.contains(description)
                        && !assumptionFailedDescs.contains(description)) {
                    RewindScheduler sched = RewindScheduler.current();
                    if (sched != null) {
                        sched.markAssertionEntry(resolveTestId(description), null);
                    }
                }
                RewindStaticMutationTracker.Snapshot staticBefore = description.isTest()
                        ? staticSnapshots.remove(description)
                        : null;
                if (staticBefore != null && RewindScheduler.isCheckStaticMutationActive()) {
                    RewindScheduler sched = RewindScheduler.current();
                    if (sched != null) {
                        String testId = resolveTestId(description);
                        List<String> mutations = RewindStaticMutationTracker.diff(
                                staticBefore, RewindStaticMutationTracker.captureSnapshot(), testId);
                        if (!mutations.isEmpty()) {
                            sched.recordStaticMutation(testId, mutations);
                        }
                    }
                }
                StateSnapshot before = (snapshots != null && description.isTest()) ? snapshots.remove(description) : null;
                if (before != null) {
                    String diff = before.diff(StateSnapshot.capture());
                    if (diff != null) {
                        RewindScheduler sched = RewindScheduler.current();
                        if (sched != null) {
                            sched.recordStateLeak(description.getDisplayName(), diff);
                        }
                        if (!failedDescs.contains(description)) {
                            leakFailure.compareAndSet(null, new AssertionError(
                                    "State leak detected after " + description.getDisplayName() + ": " + diff));
                        }
                    }
                }
            }
        });
        boolean ok = false;
        try {
            Result result = core.run(request);
            if (result.getFailureCount() > 0) {
                throw result.getFailures().get(0).getException();
            }
            if (leakFailure.get() != null) {
                throw leakFailure.get();
            }
            ok = true;
            return result.getRunCount() > 0 || result.getIgnoreCount() > 0;
        } finally {
            if (targetStarted.get()) {
                RewindScheduler sched = RewindScheduler.current();
                if (sched != null) {
                    sched.markTargetEnd(sched.getTargetName(), ok);
                }
            }
        }
    }

    private static String resolveTestId(Description description) {
        if (description.getClassName() != null && description.getMethodName() != null) {
            return description.getClassName() + "#" + description.getMethodName();
        }
        return description.getDisplayName();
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
