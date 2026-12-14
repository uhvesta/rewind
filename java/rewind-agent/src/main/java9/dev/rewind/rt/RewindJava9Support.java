package dev.rewind.rt;

import java.util.concurrent.CompletableFuture;
import java.util.concurrent.Executor;
import java.util.concurrent.TimeUnit;

/**
 * Java 9+ MRJAR {@link CompletableFuture} executor helpers.
 */
public final class RewindJava9Support {

    private RewindJava9Support() {
    }

    public static Executor delayedExecutor(long delay, TimeUnit unit) {
        return CompletableFuture.delayedExecutor(delay, unit);
    }

    public static Executor delayedExecutor(long delay, TimeUnit unit, Executor executor) {
        return CompletableFuture.delayedExecutor(delay, unit, executor);
    }

    public static Executor cfDefaultExecutor() {
        return CompletableFuture.completedFuture(null).defaultExecutor();
    }

    /**
     * Returns {@code true} only if {@code cls} belongs to an unnamed module or its package is
     * unconditionally exported by its named module, without triggering class initialization.
     */
    public static boolean isPackageUnconditionallyExported(Class<?> cls) {
        if (cls == null) {
            return false;
        }
        Module module = cls.getModule();
        if (module == null || !module.isNamed()) {
            return true;
        }
        return module.isExported(cls.getPackageName());
    }
}
