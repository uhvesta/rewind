package dev.rewind.rt;

/**
 * Java 8 fallback of the VarHandle helpers of {@link RewindVarHandles}; overridden in Java 9+ (META-INF/versions/9).
 * No VarHandle exists on Java 8, so nothing here is ever asked about a real handle.
 */
final class RewindVarHandleSupport {

    private RewindVarHandleSupport() {
    }

    /** Plain read of the handle's variable at {@code coords}, or {@link RewindScheduler#UNKNOWN_OLD_VALUE}. */
    static Object readPlain(Object vh, Object[] coords) {
        return RewindScheduler.UNKNOWN_OLD_VALUE;
    }

    /** Number of coordinates of the VarHandle, or -1 if unknown / unavailable. */
    static int coordinateCount(Object vh) {
        return -1;
    }

    /** Whether the weak CAS {@code name} with {@code args} would complete without throwing. */
    static boolean weakCasLegal(Object vh, Object[] args, String name, String descriptor) {
        return false;
    }

    /** Whether {@code accessMode} is a mutating {@code VarHandle.AccessMode}. */
    static boolean isMutatingAccessMode(Object accessMode) {
        return false;
    }

    /** Whether {@code vh} supports {@code accessMode}. */
    static boolean isAccessModeSupported(Object vh, Object accessMode) {
        return false;
    }

    /** Whether {@code accessMode} and {@code methodType} are compatible with {@code vh} for invoker dispatch. */
    static boolean isInvokerTypeCompatible(Object vh, Object accessMode, Object methodType, boolean exact) {
        return false;
    }

    /** Whether a {@code VarHandle.compareAndExchange*} witness matches {@code expected} under JVM semantics. */
    static boolean varHandleExchangeSucceeded(Object vh, Object witness, Object expected) {
        return witness == expected;
    }
}
