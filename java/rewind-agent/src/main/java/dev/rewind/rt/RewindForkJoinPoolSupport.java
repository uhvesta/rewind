package dev.rewind.rt;

import java.util.Collection;
import java.util.List;
import java.util.concurrent.Callable;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.ForkJoinPool;
import java.util.concurrent.ForkJoinTask;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;

/**
 * Shared cooperative execution state and dispatch helpers for {@link RewindForkJoinPool}
 * across Java 8 and Java 9+ MRJAR variants.
 */
final class RewindForkJoinPoolSupport {

    final int parallelism;
    final boolean isCommonPool;
    private volatile RewindExecutor delegate;
    private volatile RewindScheduler delegateSession;
    volatile boolean userShutdown = false;

    RewindForkJoinPoolSupport(int parallelism, boolean isCommonPool) {
        this.parallelism = Math.max(1, parallelism);
        this.isCommonPool = isCommonPool;
    }

    RewindExecutor activeDelegate() {
        if (!RewindScheduler.isActive()) {
            return null;
        }
        if (isCommonPool) {
            return RewindHooks.commonPool();
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return null;
        }
        RewindExecutor exec = this.delegate;
        if (exec == null || (this.delegateSession != sched && !userShutdown)) {
            synchronized (this) {
                exec = this.delegate;
                if (exec == null || (this.delegateSession != sched && !userShutdown)) {
                    exec = new RewindExecutor(parallelism, null);
                    this.delegate = exec;
                    this.delegateSession = sched;
                }
            }
        }
        return exec;
    }

    private static void dispatchTask(RewindExecutor exec, Runnable wrappedTask) {
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive() && !sched.isManagedCurrentThread()) {
            if (RewindHttpServerSupport.tryDispatchToManagedBridge(wrappedTask)) {
                return;
            }
            // A2:CON-02: never hand work to the real ForkJoinPool.commonPool() (real worker identity,
            // start order and timing, and a custom pool's parallelism bypassed). Queue it in the
            // modelled pool like RewindExecutor does for any other unmanaged submitter: the
            // submitting thread is adopted (default policy) or, under --unmanaged ignore/fail, the
            // scheduler already records it as unmanaged so the run is not reported as fully managed.
        }
        exec.execute(wrappedTask);
    }

    void execute(RewindExecutor exec, Runnable task) {
        if (task == null) {
            throw new NullPointerException();
        }
        dispatchTask(exec, wrapRunnable(exec, task));
    }

    void execute(RewindExecutor exec, ForkJoinTask<?> task) {
        if (task == null) {
            throw new NullPointerException();
        }
        dispatchTask(exec, new ForkJoinTaskRunner(exec, task));
    }

    <T> ForkJoinTask<T> submit(RewindExecutor exec, ForkJoinTask<T> task) {
        if (task == null) {
            throw new NullPointerException();
        }
        dispatchTask(exec, new ForkJoinTaskRunner(exec, task));
        return task;
    }

    <T> ForkJoinTask<T> submit(RewindExecutor exec, Callable<T> task) {
        if (task == null) {
            throw new NullPointerException();
        }
        ForkJoinTask<T> fjTask = ForkJoinTask.adapt(task);
        dispatchTask(exec, new ForkJoinTaskRunner(exec, fjTask));
        return fjTask;
    }

    <T> ForkJoinTask<T> submit(RewindExecutor exec, Runnable task, T result) {
        if (task == null) {
            throw new NullPointerException();
        }
        ForkJoinTask<T> fjTask = ForkJoinTask.adapt(task, result);
        dispatchTask(exec, new ForkJoinTaskRunner(exec, fjTask));
        return fjTask;
    }

    ForkJoinTask<?> submitRunnable(RewindExecutor exec, Runnable task) {
        if (task == null) {
            throw new NullPointerException();
        }
        ForkJoinTask<?> fjTask = ForkJoinTask.adapt(task);
        dispatchTask(exec, new ForkJoinTaskRunner(exec, fjTask));
        return fjTask;
    }

    <T> T invoke(RewindExecutor exec, ForkJoinTask<T> task) {
        if (task == null) {
            throw new NullPointerException();
        }
        if (currentPool() == exec) {
            // invoke() from inside this pool runs the task in the caller (as ForkJoinPool does for
            // an internal submission that is immediately joined): no queue slot, no blocked worker.
            runForkJoinTask(exec, task);
            return task.join();
        }
        Future<?> f = exec.submit(new ForkJoinTaskRunner(exec, task));
        awaitCooperativeFuture(f);
        return task.join();
    }

    /**
     * Queue entry for a forked or submitted ForkJoinTask. Identifiable (unlike a lambda) so that a
     * joiner can find and remove its own still-unstarted task and run it itself.
     */
    /** The modelled ForkJoin pool whose task the current thread is running, or {@code null}. */
    static RewindExecutor currentPool() {
        RewindExecutor current = RewindHooks.pushForkJoinExecutor(null);
        RewindHooks.popForkJoinExecutor(current);
        return current;
    }

    static final class ForkJoinTaskRunner implements Runnable {
        final RewindExecutor pool;
        final ForkJoinTask<?> task;

        ForkJoinTaskRunner(RewindExecutor pool, ForkJoinTask<?> task) {
            this.pool = pool;
            this.task = task;
        }

        @Override
        public void run() {
            runForkJoinTask(pool, task);
        }
    }

    /**
     * Cooperative ForkJoinTask join with helping and compensation (A2:CON-01).
     *
     * <p>1. If the awaited task is still queued and unstarted in the joiner's pool (or the common
     * pool), it is removed from the queue and executed by the joiner itself, like
     * {@code ForkJoinPool}'s tryUnpush / tryRemoveAndExec. 2. Otherwise the task is running on
     * another worker (or queued in a pool the joiner cannot see) and the joiner blocks
     * cooperatively; if the joiner is a worker of its pool, it is compensated: it stops counting
     * against the pool's parallelism and a spare worker starts when queued work would otherwise
     * have no worker (ForkJoinPool.tryCompensate). Not modelled: stealing from the stealer
     * (helpJoin's steal chains), running unrelated queued tasks while waiting, and per-worker
     * LIFO deques (the modelled pool keeps one FIFO queue).
     *
     * <p>All queue state is mutated under the cooperative executor lock, so which path is taken is a
     * function of the scheduled execution and replays bit for bit.
     */
    static void awaitForkJoinTask(RewindScheduler sched, ForkJoinTask<?> task, String loc) {
        if (task.isDone()) {
            return;
        }
        RewindExecutor current = currentPool();
        RewindExecutor common = RewindHooks.commonPool();
        // Only a thread already running a ForkJoin task (a managed pool worker) unforks: an external
        // joiner (test thread, raw thread) must leave the task to the pool's RewindThread workers.
        Runnable unforked = current != null ? current.removeQueuedForkJoinTask(task) : null;
        if (current != null && unforked == null && common != null && common != current) {
            unforked = common.removeQueuedForkJoinTask(task);
        }
        if (unforked != null) {
            unforked.run();
            if (task.isDone()) {
                return;
            }
        }
        RewindExecutor compensated = beginCompensatedBlock();
        try {
            sched.awaitFuture(task, false, 0L, false, loc);
        } catch (InterruptedException impossible) {
            // interruptible=false never throws InterruptedException
        } finally {
            endCompensatedBlock(compensated);
        }
    }

    /**
     * Compensation for a ForkJoin worker about to block (task join, CompletableFuture wait,
     * {@code ForkJoinPool.managedBlock}): if the current thread is a worker of its ForkJoin pool or of
     * the modelled common pool, it stops counting against that pool's parallelism until
     * {@link #endCompensatedBlock}. Returns the compensated pool, or {@code null} (not a pool worker).
     */
    static RewindExecutor beginCompensatedBlock() {
        if (!RewindScheduler.isActive()) {
            return null;
        }
        RewindExecutor current = currentPool();
        if (current != null && current.beginJoinBlock()) {
            return current;
        }
        RewindExecutor common = RewindHooks.commonPool();
        if (common != null && common != current && common.beginJoinBlock()) {
            return common;
        }
        return null;
    }

    static void endCompensatedBlock(RewindExecutor compensated) {
        if (compensated != null) {
            compensated.endJoinBlock();
        }
    }

    /** {@code ForkJoinTask.invokeAll(t1, t2)}: fork t2, run t1 here, then join t2 (JDK order). */
    static void invokeAll(ForkJoinTask<?> t1, ForkJoinTask<?> t2) {
        if (t1 == null || t2 == null) {
            throw new NullPointerException();
        }
        RewindHooks.forkJoinTaskFork(t2);
        t1.invoke();
        RewindHooks.forkJoinTaskJoin(t2, "", 0);
    }

    /** {@code ForkJoinTask.invokeAll(tasks...)}: fork all but the first, run the first here, join the rest. */
    static void invokeAll(ForkJoinTask<?>[] tasks) {
        for (ForkJoinTask<?> t : tasks) {
            if (t == null) {
                throw new NullPointerException();
            }
        }
        if (tasks.length == 0) {
            return;
        }
        for (int i = tasks.length - 1; i >= 1; i--) {
            RewindHooks.forkJoinTaskFork(tasks[i]);
        }
        Throwable ex = null;
        try {
            tasks[0].invoke();
        } catch (RewindAbortError err) {
            throw err;
        } catch (Throwable t) {
            ex = t;
        }
        for (int i = 1; i < tasks.length; i++) {
            ForkJoinTask<?> t = tasks[i];
            if (ex != null) {
                t.cancel(false);
            } else {
                try {
                    RewindHooks.forkJoinTaskJoin(t, "", 0);
                } catch (RewindAbortError err) {
                    throw err;
                } catch (Throwable e) {
                    ex = e;
                }
            }
        }
        if (ex instanceof RuntimeException) {
            throw (RuntimeException) ex;
        }
        if (ex instanceof Error) {
            throw (Error) ex;
        }
        if (ex != null) {
            throw new java.util.concurrent.CompletionException(ex);
        }
    }

    /** {@code ForkJoinPool.managedBlock}: compensate the pool while the blocker blocks (A2:CON-01). */
    static void managedBlock(ForkJoinPool.ManagedBlocker blocker) throws InterruptedException {
        if (blocker == null) {
            throw new NullPointerException();
        }
        RewindExecutor compensated = blocker.isReleasable() ? null : beginCompensatedBlock();
        try {
            while (!blocker.isReleasable() && !blocker.block()) {
                // keep blocking until releasable, like ForkJoinPool.managedBlock
            }
        } finally {
            endCompensatedBlock(compensated);
        }
    }

    <T> List<Future<T>> invokeAll(RewindExecutor exec, Collection<? extends Callable<T>> tasks) {
        try {
            return exec.invokeAll(tasks);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            throw new RuntimeException(e);
        }
    }

    <T> List<Future<T>> invokeAll(RewindExecutor exec, Collection<? extends Callable<T>> tasks,
                                  long timeout, TimeUnit unit) throws InterruptedException {
        return exec.invokeAll(tasks, timeout, unit);
    }

    <T> T invokeAny(RewindExecutor exec, Collection<? extends Callable<T>> tasks)
            throws InterruptedException, ExecutionException {
        return exec.invokeAny(tasks);
    }

    <T> T invokeAny(RewindExecutor exec, Collection<? extends Callable<T>> tasks, long timeout, TimeUnit unit)
            throws InterruptedException, ExecutionException, TimeoutException {
        return exec.invokeAny(tasks, timeout, unit);
    }

    void shutdown(RewindExecutor exec) {
        userShutdown = true;
        exec.shutdown();
    }

    List<Runnable> shutdownNow(RewindExecutor exec) {
        userShutdown = true;
        return exec.shutdownNow();
    }

    boolean isShutdown(RewindExecutor exec) {
        return userShutdown || exec.isShutdown();
    }

    boolean isTerminating(RewindExecutor exec) {
        return exec.isShutdown() && !exec.isTerminated();
    }

    boolean isTerminated(RewindExecutor exec) {
        return exec.isTerminated();
    }

    boolean awaitTermination(RewindExecutor exec, long timeout, TimeUnit unit) throws InterruptedException {
        return exec.awaitTermination(timeout, unit);
    }

    private static void runForkJoinTask(RewindExecutor exec, ForkJoinTask<?> task) {
        RewindExecutor prev = RewindHooks.pushForkJoinExecutor(exec);
        try {
            if (task instanceof Runnable) {
                ((Runnable) task).run();
            } else {
                task.invoke();
            }
        } catch (RewindAbortError err) {
            throw err;
        } catch (Throwable ignored) {
            Throwable recorded = task.getException();
            if (recorded instanceof RewindAbortError) {
                throw (RewindAbortError) recorded;
            }
        } finally {
            RewindHooks.popForkJoinExecutor(prev);
        }
    }

    private static Runnable wrapRunnable(RewindExecutor exec, Runnable task) {
        return () -> {
            RewindExecutor prev = RewindHooks.pushForkJoinExecutor(exec);
            try {
                task.run();
            } finally {
                RewindHooks.popForkJoinExecutor(prev);
            }
        };
    }

    private static void awaitCooperativeFuture(Future<?> f) {
        boolean interrupted = false;
        while (true) {
            try {
                f.get();
                break;
            } catch (InterruptedException e) {
                interrupted = true;
            } catch (ExecutionException e) {
                if (e.getCause() instanceof RewindAbortError) {
                    throw (RewindAbortError) e.getCause();
                }
                break;
            }
        }
        if (interrupted) {
            Thread.currentThread().interrupt();
        }
    }
}
