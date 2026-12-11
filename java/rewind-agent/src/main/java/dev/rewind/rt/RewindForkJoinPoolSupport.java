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
            ForkJoinPool.commonPool().execute(wrappedTask);
            return;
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
        dispatchTask(exec, () -> runForkJoinTask(exec, task));
    }

    <T> ForkJoinTask<T> submit(RewindExecutor exec, ForkJoinTask<T> task) {
        if (task == null) {
            throw new NullPointerException();
        }
        dispatchTask(exec, () -> runForkJoinTask(exec, task));
        return task;
    }

    <T> ForkJoinTask<T> submit(RewindExecutor exec, Callable<T> task) {
        if (task == null) {
            throw new NullPointerException();
        }
        ForkJoinTask<T> fjTask = ForkJoinTask.adapt(task);
        dispatchTask(exec, () -> runForkJoinTask(exec, fjTask));
        return fjTask;
    }

    <T> ForkJoinTask<T> submit(RewindExecutor exec, Runnable task, T result) {
        if (task == null) {
            throw new NullPointerException();
        }
        ForkJoinTask<T> fjTask = ForkJoinTask.adapt(task, result);
        dispatchTask(exec, () -> runForkJoinTask(exec, fjTask));
        return fjTask;
    }

    ForkJoinTask<?> submitRunnable(RewindExecutor exec, Runnable task) {
        if (task == null) {
            throw new NullPointerException();
        }
        ForkJoinTask<?> fjTask = ForkJoinTask.adapt(task);
        dispatchTask(exec, () -> runForkJoinTask(exec, fjTask));
        return fjTask;
    }

    <T> T invoke(RewindExecutor exec, ForkJoinTask<T> task) {
        if (task == null) {
            throw new NullPointerException();
        }
        Future<?> f = exec.submit(() -> runForkJoinTask(exec, task));
        awaitCooperativeFuture(f);
        return task.join();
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
