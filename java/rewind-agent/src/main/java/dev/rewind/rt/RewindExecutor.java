package dev.rewind.rt;

import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Deque;
import java.util.List;
import java.util.concurrent.AbstractExecutorService;
import java.util.concurrent.Callable;
import java.util.concurrent.CancellationException;
import java.util.concurrent.Delayed;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.RunnableScheduledFuture;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.ThreadFactory;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.locks.Condition;

/**
 * Cooperative ScheduledExecutorService backed by RewindThread workers and
 * RewindReentrantLock/Condition so pool tasks execute deterministically without OS blocking.
 */
public final class RewindExecutor extends AbstractExecutorService implements ScheduledExecutorService {

    private final int maxPoolSize;
    private final ThreadFactory threadFactory;
    private final RewindReentrantLock lock = new RewindReentrantLock();
    private final Condition notEmpty = lock.newCondition();
    private final Condition terminatedCond = lock.newCondition();
    private final Deque<Runnable> queue = new ArrayDeque<>();
    private final List<Thread> workers = new ArrayList<>();
    private boolean shutdown = false;
    private boolean shutdownNow = false;
    private int activeWorkers = 0;

    public RewindExecutor(int poolSize, ThreadFactory threadFactory) {
        this.maxPoolSize = Math.max(1, poolSize);
        this.threadFactory = threadFactory;
    }

    @Override
    public void execute(Runnable command) {
        if (command == null) {
            throw new NullPointerException();
        }
        lock.lock();
        try {
            if (shutdown) {
                throw new java.util.concurrent.RejectedExecutionException("Executor is shut down");
            }
            queue.addLast(command);
            if (workers.size() < maxPoolSize) {
                spawnWorkerLocked();
            }
            notEmpty.signal();
        } finally {
            lock.unlock();
        }
    }

    private void spawnWorkerLocked() {
        Runnable loop = this::workerLoop;
        Thread t;
        if (threadFactory != null) {
            t = threadFactory.newThread(loop);
            if (!(t instanceof RewindThread)) {
                RewindThread rt = new RewindThread(loop, t.getName());
                rt.setDaemon(t.isDaemon());
                if (t.getUncaughtExceptionHandler() != null) {
                    rt.setUncaughtExceptionHandler(t.getUncaughtExceptionHandler());
                }
                t = rt;
            }
        } else {
            t = new RewindThread(loop, "rewind-pool-" + (workers.size() + 1));
        }
        workers.add(t);
        activeWorkers++;
        t.start();
    }

    private void workerLoop() {
        try {
            while (true) {
                Runnable task;
                lock.lock();
                try {
                    while (queue.isEmpty() && !shutdown && !shutdownNow) {
                        notEmpty.await();
                    }
                    if (shutdownNow || (shutdown && queue.isEmpty())) {
                        return;
                    }
                    task = queue.pollFirst();
                } catch (InterruptedException e) {
                    if (shutdownNow || (shutdown && queue.isEmpty())) {
                        return;
                    }
                    continue;
                } finally {
                    lock.unlock();
                }
                if (task != null) {
                    task.run();
                }
            }
        } finally {
            lock.lock();
            try {
                activeWorkers--;
                if (shutdown && activeWorkers == 0 && queue.isEmpty()) {
                    terminatedCond.signalAll();
                }
            } finally {
                lock.unlock();
            }
        }
    }

    @Override
    public void shutdown() {
        lock.lock();
        try {
            shutdown = true;
            notEmpty.signalAll();
            if (activeWorkers == 0 && queue.isEmpty()) {
                terminatedCond.signalAll();
            }
        } finally {
            lock.unlock();
        }
    }

    @Override
    public List<Runnable> shutdownNow() {
        lock.lock();
        try {
            shutdown = true;
            shutdownNow = true;
            List<Runnable> remaining = new ArrayList<>(queue);
            queue.clear();
            notEmpty.signalAll();
            for (Thread w : workers) {
                w.interrupt();
            }
            if (activeWorkers == 0) {
                terminatedCond.signalAll();
            }
            return remaining;
        } finally {
            lock.unlock();
        }
    }

    @Override
    public boolean isShutdown() {
        lock.lock();
        try {
            return shutdown;
        } finally {
            lock.unlock();
        }
    }

    @Override
    public boolean isTerminated() {
        lock.lock();
        try {
            return shutdown && activeWorkers == 0 && queue.isEmpty();
        } finally {
            lock.unlock();
        }
    }

    @Override
    public boolean awaitTermination(long timeout, TimeUnit unit) throws InterruptedException {
        long nanos = unit.toNanos(timeout);
        lock.lock();
        try {
            while (!(shutdown && activeWorkers == 0 && queue.isEmpty())) {
                if (nanos <= 0L) {
                    return false;
                }
                nanos = terminatedCond.awaitNanos(nanos);
            }
            return true;
        } finally {
            lock.unlock();
        }
    }

    @Override
    protected <T> java.util.concurrent.RunnableFuture<T> newTaskFor(Runnable runnable, T value) {
        return new RewindScheduledFuture<>(this, () -> {
            runnable.run();
            return value;
        }, 0L, 0L);
    }

    @Override
    protected <T> java.util.concurrent.RunnableFuture<T> newTaskFor(Callable<T> callable) {
        return new RewindScheduledFuture<>(this, callable, 0L, 0L);
    }

    @Override
    public ScheduledFuture<?> schedule(Runnable command, long delay, TimeUnit unit) {
        return schedule(() -> {
            command.run();
            return null;
        }, delay, unit);
    }

    @Override
    public <V> ScheduledFuture<V> schedule(Callable<V> callable, long delay, TimeUnit unit) {
        long delayNs = Math.max(0L, unit.toNanos(delay));
        RewindScheduledFuture<V> future = new RewindScheduledFuture<>(this, callable, delayNs, 0L);
        execute(future);
        return future;
    }

    @Override
    public ScheduledFuture<?> scheduleAtFixedRate(Runnable command, long initialDelay, long period, TimeUnit unit) {
        if (period <= 0L) throw new IllegalArgumentException();
        long initNs = Math.max(0L, unit.toNanos(initialDelay));
        long periodNs = Math.max(1L, unit.toNanos(period));
        RewindScheduledFuture<Void> future = new RewindScheduledFuture<>(this, () -> {
            command.run();
            return null;
        }, initNs, periodNs);
        execute(future);
        return future;
    }

    @Override
    public ScheduledFuture<?> scheduleWithFixedDelay(Runnable command, long initialDelay, long delay, TimeUnit unit) {
        if (delay <= 0L) throw new IllegalArgumentException();
        long initNs = Math.max(0L, unit.toNanos(initialDelay));
        long delayNs = Math.max(1L, unit.toNanos(delay));
        RewindScheduledFuture<Void> future = new RewindScheduledFuture<>(this, () -> {
            command.run();
            return null;
        }, initNs, -delayNs);
        execute(future);
        return future;
    }

    private void requeuePeriodic(RewindScheduledFuture<?> future) {
        lock.lock();
        try {
            if (shutdown || shutdownNow || future.isCancelled() || !RewindScheduler.isActive()) {
                return;
            }
            queue.addLast(future);
            notEmpty.signal();
        } finally {
            lock.unlock();
        }
    }

    private static final class RewindScheduledFuture<V> implements RunnableScheduledFuture<V> {
        private final RewindExecutor owner;
        private final Callable<V> callable;
        private volatile long delayNs;
        private final long periodNs;
        private final RewindReentrantLock lock = new RewindReentrantLock();
        private final Condition doneCond = lock.newCondition();
        private boolean done = false;
        private boolean cancelled = false;
        private Thread runner = null;
        private V value;
        private Throwable error;

        RewindScheduledFuture(RewindExecutor owner, Callable<V> callable, long delayNs, long periodNs) {
            this.owner = owner;
            this.callable = callable;
            this.delayNs = delayNs;
            this.periodNs = periodNs;
        }

        @Override
        public void run() {
            lock.lock();
            try {
                if (done || cancelled) return;
                runner = Thread.currentThread();
            } finally {
                lock.unlock();
            }
            boolean wasCancelled = false;
            try {
                long dNs = delayNs;
                if (dNs > 0L) {
                    RewindHooks.threadSleep(dNs / 1_000_000L, (int) (dNs % 1_000_000L), "RewindExecutor.java", 0);
                }
                if (isCancelled()) return;
                V res = callable.call();
                if (periodNs != 0L) {
                    lock.lock();
                    try {
                        runner = null;
                    } finally {
                        lock.unlock();
                    }
                    if (!isCancelled() && !owner.isShutdown() && RewindScheduler.isActive()) {
                        delayNs = Math.abs(periodNs);
                        owner.requeuePeriodic(this);
                    }
                    return;
                }
                lock.lock();
                try {
                    runner = null;
                    if (!cancelled) {
                        value = res;
                        done = true;
                        doneCond.signalAll();
                    }
                } finally {
                    lock.unlock();
                }
            } catch (Throwable t) {
                lock.lock();
                try {
                    runner = null;
                    if (!cancelled) {
                        error = t;
                        done = true;
                        doneCond.signalAll();
                    }
                } finally {
                    lock.unlock();
                }
            } finally {
                lock.lock();
                try {
                    runner = null;
                    wasCancelled = cancelled;
                } finally {
                    lock.unlock();
                }
                if (wasCancelled) {
                    // Prevent cancellation interrupt from leaking to the next task on this worker thread.
                    Thread.interrupted();
                }
            }
        }

        @Override
        public boolean isPeriodic() {
            return periodNs != 0L;
        }

        @Override
        public long getDelay(TimeUnit unit) {
            return unit.convert(delayNs, TimeUnit.NANOSECONDS);
        }

        @Override
        public int compareTo(Delayed o) {
            return Long.compare(getDelay(TimeUnit.NANOSECONDS), o.getDelay(TimeUnit.NANOSECONDS));
        }

        @Override
        public boolean cancel(boolean mayInterruptIfRunning) {
            Thread toInterrupt = null;
            lock.lock();
            try {
                if (done) return false;
                cancelled = true;
                done = true;
                if (mayInterruptIfRunning) {
                    toInterrupt = runner;
                }
                doneCond.signalAll();
            } finally {
                lock.unlock();
            }
            if (toInterrupt != null) {
                toInterrupt.interrupt();
            }
            return true;
        }

        @Override
        public boolean isCancelled() {
            lock.lock();
            try {
                return cancelled;
            } finally {
                lock.unlock();
            }
        }

        @Override
        public boolean isDone() {
            lock.lock();
            try {
                return done;
            } finally {
                lock.unlock();
            }
        }

        @Override
        public V get() throws InterruptedException, ExecutionException {
            lock.lock();
            try {
                while (!done) {
                    doneCond.await();
                }
                if (cancelled) throw new CancellationException();
                if (error != null) throw new ExecutionException(error);
                return value;
            } finally {
                lock.unlock();
            }
        }

        @Override
        public V get(long timeout, TimeUnit unit) throws InterruptedException, ExecutionException, TimeoutException {
            long nanos = unit.toNanos(timeout);
            lock.lock();
            try {
                while (!done) {
                    if (nanos <= 0L) throw new TimeoutException();
                    nanos = doneCond.awaitNanos(nanos);
                }
                if (cancelled) throw new CancellationException();
                if (error != null) throw new ExecutionException(error);
                return value;
            } finally {
                lock.unlock();
            }
        }
    }
}
