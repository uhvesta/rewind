package dev.rewind.rt;

import java.lang.invoke.MethodHandles;
import java.util.Collection;
import java.util.Collections;
import java.util.List;
import java.util.concurrent.Callable;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.ForkJoinPool;
import java.util.concurrent.ForkJoinTask;
import java.util.concurrent.Future;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.function.Consumer;
import java.util.function.Predicate;

/**
 * Java 9+ MRJAR {@link ForkJoinPool} subclass adding the 10-argument constructor.
 *
 * <p>Methods ForkJoinPool gained after Java 9 (19: lazySubmit, setParallelism, close; 20:
 * externalSubmit; 22: invokeAllUninterruptibly; 25: schedule*, submitWithTimeout,
 * cancelDelayedTasksOnShutdown, getDelayedTaskCount) are declared at the end of this class with the
 * exact JDK signatures and no {@code @Override}: on a JDK that has them they override at run time,
 * see {@link RewindForkJoinPoolJdkApi} (A1:MR-01). ForkJoinPoolApiSurfaceTest fails when a JDK adds
 * a method that is neither overridden here nor allow-listed as inherit-safe.
 */
public class RewindForkJoinPool extends ForkJoinPool {
    private static final RewindForkJoinPoolJdkApi.JdkHandles JDK =
            new RewindForkJoinPoolJdkApi.JdkHandles(MethodHandles.lookup(), RewindForkJoinPool.class);

    private final RewindForkJoinPoolSupport support;
    private final RewindForkJoinPoolJdkApi jdkApi = new RewindForkJoinPoolJdkApi();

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
        jdkApi.onShutdown(exec);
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

    // ---- ForkJoinPool API added in JDK 19-25: overrides at run time, no @Override (A1:MR-01). ----

    public ScheduledFuture<?> schedule(Runnable command, long delay, TimeUnit unit) {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return (ScheduledFuture<?>) JDK.invoke(this, support.isCommonPool,
                    RewindForkJoinPoolJdkApi.SCHEDULE_RUNNABLE, command, delay, unit);
        }
        return jdkApi.schedule(exec, command, delay, unit);
    }

    @SuppressWarnings("unchecked")
    public <V> ScheduledFuture<V> schedule(Callable<V> callable, long delay, TimeUnit unit) {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return (ScheduledFuture<V>) JDK.invoke(this, support.isCommonPool,
                    RewindForkJoinPoolJdkApi.SCHEDULE_CALLABLE, callable, delay, unit);
        }
        return jdkApi.schedule(exec, callable, delay, unit);
    }

    public ScheduledFuture<?> scheduleAtFixedRate(Runnable command, long initialDelay, long period, TimeUnit unit) {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return (ScheduledFuture<?>) JDK.invoke(this, support.isCommonPool,
                    RewindForkJoinPoolJdkApi.SCHEDULE_AT_FIXED_RATE, command, initialDelay, period, unit);
        }
        return jdkApi.scheduleAtFixedRate(exec, command, initialDelay, period, unit);
    }

    public ScheduledFuture<?> scheduleWithFixedDelay(Runnable command, long initialDelay, long delay, TimeUnit unit) {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return (ScheduledFuture<?>) JDK.invoke(this, support.isCommonPool,
                    RewindForkJoinPoolJdkApi.SCHEDULE_WITH_FIXED_DELAY, command, initialDelay, delay, unit);
        }
        return jdkApi.scheduleWithFixedDelay(exec, command, initialDelay, delay, unit);
    }

    @SuppressWarnings("unchecked")
    public <V> ForkJoinTask<V> submitWithTimeout(Callable<V> callable, long timeout, TimeUnit unit,
                                                 Consumer<? super ForkJoinTask<V>> timeoutAction) {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return (ForkJoinTask<V>) JDK.invoke(this, support.isCommonPool,
                    RewindForkJoinPoolJdkApi.SUBMIT_WITH_TIMEOUT, callable, timeout, unit, timeoutAction);
        }
        return jdkApi.submitWithTimeout(support, exec, callable, timeout, unit, timeoutAction);
    }

    public void cancelDelayedTasksOnShutdown() {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            JDK.invoke(this, support.isCommonPool, RewindForkJoinPoolJdkApi.CANCEL_DELAYED_TASKS_ON_SHUTDOWN);
            return;
        }
        if (!support.isCommonPool) {
            jdkApi.cancelDelayedTasksOnShutdown(exec);
        }
    }

    public long getDelayedTaskCount() {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return (Long) JDK.invoke(this, support.isCommonPool, RewindForkJoinPoolJdkApi.GET_DELAYED_TASK_COUNT);
        }
        return jdkApi.getDelayedTaskCount(exec);
    }

    public void close() {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            JDK.invoke(this, support.isCommonPool, RewindForkJoinPoolJdkApi.CLOSE);
            return;
        }
        if (!support.isCommonPool) {
            RewindForkJoinPoolJdkApi.close(this, exec);
        }
    }

    @SuppressWarnings("unchecked")
    public <T> ForkJoinTask<T> externalSubmit(ForkJoinTask<T> task) {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return (ForkJoinTask<T>) JDK.invoke(this, support.isCommonPool,
                    RewindForkJoinPoolJdkApi.EXTERNAL_SUBMIT, task);
        }
        return support.submit(exec, task);
    }

    @SuppressWarnings("unchecked")
    public <T> ForkJoinTask<T> lazySubmit(ForkJoinTask<T> task) {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return (ForkJoinTask<T>) JDK.invoke(this, support.isCommonPool,
                    RewindForkJoinPoolJdkApi.LAZY_SUBMIT, task);
        }
        return support.submit(exec, task);
    }

    @SuppressWarnings("unchecked")
    public <T> List<Future<T>> invokeAllUninterruptibly(Collection<? extends Callable<T>> tasks) {
        RewindExecutor exec = support.activeDelegate();
        if (exec == null) {
            return (List<Future<T>>) JDK.invoke(this, support.isCommonPool,
                    RewindForkJoinPoolJdkApi.INVOKE_ALL_UNINTERRUPTIBLY, tasks);
        }
        return RewindForkJoinPoolJdkApi.invokeAllUninterruptibly(support, exec, tasks);
    }

    public int setParallelism(int size) {
        if (RewindScheduler.isActive()) {
            throw RewindForkJoinPoolJdkApi.notVirtualized("setParallelism");
        }
        return (Integer) JDK.invoke(this, support.isCommonPool, RewindForkJoinPoolJdkApi.SET_PARALLELISM, size);
    }
}
