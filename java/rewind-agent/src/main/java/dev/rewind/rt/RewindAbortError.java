package dev.rewind.rt;

/**
 * Unchecked Error thrown to unwind aborted, deadlocked, timed-out, or unmanaged threads cleanly.
 */
public final class RewindAbortError extends Error {
    private final String failureKind;

    public RewindAbortError(String failureKind, String message) {
        super(message, null, true, false);
        this.failureKind = failureKind;
    }

    public String getFailureKind() {
        return failureKind;
    }
}
