package dev.rewind.agent;

import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.atomic.AtomicInteger;

/**
 * Per-target tally of tests that actually executed versus were skipped, fed by every framework
 * adapter. {@link RewindRunner#runTarget} uses it to refuse to report a target in which zero tests
 * ran as a pass. Counting only; it never emits scheduler events, so {@code eventHash} is unchanged.
 */
final class TestRunCounts {
    private static final AtomicInteger EXECUTED = new AtomicInteger();
    private static final AtomicInteger SKIPPED = new AtomicInteger();
    private static final List<String> NOTES = new ArrayList<>();

    private TestRunCounts() {}

    static void reset() {
        EXECUTED.set(0);
        SKIPPED.set(0);
        synchronized (NOTES) {
            NOTES.clear();
        }
    }

    /** A test body ran to a verdict (passed or failed). */
    static void executed() {
        EXECUTED.incrementAndGet();
    }

    /** A test was disabled, ignored, filtered at runtime, or aborted by an assumption. */
    static void skipped() {
        SKIPPED.incrementAndGet();
    }

    static int executedCount() {
        return EXECUTED.get();
    }

    static int skippedCount() {
        return SKIPPED.get();
    }

    /** Records why a target part contributed no tests (for the final no-tests message). */
    static void note(String reason) {
        synchronized (NOTES) {
            NOTES.add(reason);
        }
    }

    static String notes() {
        synchronized (NOTES) {
            return String.join("; ", NOTES);
        }
    }
}
