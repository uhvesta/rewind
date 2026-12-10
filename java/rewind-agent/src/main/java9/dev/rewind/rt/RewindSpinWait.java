package dev.rewind.rt;

/**
 * Java 9+ MRJAR implementation delegating to {@link Thread#onSpinWait()}.
 */
public final class RewindSpinWait {

    private RewindSpinWait() {
    }

    public static void onSpinWait() {
        Thread.onSpinWait();
    }
}
