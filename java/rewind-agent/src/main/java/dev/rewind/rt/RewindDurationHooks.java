package dev.rewind.rt;

import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import java.time.Duration;

/**
 * Hooks for the JDK 19+ {@link Duration} overloads {@code Thread.sleep(Duration)} and {@code Thread.join(Duration)}
 * (A1:BC-16). Compiled at {@code --release 8}: the JDK methods are reached through method handles that are only
 * looked up when an instrumented call site (which itself only links on JDK 19+) runs with the scheduler inactive.
 * With the scheduler active the call is converted exactly as the JDK does and routed through the existing
 * {@code Thread.sleep(long,int)} / {@code Thread.join(long)} hooks, so virtual time advances and the turn is released.
 */
public final class RewindDurationHooks {

    private RewindDurationHooks() {
    }

    private static volatile MethodHandle sleepDuration;
    private static volatile MethodHandle joinDuration;

    private static MethodHandle sleepHandle() throws NoSuchMethodException, IllegalAccessException {
        MethodHandle mh = sleepDuration;
        if (mh == null) {
            mh = MethodHandles.publicLookup().findStatic(Thread.class, "sleep",
                    MethodType.methodType(void.class, Duration.class));
            sleepDuration = mh;
        }
        return mh;
    }

    private static MethodHandle joinHandle() throws NoSuchMethodException, IllegalAccessException {
        MethodHandle mh = joinDuration;
        if (mh == null) {
            mh = MethodHandles.publicLookup().findVirtual(Thread.class, "join",
                    MethodType.methodType(boolean.class, Duration.class));
            joinDuration = mh;
        }
        return mh;
    }

    /** {@code TimeUnit.NANOSECONDS.convert(Duration)}: saturates at Long.MIN_VALUE / Long.MAX_VALUE; NPE on null. */
    static long toNanosSaturated(Duration duration) {
        try {
            return duration.toNanos();
        } catch (ArithmeticException overflow) {
            return duration.isNegative() ? Long.MIN_VALUE : Long.MAX_VALUE;
        }
    }

    private static RuntimeException rethrow(Throwable t) throws InterruptedException {
        if (t instanceof InterruptedException) {
            throw (InterruptedException) t;
        }
        if (t instanceof RuntimeException) {
            throw (RuntimeException) t;
        }
        if (t instanceof Error) {
            throw (Error) t;
        }
        throw new IllegalStateException(t);
    }

    /** Replacement for {@code Thread.sleep(Duration)}. */
    public static void threadSleep(Duration duration, String sourceFile, int line) throws InterruptedException {
        if (!RewindScheduler.isActive()) {
            try {
                sleepHandle().invokeExact(duration);
            } catch (Throwable t) {
                throw rethrow(t);
            }
            return;
        }
        long nanos = toNanosSaturated(duration);
        if (nanos < 0L) {
            return;
        }
        RewindHooks.threadSleep(nanos / 1_000_000L, (int) (nanos % 1_000_000L), sourceFile, line);
    }

    /** Replacement for {@code Thread.join(Duration)}: the JDK's own checks and order, then the timed join hook. */
    public static boolean threadJoin(Thread target, Duration duration, String sourceFile, int line)
            throws InterruptedException {
        if (target == null) {
            throw new NullPointerException();
        }
        if (!RewindScheduler.isActive()) {
            try {
                return (boolean) joinHandle().invokeExact(target, duration);
            } catch (Throwable t) {
                throw rethrow(t);
            }
        }
        long nanos = toNanosSaturated(duration);
        // NEW from the real thread (a managed start starts the real thread at once); termination from the scheduler's
        // view, which needs no yield point (getState() under an active session is a spin-counted step).
        if (RewindHooks.rawThreadState(target) == Thread.State.NEW) {
            throw new IllegalThreadStateException("Thread not started");
        }
        if (!RewindHooks.threadIsAlive(target)) {
            return true;
        }
        if (nanos <= 0L) {
            return false;
        }
        long millis = nanos / 1_000_000L;
        if (nanos > millis * 1_000_000L) {
            millis += 1L;
        }
        RewindHooks.threadJoin(target, millis, sourceFile, line);
        return !RewindHooks.threadIsAlive(target);
    }
}
