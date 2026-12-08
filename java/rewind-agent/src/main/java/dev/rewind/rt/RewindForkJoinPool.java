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
 * Cooperative ForkJoinPool subclass backed by RewindExecutor so tasks execute
 * deterministically on managed RewindThreads during an active RewindScheduler session,
 * while delegating to standard ForkJoinPool behavior when no session is active.
 */
public class RewindForkJoinPool extends ForkJoinPool {
    private final int parallelism;
    private final boolean isCommonPool;
    private volatile RewindExecutor delegate;
    private volatile RewindScheduler delegateSession;
    private volatile boolean userShutdown = false;

    public RewindForkJoinPool() {
        super(Math.max(1, RewindHooks.availableProcessors()));
        this.parallelism = Math.max(1, super.getParallelism());
        this.isCommonPool = false;
    }

    public RewindForkJoinPool(int parallelism) {
        super(parallelism);
        this.parallelism = Math.max(1, parallelism);
        this.isCommonPool = false;
    }

    public RewindForkJoinPool(
            int parallelism,
            ForkJoinWorkerThreadFactory factory,
            Thread.UncaughtExceptionHandler handler,
            boolean asyncMode) {
        super(parallelism, factory, handler, asyncMode);
        this.parallelism = Math.max(1, parallelism);
        this.isCommonPool = false;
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
        this.parallelism = Math.max(1, parallelism);
        this.isCommonPool = false;
    }

    RewindForkJoinPool(boolean isCommonPool) {
        super(Math.max(1, RewindHooks.availableProcessors() - 1));
        this.parallelism = Math.max(1, super.getParallelism());
        this.isCommonPool = isCommonPool;
    }

    @Override
    public int getParallelism() {
        if (RewindScheduler.isActive()) {
            return isCommonPool
                    ? Math.max(1, RewindHooks.availableProcessors() - 1)
                    : parallelism;
        }
        return isCommonPool ? ForkJoinPool.commonPool().getParallelism() : super.getParallelism();
    }

    private RewindExecutor activeDelegate() {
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

    @Override
    public void execute(Runnable task) {
        RewindExecutor exec = activeDelegate();
        if (exec == null) {
            if (isCommonPool) {
                ForkJoinPool.commonPool().execute(task);
            } else {
                super.execute(task);
            }
            return;
        }
        if (task == null) {
            throw new NullPointerException();
        }
        exec.execute(wrapRunnable(exec, task));
    }

    @Override
    public void execute(ForkJoinTask<?> task) {
        RewindExecutor exec = activeDelegate();
        if (exec == null) {
            if (isCommonPool) {
                ForkJoinPool.commonPool().execute(task);
            } else {
                super.execute(task);
            }
            return;
        }
        if (task == null) {
            throw new NullPointerException();
        }
        exec.execute(() -> runForkJoinTask(exec, task));
    }

    @Override
    public <T> ForkJoinTask<T> submit(ForkJoinTask<T> task) {
        RewindExecutor exec = activeDelegate();
        if (exec == null) {
            return isCommonPool ? ForkJoinPool.commonPool().submit(task) : super.submit(task);
        }
        if (task == null) {
            throw new NullPointerException();
        }
        exec.execute(() -> runForkJoinTask(exec, task));
        return task;
    }

    @Override
    public <T> ForkJoinTask<T> submit(Callable<T> task) {
        RewindExecutor exec = activeDelegate();
        if (exec == null) {
            return isCommonPool ? ForkJoinPool.commonPool().submit(task) : super.submit(task);
        }
        if (task == null) {
            throw new NullPointerException();
        }
        ForkJoinTask<T> fjTask = ForkJoinTask.adapt(task);
        exec.execute(() -> runForkJoinTask(exec, fjTask));
        return fjTask;
    }

    @Override
    public <T> ForkJoinTask<T> submit(Runnable task, T result) {
        RewindExecutor exec = activeDelegate();
        if (exec == null) {
            return isCommonPool ? ForkJoinPool.commonPool().submit(task, result) : super.submit(task, result);
        }
        if (task == null) {
            throw new NullPointerException();
        }
        ForkJoinTask<T> fjTask = ForkJoinTask.adapt(task, result);
        exec.execute(() -> runForkJoinTask(exec, fjTask));
        return fjTask;
    }

    @Override
    public ForkJoinTask<?> submit(Runnable task) {
        RewindExecutor exec = activeDelegate();
        if (exec == null) {
            return isCommonPool ? ForkJoinPool.commonPool().submit(task) : super.submit(task);
        }
        if (task == null) {
            throw new NullPointerException();
        }
        ForkJoinTask<?> fjTask = ForkJoinTask.adapt(task);
        exec.execute(() -> runForkJoinTask(exec, fjTask));
        return fjTask;
    }

    @Override
    public <T> T invoke(ForkJoinTask<T> task) {
        RewindExecutor exec = activeDelegate();
        if (exec == null) {
            return isCommonPool ? ForkJoinPool.commonPool().invoke(task) : super.invoke(task);
        }
        if (task == null) {
            throw new NullPointerException();
        }
        Future<?> f = exec.submit(() -> runForkJoinTask(exec, task));
        awaitCooperativeFuture(f);
        return task.join();
    }

    @Override
    public <T> List<Future<T>> invokeAll(Collection<? extends Callable<T>> tasks) {
        RewindExecutor exec = activeDelegate();
        if (exec == null) {
            return isCommonPool ? ForkJoinPool.commonPool().invokeAll(tasks) : super.invokeAll(tasks);
        }
        try {
            return exec.invokeAll(tasks);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            throw new RuntimeException(e);
        }
    }

    @Override
    public <T> List<Future<T>> invokeAll(Collection<? extends Callable<T>> tasks, long timeout, TimeUnit unit)
            throws InterruptedException {
        RewindExecutor exec = activeDelegate();
        if (exec == null) {
            return isCommonPool
                    ? ForkJoinPool.commonPool().invokeAll(tasks, timeout, unit)
                    : super.invokeAll(tasks, timeout, unit);
        }
        return exec.invokeAll(tasks, timeout, unit);
    }

    @Override
    public <T> T invokeAny(Collection<? extends Callable<T>> tasks)
            throws InterruptedException, ExecutionException {
        RewindExecutor exec = activeDelegate();
        if (exec == null) {
            return isCommonPool ? ForkJoinPool.commonPool().invokeAny(tasks) : super.invokeAny(tasks);
        }
        return exec.invokeAny(tasks);
    }

    @Override
    public <T> T invokeAny(Collection<? extends Callable<T>> tasks, long timeout, TimeUnit unit)
            throws InterruptedException, ExecutionException, TimeoutException {
        RewindExecutor exec = activeDelegate();
        if (exec == null) {
            return isCommonPool
                    ? ForkJoinPool.commonPool().invokeAny(tasks, timeout, unit)
                    : super.invokeAny(tasks, timeout, unit);
        }
        return exec.invokeAny(tasks, timeout, unit);
    }

    @Override
    public void shutdown() {
        if (isCommonPool) {
            return;
        }
        RewindExecutor exec = activeDelegate();
        if (exec == null) {
            super.shutdown();
            return;
        }
        userShutdown = true;
        exec.shutdown();
    }

    @Override
    public List<Runnable> shutdownNow() {
        if (isCommonPool) {
            return Collections.emptyList();
        }
        RewindExecutor exec = activeDelegate();
        if (exec == null) {
            return super.shutdownNow();
        }
        userShutdown = true;
        return exec.shutdownNow();
    }

    @Override
    public boolean isShutdown() {
        if (isCommonPool) {
            return false;
        }
        RewindExecutor exec = activeDelegate();
        if (exec == null) {
            return super.isShutdown();
        }
        return userShutdown || exec.isShutdown();
    }

    @Override
    public boolean isTerminating() {
        if (isCommonPool) {
            return false;
        }
        RewindExecutor exec = activeDelegate();
        if (exec == null) {
            return super.isTerminating();
        }
        return exec.isShutdown() && !exec.isTerminated();
    }

    @Override
    public boolean isTerminated() {
        if (isCommonPool) {
            return false;
        }
        RewindExecutor exec = activeDelegate();
        if (exec == null) {
            return super.isTerminated();
        }
        return exec.isTerminated();
    }

    @Override
    public boolean awaitTermination(long timeout, TimeUnit unit) throws InterruptedException {
        if (isCommonPool) {
            return false;
        }
        RewindExecutor exec = activeDelegate();
        if (exec == null) {
            return super.awaitTermination(timeout, unit);
        }
        return exec.awaitTermination(timeout, unit);
    }

    @Override
    public int getPoolSize() {
        RewindExecutor exec = activeDelegate();
        if (exec == null) {
            return isCommonPool ? ForkJoinPool.commonPool().getPoolSize() : super.getPoolSize();
        }
        return exec.getPoolSize();
    }

    @Override
    public int getQueuedSubmissionCount() {
        RewindExecutor exec = activeDelegate();
        if (exec == null) {
            return isCommonPool
                    ? ForkJoinPool.commonPool().getQueuedSubmissionCount()
                    : super.getQueuedSubmissionCount();
        }
        return exec.getQueuedTaskCount();
    }

    @Override
    public boolean hasQueuedSubmissions() {
        RewindExecutor exec = activeDelegate();
        if (exec == null) {
            return isCommonPool
                    ? ForkJoinPool.commonPool().hasQueuedSubmissions()
                    : super.hasQueuedSubmissions();
        }
        return exec.getQueuedTaskCount() > 0;
    }
}
