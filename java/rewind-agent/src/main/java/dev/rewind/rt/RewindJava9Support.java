package dev.rewind.rt;

import java.util.Objects;
import java.util.concurrent.Executor;
import java.util.concurrent.ForkJoinPool;
import java.util.concurrent.TimeUnit;

/**
 * Java 8 fallback for {@code CompletableFuture} Java 9+ executor helpers; overridden in Java 9+.
 */
public final class RewindJava9Support {

    private RewindJava9Support() {
    }

    public static Executor delayedExecutor(long delay, TimeUnit unit) {
        Objects.requireNonNull(unit, "unit");
        return r -> {
            Thread t = new Thread(r);
            t.setDaemon(true);
            t.start();
        };
    }

    public static Executor delayedExecutor(long delay, TimeUnit unit, Executor executor) {
        Objects.requireNonNull(unit, "unit");
        Objects.requireNonNull(executor, "executor");
        return executor;
    }

    public static Executor cfDefaultExecutor() {
        return (ForkJoinPool.getCommonPoolParallelism() > 1)
                ? ForkJoinPool.commonPool()
                : (Runnable r) -> new Thread(r).start();
    }

    /**
     * Returns whether {@code cls}'s package is unconditionally exported (on Java 8 all packages are
     * open/exported, modulo Java language access modifiers).
     */
    public static boolean isPackageUnconditionallyExported(Class<?> cls) {
        return cls != null;
    }
}
