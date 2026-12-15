package dev.rewind.rt;

import java.lang.ref.WeakReference;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Collection;
import java.util.Deque;
import java.util.Iterator;
import java.util.List;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.Callable;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Future;
import java.util.concurrent.RejectedExecutionHandler;
import java.util.concurrent.RunnableFuture;
import java.util.concurrent.SynchronousQueue;
import java.util.concurrent.ThreadFactory;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.locks.Condition;

/**
 * Cooperative ThreadPoolExecutor subclass backed by RewindThread workers and
 * RewindReentrantLock/Condition so thread pools execute deterministically under RewindScheduler.
 */
public class RewindThreadPoolExecutor extends ThreadPoolExecutor {
    private static final List<WeakReference<RewindThreadPoolExecutor>> SESSION_EXECUTORS = new ArrayList<>();

    // A2:JMM-11: no HB through the bookkeeping lock. execute() publishes the submitter's clock on the task
    // (taskHb, independent of the user's workQueue type), the worker acquires it before running the task;
    // worker exits accumulate into exitHb for an awaitTermination() that returns true.
    private final RewindReentrantLock lock = new RewindReentrantLock(false, true, false);
    private final ElementHb taskHb = new ElementHb();
    private final RewindScheduler.SessionHb exitHb = new RewindScheduler.SessionHb();
    private final Condition taskAvailable = lock.newCondition();
    private final Condition terminatedCond = lock.newCondition();
    private final BlockingQueue<Runnable> workQueue;
    private final Deque<Runnable> handoffQueue = new ArrayDeque<>();
    private final List<Thread> workers = new ArrayList<>();

    private volatile int corePoolSize;
    private volatile int maximumPoolSize;
    private volatile long keepAliveTimeNs;
    private volatile boolean allowCoreTimeOut = false;
    private volatile ThreadFactory threadFactory;
    private volatile RejectedExecutionHandler rejectedHandler;
    private volatile boolean sessionRegistered = false;
    private final String createdLoc;

    private volatile boolean shutdown = false;
    private boolean shutdownNow = false;
    private int activeCount = 0;
    private int idleWorkers = 0;
    private int largestPoolSize = 0;
    private long completedTaskCount = 0L;

    public RewindThreadPoolExecutor(
            int corePoolSize,
            int maximumPoolSize,
            long keepAliveTime,
            TimeUnit unit,
            BlockingQueue<Runnable> workQueue) {
        this(corePoolSize, maximumPoolSize, keepAliveTime, unit, workQueue,
                RewindHooks.defaultThreadFactory(), new AbortPolicy());
    }

    public RewindThreadPoolExecutor(
            int corePoolSize,
            int maximumPoolSize,
            long keepAliveTime,
            TimeUnit unit,
            BlockingQueue<Runnable> workQueue,
            ThreadFactory threadFactory) {
        this(corePoolSize, maximumPoolSize, keepAliveTime, unit, workQueue,
                threadFactory, new AbortPolicy());
    }

    public RewindThreadPoolExecutor(
            int corePoolSize,
            int maximumPoolSize,
            long keepAliveTime,
            TimeUnit unit,
            BlockingQueue<Runnable> workQueue,
            RejectedExecutionHandler handler) {
        this(corePoolSize, maximumPoolSize, keepAliveTime, unit, workQueue,
                RewindHooks.defaultThreadFactory(), handler);
    }

    public RewindThreadPoolExecutor(
            int corePoolSize,
            int maximumPoolSize,
            long keepAliveTime,
            TimeUnit unit,
            BlockingQueue<Runnable> workQueue,
            ThreadFactory threadFactory,
            RejectedExecutionHandler handler) {
        super(corePoolSize, maximumPoolSize, keepAliveTime, unit, workQueue, threadFactory, handler);
        this.corePoolSize = corePoolSize;
        this.maximumPoolSize = maximumPoolSize;
        this.keepAliveTimeNs = unit.toNanos(keepAliveTime);
        this.workQueue = workQueue;
        this.threadFactory = threadFactory;
        this.rejectedHandler = handler;
        if (RewindScheduler.isCheckResourceLeaksActive()) {
            this.createdLoc = RewindHooks.captureUserCallerLoc();
        } else {
            RewindLoc.clear();
            this.createdLoc = "";
        }
        registerIfActive();
    }

    private void registerIfActive() {
        if (sessionRegistered || !RewindScheduler.isActive()) {
            return;
        }
        synchronized (SESSION_EXECUTORS) {
            if (!sessionRegistered && RewindScheduler.isActive()) {
                Iterator<WeakReference<RewindThreadPoolExecutor>> it = SESSION_EXECUTORS.iterator();
                while (it.hasNext()) {
                    if (it.next().get() == null) {
                        it.remove();
                    }
                }
                SESSION_EXECUTORS.add(new WeakReference<>(this));
                sessionRegistered = true;
            }
        }
    }

    /**
     * Shuts down all RewindThreadPoolExecutor instances registered during the current session.
     * Called at session end so worker RewindThreads exit cleanly without leaking across runs.
     */
    public static void shutdownAllForSession() {
        List<RewindThreadPoolExecutor> toShutdown;
        synchronized (SESSION_EXECUTORS) {
            toShutdown = new ArrayList<>(SESSION_EXECUTORS.size());
            for (WeakReference<RewindThreadPoolExecutor> ref : SESSION_EXECUTORS) {
                RewindThreadPoolExecutor exec = ref.get();
                if (exec != null) {
                    exec.sessionRegistered = false;
                    toShutdown.add(exec);
                }
            }
            SESSION_EXECUTORS.clear();
        }
        for (RewindThreadPoolExecutor exec : toShutdown) {
            try {
                exec.shutdownNow();
            } catch (Throwable ignored) {
            }
        }
    }

    public static void collectUnclosedForLeakCheck(List<String> out) {
        if (out == null) {
            return;
        }
        synchronized (SESSION_EXECUTORS) {
            Iterator<WeakReference<RewindThreadPoolExecutor>> it = SESSION_EXECUTORS.iterator();
            while (it.hasNext()) {
                RewindThreadPoolExecutor exec = it.next().get();
                if (exec == null) {
                    it.remove();
                    continue;
                }
                if (!exec.shutdown) {
                    out.add(exec.createdLoc != null ? exec.createdLoc : "");
                }
            }
        }
    }

    @Override
    protected <T> RunnableFuture<T> newTaskFor(Runnable runnable, T value) {
        return new RewindFutureTask<>(runnable, value);
    }

    @Override
    protected <T> RunnableFuture<T> newTaskFor(Callable<T> callable) {
        return new RewindFutureTask<>(callable);
    }

    @Override
    public <T> List<Future<T>> invokeAll(Collection<? extends Callable<T>> tasks)
            throws InterruptedException {
        return RewindExecutor.doInvokeAll(this, this::newTaskFor, tasks);
    }

    @Override
    public <T> List<Future<T>> invokeAll(Collection<? extends Callable<T>> tasks, long timeout, TimeUnit unit)
            throws InterruptedException {
        return RewindExecutor.doInvokeAll(this, this::newTaskFor, tasks, timeout, unit);
    }

    @Override
    public <T> T invokeAny(Collection<? extends Callable<T>> tasks)
            throws InterruptedException, ExecutionException {
        try {
            return RewindExecutor.doInvokeAny(this, tasks, false, 0L);
        } catch (TimeoutException cannotHappen) {
            throw new ExecutionException(cannotHappen);
        }
    }

    @Override
    public <T> T invokeAny(Collection<? extends Callable<T>> tasks, long timeout, TimeUnit unit)
            throws InterruptedException, ExecutionException, TimeoutException {
        return RewindExecutor.doInvokeAny(this, tasks, true, unit.toNanos(timeout));
    }

    @Override
    public void execute(Runnable command) {
        if (command == null) throw new NullPointerException();
        boolean rejected = false;
        lock.lock();
        try {
            if (shutdown) {
                rejected = true;
            } else if (workers.size() < corePoolSize) {
                spawnWorkerLocked(command);
            } else if (workQueue instanceof SynchronousQueue) {
                // Only hand off when at least one idle waiter has not already been claimed by handoffQueue (Z-JVM-02).
                if (idleWorkers > handoffQueue.size()) {
                    handoffQueue.addLast(command);
                    taskHb.put(command);
                    taskAvailable.signal();
                } else if (workers.size() < maximumPoolSize) {
                    spawnWorkerLocked(command);
                } else {
                    rejected = true;
                }
            } else if (workQueue.offer(command)) {
                taskHb.put(command);
                if (workers.isEmpty() && maximumPoolSize > 0) {
                    spawnWorkerLocked(null);
                } else {
                    taskAvailable.signal();
                }
            } else if (workers.size() < maximumPoolSize) {
                spawnWorkerLocked(command);
            } else {
                rejected = true;
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
        if (rejected) {
            rejectedHandler.rejectedExecution(command, this);
        }
    }

    private void spawnWorkerLocked(Runnable firstTask) {
        final Runnable initial = firstTask;
        final long[] initialHb = firstTask != null ? RewindScheduler.snapshotAndBumpHbClock() : null;
        Runnable loop = () -> workerLoop(initial, initialHb);
        Thread t = threadFactory != null ? threadFactory.newThread(loop) : null;
        if (t == null) {
            t = new RewindThread(loop, "rewind-tpe-" + (workers.size() + 1));
        } else if (!(t instanceof RewindThread)) {
            RewindThread rt = new RewindThread(loop, t.getName());
            rt.setDaemon(t.isDaemon());
            if (t.getUncaughtExceptionHandler() != null) {
                rt.setUncaughtExceptionHandler(t.getUncaughtExceptionHandler());
            }
            rt.setContextClassLoader(t.getContextClassLoader());
            rt.setPriority(t.getPriority());
            t = rt;
        }
        workers.add(t);
        if (workers.size() > largestPoolSize) {
            largestPoolSize = workers.size();
        }
        t.start();
    }

    private void workerLoop(Runnable firstTask, long[] firstTaskHb) {
        Runnable task = firstTask;
        long[] pendingFirstTaskHb = firstTaskHb;
        boolean countedActive = false;
        Throwable uncaught = null;
        boolean completedAbruptly = false;
        boolean aborted = false;
        try {
            while (true) {
                if (task == null) {
                    lock.lock();
                    try {
                        if (countedActive) {
                            activeCount--;
                            countedActive = false;
                        }
                        long remainingNanos = -1L;
                        boolean timedWait = false;
                        while (true) {
                            if (shutdownNow) {
                                return;
                            }
                            RewindExecutor.clearCurrentThreadInterruptWithoutHb();
                            task = pollTaskLocked();
                            if (task != null) {
                                taskHb.take(task);
                                activeCount++;
                                countedActive = true;
                                break;
                            }
                            if (shutdown && isQueuesEmptyLocked()) {
                                return;
                            }
                            long ka = keepAliveTimeNs;
                            boolean canTimeout = allowCoreTimeOut || workers.size() > corePoolSize;
                            if (timedWait && canTimeout && remainingNanos <= 0L) {
                                return;
                            }
                            boolean timed = canTimeout && ka > 0L;
                            if (timed) {
                                remainingNanos = !timedWait ? ka : Math.min(remainingNanos, ka);
                                timedWait = true;
                            } else {
                                timedWait = false;
                                remainingNanos = -1L;
                            }
                            idleWorkers++;
                            try {
                                if (timed) {
                                    remainingNanos = taskAvailable.awaitNanos(remainingNanos);
                                } else {
                                    taskAvailable.await();
                                }
                            } catch (InterruptedException e) {
                                if (shutdownNow || (shutdown && isQueuesEmptyLocked())) {
                                    return;
                                }
                            } finally {
                                idleWorkers--;
                            }
                        }
                    } finally {
                        if (lock.isHeldByCurrentThread()) {
                            lock.unlock();
                        }
                    }
                } else {
                    lock.lock();
                    try {
                        RewindScheduler.mergeHbClock(pendingFirstTaskHb);
                        pendingFirstTaskHb = null;
                        activeCount++;
                        countedActive = true;
                        if (!shutdownNow) {
                            RewindExecutor.clearCurrentThreadInterruptWithoutHb();
                        }
                    } finally {
                        if (lock.isHeldByCurrentThread()) {
                            lock.unlock();
                        }
                    }
                }

                Throwable thrown = null;
                try {
                    RewindHooks.onWorkerTaskBegin();
                    try {
                        beforeExecute(Thread.currentThread(), task);
                        try {
                            task.run();
                        } catch (RewindAbortError err) {
                            thrown = err;
                            throw err;
                        } catch (Throwable t) {
                            thrown = t;
                            throw t;
                        } finally {
                            if (!(thrown instanceof RewindAbortError)) {
                                RewindExecutor.recordNonCooperativeFutureHbBeforeAfterExecute(task);
                                afterExecute(task, thrown);
                            }
                        }
                    } finally {
                        RewindHooks.onWorkerTaskEnd();
                    }
                } finally {
                    task = null;
                    lock.lock();
                    try {
                        completedTaskCount++;
                        if (!shutdownNow) {
                            RewindExecutor.clearCurrentThreadInterruptWithoutHb();
                        }
                    } finally {
                        if (lock.isHeldByCurrentThread()) {
                            lock.unlock();
                        }
                    }
                }
            }
        } catch (RewindAbortError err) {
            aborted = true;
            throw err;
        } catch (Throwable t) {
            uncaught = t;
            completedAbruptly = true;
        } finally {
            boolean callTerminated = false;
            lock.lock();
            try {
                if (countedActive) {
                    activeCount--;
                }
                exitHb.recordJoin();
                workers.remove(Thread.currentThread());
                Thread currWorker = Thread.currentThread();
                if (currWorker instanceof RewindThread) {
                    ((RewindThread) currWorker).markExiting();
                }
                if (!aborted && !shutdownNow && maximumPoolSize > 0
                        && ((!isQueuesEmptyLocked() && (workers.isEmpty()
                        || (completedAbruptly && workers.size() < maximumPoolSize)))
                        || (completedAbruptly && !shutdown && workers.size() < corePoolSize))) {
                    spawnWorkerLocked(null);
                }
                if (shutdown && workers.isEmpty() && isQueuesEmptyLocked()) {
                    terminatedCond.signalAll();
                    callTerminated = true;
                }
            } finally {
                if (lock.isHeldByCurrentThread()) {
                    lock.unlock();
                }
            }
            if (callTerminated) {
                terminated();
            }
            if (uncaught != null) {
                Thread current = Thread.currentThread();
                Thread.UncaughtExceptionHandler ueh = current.getUncaughtExceptionHandler();
                if (ueh != null) {
                    try {
                        ueh.uncaughtException(current, uncaught);
                    } catch (RewindAbortError err) {
                        throw err;
                    } catch (Throwable ignored) {
                    }
                }
            }
        }
    }

    private Runnable pollTaskLocked() {
        Runnable r = handoffQueue.pollFirst();
        if (r != null) return r;
        return workQueue.poll();
    }

    private boolean isQueuesEmptyLocked() {
        return handoffQueue.isEmpty() && workQueue.isEmpty();
    }

    @Override
    public void shutdown() {
        lock.lock();
        try {
            shutdown = true;
            taskAvailable.signalAll();
            if (workers.isEmpty() && isQueuesEmptyLocked()) {
                terminatedCond.signalAll();
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public List<Runnable> shutdownNow() {
        lock.lock();
        try {
            shutdown = true;
            shutdownNow = true;
            List<Runnable> remaining = new ArrayList<>(handoffQueue);
            handoffQueue.clear();
            workQueue.drainTo(remaining);
            for (Runnable r : remaining) taskHb.drop(r);
            taskAvailable.signalAll();
            for (Thread w : workers) {
                w.interrupt();
            }
            if (workers.isEmpty()) {
                terminatedCond.signalAll();
            }
            return remaining;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public boolean isShutdown() {
        lock.lock();
        try {
            return shutdown;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public boolean isTerminating() {
        lock.lock();
        try {
            return shutdown && !(workers.isEmpty() && isQueuesEmptyLocked());
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public boolean isTerminated() {
        lock.lock();
        try {
            return shutdown && workers.isEmpty() && isQueuesEmptyLocked();
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public boolean awaitTermination(long timeout, TimeUnit unit) throws InterruptedException {
        long nanos = unit.toNanos(timeout);
        lock.lock();
        try {
            while (!(shutdown && workers.isEmpty() && isQueuesEmptyLocked())) {
                if (nanos <= 0L) return false;
                nanos = terminatedCond.awaitNanos(nanos);
            }
            exitHb.mergeIntoCurrent();
            return true;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public BlockingQueue<Runnable> getQueue() {
        return workQueue;
    }

    @Override
    public boolean remove(Runnable task) {
        lock.lock();
        try {
            boolean removed = handoffQueue.remove(task) || workQueue.remove(task);
            if (removed) taskHb.drop(task);
            return removed;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public void purge() {
        // No-op: FutureTasks are cleaned up directly on execution
    }

    @Override
    public int getPoolSize() {
        lock.lock();
        try {
            return workers.size();
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public int getActiveCount() {
        lock.lock();
        try {
            return activeCount;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public int getLargestPoolSize() {
        lock.lock();
        try {
            return largestPoolSize;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public long getCompletedTaskCount() {
        lock.lock();
        try {
            return completedTaskCount;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public long getTaskCount() {
        lock.lock();
        try {
            return completedTaskCount + activeCount + handoffQueue.size() + workQueue.size();
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public int getCorePoolSize() {
        return corePoolSize;
    }

    @Override
    public void setCorePoolSize(int corePoolSize) {
        if (corePoolSize < 0) throw new IllegalArgumentException();
        lock.lock();
        try {
            this.corePoolSize = corePoolSize;
            if (!shutdown) {
                int queued = handoffQueue.size() + workQueue.size();
                if (corePoolSize > workers.size() && queued > 0) {
                    int target = Math.min(corePoolSize, workers.size() + queued);
                    while (workers.size() < target) {
                        spawnWorkerLocked(null);
                    }
                }
            }
            taskAvailable.signalAll();
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public void allowCoreThreadTimeOut(boolean value) {
        if (value && keepAliveTimeNs <= 0L) {
            throw new IllegalArgumentException("Core threads must have nonzero keep alive times");
        }
        if (value != allowCoreTimeOut) {
            allowCoreTimeOut = value;
            if (value) {
                lock.lock();
                try {
                    taskAvailable.signalAll();
                } finally {
                    if (lock.isHeldByCurrentThread()) {
                        lock.unlock();
                    }
                }
            }
        }
    }

    @Override
    public boolean allowsCoreThreadTimeOut() {
        return allowCoreTimeOut;
    }

    @Override
    public void setKeepAliveTime(long time, TimeUnit unit) {
        if (time < 0L) throw new IllegalArgumentException();
        if (time == 0L && allowsCoreThreadTimeOut()) {
            throw new IllegalArgumentException("Core threads must have nonzero keep alive times");
        }
        long keepAliveTime = unit.toNanos(time);
        long delta = keepAliveTime - this.keepAliveTimeNs;
        this.keepAliveTimeNs = keepAliveTime;
        if (delta < 0L) {
            lock.lock();
            try {
                taskAvailable.signalAll();
            } finally {
                if (lock.isHeldByCurrentThread()) {
                    lock.unlock();
                }
            }
        }
    }

    @Override
    public long getKeepAliveTime(TimeUnit unit) {
        return unit.convert(keepAliveTimeNs, TimeUnit.NANOSECONDS);
    }

    @Override
    public int getMaximumPoolSize() {
        return maximumPoolSize;
    }

    @Override
    public void setMaximumPoolSize(int maximumPoolSize) {
        if (maximumPoolSize <= 0 || maximumPoolSize < corePoolSize) throw new IllegalArgumentException();
        this.maximumPoolSize = maximumPoolSize;
    }

    @Override
    public ThreadFactory getThreadFactory() {
        return threadFactory;
    }

    @Override
    public void setThreadFactory(ThreadFactory threadFactory) {
        if (threadFactory == null) throw new NullPointerException();
        this.threadFactory = threadFactory;
    }

    @Override
    public RejectedExecutionHandler getRejectedExecutionHandler() {
        return rejectedHandler;
    }

    @Override
    public void setRejectedExecutionHandler(RejectedExecutionHandler handler) {
        if (handler == null) throw new NullPointerException();
        this.rejectedHandler = handler;
    }

    @Override
    public boolean prestartCoreThread() {
        lock.lock();
        try {
            if (workers.size() < corePoolSize && !shutdown) {
                spawnWorkerLocked(null);
                return true;
            }
            return false;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public int prestartAllCoreThreads() {
        int n = 0;
        while (prestartCoreThread()) {
            n++;
        }
        return n;
    }
}
