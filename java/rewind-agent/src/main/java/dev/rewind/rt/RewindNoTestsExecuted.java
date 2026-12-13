package dev.rewind.rt;

/**
 * Thrown by the runner when a target executed zero tests (abstract/interface target, no discoverable
 * tests, framework flag mismatch, missing method, or every test skipped/disabled). The scheduler turns
 * it into the typed worker outcome {@code status=error}, {@code failure.kind=no_tests_executed},
 * {@code targetReached=false}, {@code validCompletion=false}: neither a pass nor a product failure.
 */
public class RewindNoTestsExecuted extends RuntimeException {
    private static final long serialVersionUID = 1L;

    public static final String FAILURE_KIND = "no_tests_executed";

    public RewindNoTestsExecuted(String message) {
        super(message);
    }
}
