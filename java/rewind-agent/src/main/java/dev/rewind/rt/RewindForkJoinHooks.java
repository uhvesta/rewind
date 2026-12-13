package dev.rewind.rt;

import java.util.Collection;
import java.util.concurrent.ForkJoinPool;
import java.util.concurrent.ForkJoinTask;

/**
 * Bytecode-hook entry points for static ForkJoin APIs whose JDK implementations would escape the
 * modelled pool from a non-ForkJoinWorkerThread (A2:CON-01, A2:CON-02). Kept out of RewindHooks so
 * the ForkJoin model stays in its own files.
 */
public final class RewindForkJoinHooks {
    private RewindForkJoinHooks() {
    }

    /** {@code ForkJoinTask.invokeAll(t1, t2)}: JDK code would fork into the real common pool (A2:CON-02). */
    public static void forkJoinTaskInvokeAll(ForkJoinTask<?> t1, ForkJoinTask<?> t2) {
        if (!RewindScheduler.isActive()) {
            ForkJoinTask.invokeAll(t1, t2);
            return;
        }
        RewindForkJoinPoolSupport.invokeAll(t1, t2);
    }

    public static void forkJoinTaskInvokeAll(ForkJoinTask<?>[] tasks) {
        if (!RewindScheduler.isActive()) {
            ForkJoinTask.invokeAll(tasks);
            return;
        }
        RewindForkJoinPoolSupport.invokeAll(tasks);
    }

    public static <T extends ForkJoinTask<?>> Collection<T> forkJoinTaskInvokeAll(Collection<T> tasks) {
        if (!RewindScheduler.isActive()) {
            return ForkJoinTask.invokeAll(tasks);
        }
        RewindForkJoinPoolSupport.invokeAll(tasks.toArray(new ForkJoinTask<?>[0]));
        return tasks;
    }

    /** {@code ForkJoinPool.managedBlock}: modelled compensation instead of a no-op (A2:CON-01). */
    public static void forkJoinManagedBlock(ForkJoinPool.ManagedBlocker blocker) throws InterruptedException {
        if (!RewindScheduler.isActive()) {
            ForkJoinPool.managedBlock(blocker);
            return;
        }
        RewindForkJoinPoolSupport.managedBlock(blocker);
    }
}
