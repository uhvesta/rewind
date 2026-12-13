package dev.rewind.rt;

import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import java.lang.reflect.UndeclaredThrowableException;
import java.util.ArrayList;
import java.util.Collection;
import java.util.Iterator;
import java.util.List;
import java.util.concurrent.Callable;
import java.util.concurrent.ForkJoinPool;
import java.util.concurrent.ForkJoinTask;
import java.util.concurrent.Future;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.TimeUnit;
import java.util.function.Consumer;

/**
 * Cooperative implementation of the {@link ForkJoinPool} methods that were added after the JDK the
 * agent is compiled against (A1:MR-01): {@code lazySubmit}, {@code setParallelism}, {@code close}
 * (19), {@code externalSubmit} (20), {@code invokeAllUninterruptibly} (22) and the JDK 25
 * {@code ScheduledExecutorService} surface ({@code schedule}, {@code scheduleAtFixedRate},
 * {@code scheduleWithFixedDelay}, {@code submitWithTimeout}, {@code cancelDelayedTasksOnShutdown},
 * {@code getDelayedTaskCount}).
 *
 * <p>{@link RewindForkJoinPool} declares these methods with the exact JDK signatures but without
 * {@code @Override} (they do not exist at {@code --release 8/9}); on a JDK that has them they become
 * overrides at run time, so a call through {@code ForkJoinPool} or {@code ScheduledExecutorService}
 * reaches the cooperative delegate instead of the JDK's own workers and {@code DelayScheduler} thread
 * (real threads, real time). Inside a session everything runs on the per-session {@link RewindExecutor}
 * and its virtual-clock delay queue (the same machinery {@link RewindScheduledThreadPoolExecutor} uses).
 * Outside a session the JDK implementation is called through a {@code findSpecial} handle on the
 * {@code ForkJoinPool} method (or a virtual handle on the real common pool), resolved once at class
 * initialisation; on a JDK where the method does not exist the call fails with
 * {@link UnsupportedOperationException}. {@code setParallelism} is not virtualised inside a session
 * (the modelled pool has a fixed worker bound) and fails loudly there instead of silently resizing
 * only the unused real pool.
 */
final class RewindForkJoinPoolJdkApi {

    static final int SCHEDULE_RUNNABLE = 0;
    static final int SCHEDULE_CALLABLE = 1;
    static final int SCHEDULE_AT_FIXED_RATE = 2;
    static final int SCHEDULE_WITH_FIXED_DELAY = 3;
    static final int SUBMIT_WITH_TIMEOUT = 4;
    static final int CANCEL_DELAYED_TASKS_ON_SHUTDOWN = 5;
    static final int GET_DELAYED_TASK_COUNT = 6;
    static final int CLOSE = 7;
    static final int EXTERNAL_SUBMIT = 8;
    static final int LAZY_SUBMIT = 9;
    static final int INVOKE_ALL_UNINTERRUPTIBLY = 10;
    static final int SET_PARALLELISM = 11;

    private static final String[] NAMES = {
            "schedule", "schedule", "scheduleAtFixedRate", "scheduleWithFixedDelay", "submitWithTimeout",
            "cancelDelayedTasksOnShutdown", "getDelayedTaskCount", "close", "externalSubmit", "lazySubmit",
            "invokeAllUninterruptibly", "setParallelism",
    };

    private static final MethodType[] TYPES = {
            MethodType.methodType(ScheduledFuture.class, Runnable.class, long.class, TimeUnit.class),
            MethodType.methodType(ScheduledFuture.class, Callable.class, long.class, TimeUnit.class),
            MethodType.methodType(ScheduledFuture.class, Runnable.class, long.class, long.class, TimeUnit.class),
            MethodType.methodType(ScheduledFuture.class, Runnable.class, long.class, long.class, TimeUnit.class),
            MethodType.methodType(ForkJoinTask.class, Callable.class, long.class, TimeUnit.class, Consumer.class),
            MethodType.methodType(void.class),
            MethodType.methodType(long.class),
            MethodType.methodType(void.class),
            MethodType.methodType(ForkJoinTask.class, ForkJoinTask.class),
            MethodType.methodType(ForkJoinTask.class, ForkJoinTask.class),
            MethodType.methodType(List.class, Collection.class),
            MethodType.methodType(int.class, int.class),
    };

    /** JDK implementations of the methods above, for calls made while no session is active. */
    static final class JdkHandles {
        private final MethodHandle[] special = new MethodHandle[NAMES.length];
        private final MethodHandle[] virtual = new MethodHandle[NAMES.length];

        /**
         * @param lookup a full-privilege lookup created inside {@code subclass}, so that
         *               {@code findSpecial} may bind {@code ForkJoinPool}'s implementation
         */
        JdkHandles(MethodHandles.Lookup lookup, Class<? extends ForkJoinPool> subclass) {
            for (int i = 0; i < NAMES.length; i++) {
                try {
                    virtual[i] = lookup.findVirtual(ForkJoinPool.class, NAMES[i], TYPES[i]);
                    special[i] = lookup.findSpecial(ForkJoinPool.class, NAMES[i], TYPES[i], subclass);
                } catch (NoSuchMethodException | IllegalAccessException | RuntimeException absentOnThisJdk) {
                    virtual[i] = null;
                    special[i] = null;
                }
            }
        }

        /** Runs the JDK's own implementation on {@code self} (or on the real common pool). */
        Object invoke(ForkJoinPool self, boolean commonPool, int api, Object... args) {
            MethodHandle h = commonPool ? virtual[api] : special[api];
            if (h == null) {
                throw new UnsupportedOperationException("ForkJoinPool." + NAMES[api]
                        + " does not exist on Java " + System.getProperty("java.specification.version"));
            }
            Object[] full = new Object[args.length + 1];
            full[0] = commonPool ? ForkJoinPool.commonPool() : self;
            System.arraycopy(args, 0, full, 1, args.length);
            try {
                return h.invokeWithArguments(full);
            } catch (RuntimeException | Error e) {
                throw e;
            } catch (Throwable t) {
                throw new UndeclaredThrowableException(t);
            }
        }
    }

    // Per-pool delayed-task bookkeeping for the current session's delegate.
    private RewindExecutor trackedExec;
    private final List<ScheduledFuture<?>> delayedTasks = new ArrayList<>();
    private RewindExecutor timeoutExec;
    private boolean cancelDelayedOnShutdown;

    private void resetIfNewSessionLocked(RewindExecutor exec) {
        if (trackedExec != exec) {
            trackedExec = exec;
            delayedTasks.clear();
            timeoutExec = null;
            cancelDelayedOnShutdown = false;
        }
    }

    private <F extends ScheduledFuture<?>> F track(RewindExecutor exec, F future) {
        synchronized (this) {
            resetIfNewSessionLocked(exec);
            for (Iterator<ScheduledFuture<?>> it = delayedTasks.iterator(); it.hasNext(); ) {
                if (it.next().isDone()) {
                    it.remove();
                }
            }
            delayedTasks.add(future);
        }
        return future;
    }

    private static Runnable inPool(RewindExecutor exec, Runnable command) {
        if (command == null) {
            throw new NullPointerException();
        }
        return () -> {
            RewindExecutor prev = RewindHooks.pushForkJoinExecutor(exec);
            try {
                command.run();
            } finally {
                RewindHooks.popForkJoinExecutor(prev);
            }
        };
    }

    private static <V> Callable<V> inPool(RewindExecutor exec, Callable<V> callable) {
        if (callable == null) {
            throw new NullPointerException();
        }
        return () -> {
            RewindExecutor prev = RewindHooks.pushForkJoinExecutor(exec);
            try {
                return callable.call();
            } finally {
                RewindHooks.popForkJoinExecutor(prev);
            }
        };
    }

    ScheduledFuture<?> schedule(RewindExecutor exec, Runnable command, long delay, TimeUnit unit) {
        return track(exec, exec.schedule(inPool(exec, command), delay, unit));
    }

    <V> ScheduledFuture<V> schedule(RewindExecutor exec, Callable<V> callable, long delay, TimeUnit unit) {
        return track(exec, exec.schedule(inPool(exec, callable), delay, unit));
    }

    ScheduledFuture<?> scheduleAtFixedRate(RewindExecutor exec, Runnable command,
                                           long initialDelay, long period, TimeUnit unit) {
        return track(exec, exec.scheduleAtFixedRate(inPool(exec, command), initialDelay, period, unit));
    }

    ScheduledFuture<?> scheduleWithFixedDelay(RewindExecutor exec, Runnable command,
                                              long initialDelay, long delay, TimeUnit unit) {
        return track(exec, exec.scheduleWithFixedDelay(inPool(exec, command), initialDelay, delay, unit));
    }

    /**
     * Like the JDK, the timeout action runs on a separate delay-scheduler thread (here a one-worker
     * internal {@link RewindExecutor} per pool and session), so it fires on virtual time even when
     * every pool worker is busy, and it is cancelled as soon as the task completes.
     */
    <V> ForkJoinTask<V> submitWithTimeout(RewindForkJoinPoolSupport support, RewindExecutor exec,
                                          Callable<V> callable, long timeout, TimeUnit unit,
                                          Consumer<? super ForkJoinTask<V>> timeoutAction) {
        if (callable == null || unit == null) {
            throw new NullPointerException();
        }
        if (exec.isShutdown()) {
            throw new java.util.concurrent.RejectedExecutionException("ForkJoinPool is shut down");
        }
        RewindExecutor timer;
        synchronized (this) {
            resetIfNewSessionLocked(exec);
            timer = timeoutExec;
            if (timer == null) {
                timer = new RewindExecutor(1, null);
                timer.markInternalPool();
                timeoutExec = timer;
            }
        }
        TimedTask<V> task = new TimedTask<>(callable);
        task.timeout = timer.schedule(() -> task.onTimeout(timeoutAction), timeout, unit);
        support.submit(exec, task);
        return task;
    }

    void cancelDelayedTasksOnShutdown(RewindExecutor exec) {
        synchronized (this) {
            resetIfNewSessionLocked(exec);
            cancelDelayedOnShutdown = true;
        }
        if (exec.isShutdown()) {
            onShutdown(exec);
        }
    }

    /** Called after the delegate was shut down: applies {@link #cancelDelayedTasksOnShutdown}. */
    void onShutdown(RewindExecutor exec) {
        List<ScheduledFuture<?>> toCancel = new ArrayList<>();
        synchronized (this) {
            if (trackedExec != exec || !cancelDelayedOnShutdown) {
                return;
            }
            toCancel.addAll(delayedTasks);
        }
        // Cancel outside the monitor: cancel() takes the executor's cooperative lock.
        for (ScheduledFuture<?> f : toCancel) {
            if (!f.isDone() && f.getDelay(TimeUnit.NANOSECONDS) > 0L) {
                f.cancel(false);
            }
        }
    }

    long getDelayedTaskCount(RewindExecutor exec) {
        List<ScheduledFuture<?>> snapshot;
        synchronized (this) {
            if (trackedExec != exec) {
                return 0L;
            }
            snapshot = new ArrayList<>(delayedTasks);
        }
        long n = 0L;
        for (ScheduledFuture<?> f : snapshot) {
            if (!f.isDone() && f.getDelay(TimeUnit.NANOSECONDS) > 0L) {
                n++;
            }
        }
        return n;
    }

    /** {@code ForkJoinPool.close()}: shutdown, then wait (on virtual time) for termination. */
    static void close(RewindForkJoinPool pool, RewindExecutor exec) {
        if (exec.isTerminated()) {
            return;
        }
        pool.shutdown();
        boolean interrupted = false;
        boolean terminated = false;
        while (!terminated) {
            try {
                terminated = exec.awaitTermination(1L, TimeUnit.DAYS);
            } catch (InterruptedException e) {
                if (!interrupted) {
                    pool.shutdownNow();
                    interrupted = true;
                }
            }
        }
        if (interrupted) {
            Thread.currentThread().interrupt();
        }
    }

    static <T> List<Future<T>> invokeAllUninterruptibly(RewindForkJoinPoolSupport support, RewindExecutor exec,
                                                        Collection<? extends Callable<T>> tasks) {
        List<Future<T>> futures = new ArrayList<>(tasks.size());
        try {
            for (Callable<T> c : tasks) {
                futures.add(support.submit(exec, c));
            }
            for (int i = futures.size() - 1; i >= 0; --i) {
                ForkJoinTask<?> f = (ForkJoinTask<?>) futures.get(i);
                try {
                    RewindHooks.forkJoinTaskJoin(f);
                } catch (RewindAbortError abort) {
                    throw abort;
                } catch (RuntimeException | Error completedExceptionally) {
                    // quietlyJoin: the failure stays in the returned future.
                }
            }
            return futures;
        } catch (RuntimeException | Error t) {
            for (Future<T> f : futures) {
                f.cancel(true);
            }
            throw t;
        }
    }

    static UnsupportedOperationException notVirtualized(String method) {
        return new UnsupportedOperationException("ForkJoinPool." + method
                + " is not virtualized by rewind yet; it cannot be used inside a rewind session");
    }

    /** {@code submitWithTimeout} task: cancels its pending timeout once it completes. */
    static final class TimedTask<V> extends ForkJoinTask<V> {
        private static final long serialVersionUID = 1L;
        private final transient Callable<? extends V> callable;
        private V result;
        transient volatile ScheduledFuture<?> timeout;
        // Separate monitor: JDK 8-18 ForkJoinTask waits on the task's own monitor in external joins.
        private final transient Object runnerLock = new Object();
        private transient Thread runner;
        private transient boolean interruptedByTimeout;

        TimedTask(Callable<? extends V> callable) {
            this.callable = callable;
        }

        @Override
        public V getRawResult() {
            return result;
        }

        @Override
        protected void setRawResult(V value) {
            result = value;
        }

        @Override
        protected boolean exec() {
            synchronized (runnerLock) {
                runner = Thread.currentThread();
            }
            try {
                result = callable.call();
                return true;
            } catch (RuntimeException | Error e) {
                throw e;
            } catch (Exception e) {
                throw new RuntimeException(e);
            } finally {
                boolean clearInterrupt;
                synchronized (runnerLock) {
                    runner = null;
                    clearInterrupt = interruptedByTimeout;
                }
                if (clearInterrupt) {
                    // Do not leak the timeout's interrupt into the next task on this worker.
                    Thread.interrupted();
                }
                ScheduledFuture<?> t = timeout;
                if (t != null) {
                    t.cancel(false);
                }
            }
        }

        void onTimeout(Consumer<? super ForkJoinTask<V>> action) {
            if (isDone()) {
                return;
            }
            if (action == null) {
                cancel(true);
            } else {
                action.accept(this);
            }
            Thread r;
            synchronized (runnerLock) {
                r = runner;
                if (r != null) {
                    interruptedByTimeout = true;
                }
            }
            if (r != null) {
                r.interrupt();
            }
        }
    }
}
