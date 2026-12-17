package dev.rewind.rt;

import java.util.AbstractQueue;
import java.util.Collection;
import java.util.Iterator;
import java.util.List;
import java.util.NoSuchElementException;
import java.util.Objects;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.Callable;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.RejectedExecutionHandler;
import java.util.concurrent.RunnableScheduledFuture;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.ScheduledThreadPoolExecutor;
import java.util.concurrent.ThreadFactory;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;

/**
 * Cooperative ScheduledThreadPoolExecutor subclass delegating to RewindExecutor
 * so scheduled tasks execute deterministically under RewindScheduler.
 */
public class RewindScheduledThreadPoolExecutor extends ScheduledThreadPoolExecutor {
    private final RewindExecutor delegate;
    private final BlockingQueue<Runnable> queueView = new DelegateQueueView();
    private volatile int corePoolSize;
    private volatile int maximumPoolSize = Integer.MAX_VALUE;

    public RewindScheduledThreadPoolExecutor(int corePoolSize) {
        this(corePoolSize, Executors.defaultThreadFactory(), new ThreadPoolExecutor.AbortPolicy());
    }

    public RewindScheduledThreadPoolExecutor(int corePoolSize, ThreadFactory threadFactory) {
        this(corePoolSize, threadFactory, new ThreadPoolExecutor.AbortPolicy());
    }

    public RewindScheduledThreadPoolExecutor(int corePoolSize, RejectedExecutionHandler handler) {
        this(corePoolSize, Executors.defaultThreadFactory(), handler);
    }

    public RewindScheduledThreadPoolExecutor(
            int corePoolSize,
            ThreadFactory threadFactory,
            RejectedExecutionHandler handler) {
        super(corePoolSize, threadFactory, handler);
        this.corePoolSize = corePoolSize;
        this.delegate = new RewindExecutor(Math.max(1, corePoolSize), threadFactory, false, this);
    }

    void invokeBeforeExecute(Thread t, Runnable r) {
        beforeExecute(t, r);
    }

    void invokeAfterExecute(Runnable r, Throwable t) {
        afterExecute(r, t);
    }

    void invokeTerminated() {
        terminated();
    }

    <V> RunnableScheduledFuture<V> invokeDecorateTask(
            Runnable runnable, RunnableScheduledFuture<V> task) {
        return decorateTask(runnable, task);
    }

    <V> RunnableScheduledFuture<V> invokeDecorateTask(
            Callable<V> callable, RunnableScheduledFuture<V> task) {
        return decorateTask(callable, task);
    }

    @Override
    public void execute(Runnable command) {
        schedule(command, 0L, TimeUnit.NANOSECONDS);
    }

    @Override
    public Future<?> submit(Runnable task) {
        return schedule(task, 0L, TimeUnit.NANOSECONDS);
    }

    @Override
    public <T> Future<T> submit(Runnable task, T result) {
        return schedule(Executors.callable(task, result), 0L, TimeUnit.NANOSECONDS);
    }

    @Override
    public <T> Future<T> submit(Callable<T> task) {
        return schedule(task, 0L, TimeUnit.NANOSECONDS);
    }

    @Override
    public <T> List<Future<T>> invokeAll(Collection<? extends Callable<T>> tasks) throws InterruptedException {
        return delegate.invokeAll(tasks);
    }

    @Override
    public <T> List<Future<T>> invokeAll(Collection<? extends Callable<T>> tasks, long timeout, TimeUnit unit)
            throws InterruptedException {
        return delegate.invokeAll(tasks, timeout, unit);
    }

    @Override
    public <T> T invokeAny(Collection<? extends Callable<T>> tasks) throws InterruptedException, ExecutionException {
        return delegate.invokeAny(tasks);
    }

    @Override
    public <T> T invokeAny(Collection<? extends Callable<T>> tasks, long timeout, TimeUnit unit)
            throws InterruptedException, ExecutionException, TimeoutException {
        return delegate.invokeAny(tasks, timeout, unit);
    }

    @Override
    public ScheduledFuture<?> schedule(Runnable command, long delay, TimeUnit unit) {
        return delegate.schedule(command, delay, unit);
    }

    @Override
    public <V> ScheduledFuture<V> schedule(Callable<V> callable, long delay, TimeUnit unit) {
        return delegate.schedule(callable, delay, unit);
    }

    @Override
    public ScheduledFuture<?> scheduleAtFixedRate(Runnable command, long initialDelay, long period, TimeUnit unit) {
        return delegate.scheduleAtFixedRate(command, initialDelay, period, unit);
    }

    @Override
    public ScheduledFuture<?> scheduleWithFixedDelay(Runnable command, long initialDelay, long delay, TimeUnit unit) {
        return delegate.scheduleWithFixedDelay(command, initialDelay, delay, unit);
    }

    @Override
    public void shutdown() {
        delegate.shutdown();
    }

    @Override
    public List<Runnable> shutdownNow() {
        return delegate.shutdownNow();
    }

    @Override
    public boolean isShutdown() {
        return delegate.isShutdown();
    }

    @Override
    public boolean isTerminating() {
        return delegate.isShutdown() && !delegate.isTerminated();
    }

    @Override
    public boolean isTerminated() {
        return delegate.isTerminated();
    }

    @Override
    public boolean awaitTermination(long timeout, TimeUnit unit) throws InterruptedException {
        return delegate.awaitTermination(timeout, unit);
    }

    int getCorePoolSizeRaw() {
        return corePoolSize;
    }

    void setCorePoolSizeRaw(int corePoolSize) {
        this.corePoolSize = corePoolSize;
    }

    int getMaximumPoolSizeRaw() {
        return maximumPoolSize;
    }

    void setMaximumPoolSizeRaw(int maximumPoolSize) {
        this.maximumPoolSize = maximumPoolSize;
    }

    @Override
    public int getCorePoolSize() {
        return corePoolSize;
    }

    @Override
    public void setCorePoolSize(int corePoolSize) {
        if (corePoolSize < 0) {
            throw new IllegalArgumentException();
        }
        if (delegate == null) {
            if (corePoolSize > this.maximumPoolSize) {
                throw new IllegalArgumentException();
            }
            this.corePoolSize = corePoolSize;
            return;
        }
        delegate.updateCorePoolSize(corePoolSize, this);
    }

    @Override
    public int getPoolSize() {
        return delegate.getPoolSize();
    }

    @Override
    public int getActiveCount() {
        return delegate.getActiveWorkerCount();
    }

    @Override
    public int getLargestPoolSize() {
        return delegate.getLargestPoolSize();
    }

    @Override
    public long getCompletedTaskCount() {
        return delegate.getCompletedTaskCount();
    }

    @Override
    public long getTaskCount() {
        return delegate.getTaskCount();
    }

    @Override
    public int getMaximumPoolSize() {
        return maximumPoolSize;
    }

    @Override
    public void setMaximumPoolSize(int maximumPoolSize) {
        if (maximumPoolSize <= 0) {
            throw new IllegalArgumentException();
        }
        if (delegate == null) {
            if (maximumPoolSize < this.corePoolSize) {
                throw new IllegalArgumentException();
            }
            this.maximumPoolSize = maximumPoolSize;
            return;
        }
        delegate.updateMaximumPoolSize(maximumPoolSize, this);
    }

    @Override
    public void setThreadFactory(ThreadFactory threadFactory) {
        super.setThreadFactory(threadFactory);
        if (delegate != null) {
            delegate.setThreadFactory(threadFactory);
        }
    }

    @Override
    public BlockingQueue<Runnable> getQueue() {
        return queueView;
    }

    @Override
    public boolean remove(Runnable task) {
        return queueView.remove(task);
    }

    @Override
    public void purge() {
        delegate.purgeCancelledTasks();
    }

    @Override
    public boolean prestartCoreThread() {
        return delegate.prestartCoreWorker();
    }

    @Override
    public int prestartAllCoreThreads() {
        int n = 0;
        while (delegate.prestartCoreWorker()) {
            n++;
        }
        return n;
    }

    /**
     * A2:TIME-10: the shutdown policies are inherited state of the (unused) JDK superclass; mirror them
     * into the cooperative delegate, which owns the queue and decides what runs after shutdown.
     */
    @Override
    public void setContinueExistingPeriodicTasksAfterShutdownPolicy(boolean value) {
        super.setContinueExistingPeriodicTasksAfterShutdownPolicy(value);
        if (delegate != null) {
            delegate.setShutdownPolicies(value, getExecuteExistingDelayedTasksAfterShutdownPolicy());
        }
    }

    @Override
    public void setExecuteExistingDelayedTasksAfterShutdownPolicy(boolean value) {
        super.setExecuteExistingDelayedTasksAfterShutdownPolicy(value);
        if (delegate != null) {
            delegate.setShutdownPolicies(getContinueExistingPeriodicTasksAfterShutdownPolicy(), value);
        }
    }

    @Override
    public void setRemoveOnCancelPolicy(boolean value) {
        delegate.setRemoveOnCancelPolicy(value);
    }

    @Override
    public boolean getRemoveOnCancelPolicy() {
        return delegate.getRemoveOnCancelPolicy();
    }

    private final class DelegateQueueView extends AbstractQueue<Runnable> implements BlockingQueue<Runnable> {
        @Override
        public Iterator<Runnable> iterator() {
            List<RewindExecutor.QueueEntry> snapshot = delegate.snapshotQueueEntries();
            return new Iterator<Runnable>() {
                private int idx = 0;
                private RewindExecutor.QueueEntry last = null;

                @Override
                public boolean hasNext() {
                    return idx < snapshot.size();
                }

                @Override
                public Runnable next() {
                    if (idx >= snapshot.size()) {
                        throw new NoSuchElementException();
                    }
                    last = snapshot.get(idx++);
                    RewindScheduler.mergeScopedHb(last.submitHb);
                    return last.task;
                }

                @Override
                public void remove() {
                    if (last == null) {
                        throw new IllegalStateException();
                    }
                    delegate.removeQueuedEntry(last);
                    last = null;
                }
            };
        }

        @Override
        public int size() {
            return delegate.getQueuedTaskCount();
        }

        @Override
        public boolean isEmpty() {
            return delegate.getQueuedTaskCount() == 0;
        }

        @Override
        public boolean contains(Object o) {
            return delegate.queueContains(o);
        }

        @Override
        public boolean remove(Object o) {
            return delegate.removeQueuedTask(o);
        }

        @Override
        public void clear() {
            delegate.clearQueue();
        }

        @Override
        public boolean offer(Runnable e) {
            return delegate.offerToQueue(e);
        }

        @Override
        public void put(Runnable e) {
            offer(e);
        }

        @Override
        public boolean offer(Runnable e, long timeout, TimeUnit unit) {
            return offer(e);
        }

        @Override
        public Runnable poll() {
            return delegate.pollQueuedTask();
        }

        @Override
        public Runnable peek() {
            return delegate.peekQueuedTask();
        }

        @Override
        public Runnable take() throws InterruptedException {
            return delegate.takeQueuedTask();
        }

        @Override
        public Runnable poll(long timeout, TimeUnit unit) throws InterruptedException {
            Objects.requireNonNull(unit);
            return delegate.pollQueuedTask(timeout, unit);
        }

        @Override
        public int remainingCapacity() {
            return Integer.MAX_VALUE;
        }

        @Override
        public int drainTo(Collection<? super Runnable> c) {
            return drainTo(c, Integer.MAX_VALUE);
        }

        @Override
        public int drainTo(Collection<? super Runnable> c, int maxElements) {
            Objects.requireNonNull(c);
            if (c == this) {
                throw new IllegalArgumentException();
            }
            return delegate.drainQueueTo(c, maxElements);
        }

        @Override
        public Object[] toArray() {
            return delegate.snapshotQueueWithHb().toArray();
        }

        @Override
        public <T> T[] toArray(T[] a) {
            return delegate.snapshotQueueWithHb().toArray(a);
        }
    }
}
