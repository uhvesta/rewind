package dev.rewind.rt;

import java.util.Collection;
import java.util.Collections;
import java.util.List;
import java.util.concurrent.Callable;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.ForkJoinPool;
import java.util.concurrent.ForkJoinTask;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.function.Predicate;

/**
 * Java 9+ MRJAR {@link ForkJoinPool} subclass adding the 10-argument constructor.
 */
public class RewindForkJoinPool extends ForkJoinPool {
    private final RewindForkJoinPoolSupport support;

    public RewindForkJoinPool() {
        super(Math.max(1, RewindHooks.availableProcessors()));
        this.support = new RewindForkJoinPoolSupport(super.getParallelism(), false);
    }

    public RewindForkJoinPool(int parallelism) {
        super(parallelism);
        this.support = new RewindForkJoinPoolSupport(parallelism, false);
    }

    public RewindForkJoinPool(
            int parallelism,
            ForkJoinWorkerThreadFactory factory,
            Thread.UncaughtExceptionHandler handler,
            boolean asyncMode) {
        super(parallelism, factory, handler, asyncMode);
        this.support = new RewindForkJoinPoolSupport(parallelism, false);
    }

    public RewindForkJoinPool(
            int parallelism,
            ForkJoinWorkerThreadFactory factory,
            Thread.UncaughtExceptionHandler handler,
            boolean asyncMode,
            int corePoolSize,
            int maximumPoolSize,
            int minimumRunnable,
            Predicate<? super ForkJoinPool> saturate,
            long keepAliveTime,
            TimeUnit unit) {
        super(parallelism, factory, handler, asyncMode,
                corePoolSize, maximumPoolSize, minimumRunnable, saturate, keepAliveTime, unit);
        this.support = new RewindForkJoinPoolSupport(parallelism, false);
    }

    RewindForkJoinPool(boolean isCommonPool) {
        super(Math.max(1, RewindHooks.availableProcessors() - 1));
        this.support = new RewindForkJoinPoolSupport(super.getParallelism(), isCommonPool);
    }

    @Override
    public int getParallelism() {
        if (RewindScheduler.isActive()) {
            return support.isCommonPool
                    ? Math.max(1, RewindHooks.availableProcessors() - 1)
                    : support.parallelism;
        }
        return support.isCommonPool ? ForkJoinPool.commonPool().getParallelism() : super.getParallelism();
    }

    @Override
    public void execute(Runnable task) {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            if (support.isCommonPool) {
                ForkJoinPool.commonPool().execute(task);
            } else {
                super.execute(task);
            }
            return;
        }
        support.execute(exec, task);
    }

    @Override
    public void execute(ForkJoinTask<?> task) {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            if (support.isCommonPool) {
                ForkJoinPool.commonPool().execute(task);
            } else {
                super.execute(task);
            }
            return;
        }
        support.execute(exec, task);
    }

    @Override
    public <T> ForkJoinTask<T> submit(ForkJoinTask<T> task) {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return support.isCommonPool ? ForkJoinPool.commonPool().submit(task) : super.submit(task);
        }
        return support.submit(exec, task);
    }

    @Override
    public <T> ForkJoinTask<T> submit(Callable<T> task) {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return support.isCommonPool ? ForkJoinPool.commonPool().submit(task) : super.submit(task);
        }
        return support.submit(exec, task);
    }

    @Override
    public <T> ForkJoinTask<T> submit(Runnable task, T result) {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return support.isCommonPool ? ForkJoinPool.commonPool().submit(task, result) : super.submit(task, result);
        }
        return support.submit(exec, task, result);
    }

    @Override
    public ForkJoinTask<?> submit(Runnable task) {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return support.isCommonPool ? ForkJoinPool.commonPool().submit(task) : super.submit(task);
        }
        return support.submitRunnable(exec, task);
    }

    @Override
    public <T> T invoke(ForkJoinTask<T> task) {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return support.isCommonPool ? ForkJoinPool.commonPool().invoke(task) : super.invoke(task);
        }
        return support.invoke(exec, task);
    }

    @Override
    public <T> List<Future<T>> invokeAll(Collection<? extends Callable<T>> tasks) {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return support.isCommonPool ? ForkJoinPool.commonPool().invokeAll(tasks) : super.invokeAll(tasks);
        }
        return support.invokeAll(exec, tasks);
    }

    @Override
    public <T> List<Future<T>> invokeAll(Collection<? extends Callable<T>> tasks, long timeout, TimeUnit unit)
            throws InterruptedException {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return support.isCommonPool
                    ? ForkJoinPool.commonPool().invokeAll(tasks, timeout, unit)
                    : super.invokeAll(tasks, timeout, unit);
        }
        return support.invokeAll(exec, tasks, timeout, unit);
    }

    @Override
    public <T> T invokeAny(Collection<? extends Callable<T>> tasks)
            throws InterruptedException, ExecutionException {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return support.isCommonPool ? ForkJoinPool.commonPool().invokeAny(tasks) : super.invokeAny(tasks);
        }
        return support.invokeAny(exec, tasks);
    }

    @Override
    public <T> T invokeAny(Collection<? extends Callable<T>> tasks, long timeout, TimeUnit unit)
            throws InterruptedException, ExecutionException, TimeoutException {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return support.isCommonPool
                    ? ForkJoinPool.commonPool().invokeAny(tasks, timeout, unit)
                    : super.invokeAny(tasks, timeout, unit);
        }
        return support.invokeAny(exec, tasks, timeout, unit);
    }

    @Override
    public void shutdown() {
        if (support.isCommonPool) {
            return;
        }
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            super.shutdown();
            return;
        }
        support.shutdown(exec);
    }

    @Override
    public List<Runnable> shutdownNow() {
        if (support.isCommonPool) {
            return Collections.emptyList();
        }
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return super.shutdownNow();
        }
        return support.shutdownNow(exec);
    }

    @Override
    public boolean isShutdown() {
        if (support.isCommonPool) {
            return false;
        }
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return super.isShutdown();
        }
        return support.isShutdown(exec);
    }

    @Override
    public boolean isTerminating() {
        if (support.isCommonPool) {
            return false;
        }
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return super.isTerminating();
        }
        return support.isTerminating(exec);
    }

    @Override
    public boolean isTerminated() {
        if (support.isCommonPool) {
            return false;
        }
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return super.isTerminated();
        }
        return support.isTerminated(exec);
    }

    @Override
    public boolean awaitTermination(long timeout, TimeUnit unit) throws InterruptedException {
        if (support.isCommonPool) {
            return false;
        }
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return super.awaitTermination(timeout, unit);
        }
        return support.awaitTermination(exec, timeout, unit);
    }

    @Override
    public int getPoolSize() {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return support.isCommonPool ? ForkJoinPool.commonPool().getPoolSize() : super.getPoolSize();
        }
        return exec.getPoolSize();
    }

    @Override
    public int getQueuedSubmissionCount() {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return support.isCommonPool
                    ? ForkJoinPool.commonPool().getQueuedSubmissionCount()
                    : super.getQueuedSubmissionCount();
        }
        return exec.getQueuedTaskCount();
    }

    @Override
    public boolean hasQueuedSubmissions() {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return support.isCommonPool
                    ? ForkJoinPool.commonPool().hasQueuedSubmissions()
                    : super.hasQueuedSubmissions();
        }
        return exec.getQueuedTaskCount() > 0;
    }
}
