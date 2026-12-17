package dev.rewind.rt;

import java.lang.ref.WeakReference;
import java.util.AbstractQueue;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Collection;
import java.util.ConcurrentModificationException;
import java.util.Deque;
import java.util.IdentityHashMap;
import java.util.Iterator;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.Spliterator;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.Callable;
import java.util.concurrent.DelayQueue;
import java.util.concurrent.Delayed;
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
import java.util.function.Consumer;
import java.util.function.Predicate;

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
    private final BlockingQueue<Runnable> queueView = new WorkQueueView();
    private final Deque<Runnable> handoffQueue = new ArrayDeque<>();
    private final List<Thread> workers = new ArrayList<>();
    private final Runnable delayHeadChangeListener = this::onDelayQueueHeadChanged;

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
    private boolean tidying = false;
    private volatile boolean terminated = false;
    private int activeCount = 0;
    private int idleWorkers = 0;
    private int retiringWorkers = 0;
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
        if (workQueue instanceof RewindDelayQueue<?>) {
            ((RewindDelayQueue<?>) workQueue).addHeadChangeListener(delayHeadChangeListener);
        }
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
        boolean callTerminated = false;
        Throwable primary = null;
        lock.lock();
        try {
            reconcileTaskHbIfExcessLocked();
            int activePool = workers.size() - retiringWorkers;
            if (shutdown) {
                rejected = true;
            } else if (activePool < corePoolSize && spawnWorkerLocked(command)) {
                // Worker spawned with command as firstTask.
            } else if (workQueue instanceof SynchronousQueue) {
                // Only hand off when at least one idle waiter has not already been claimed by handoffQueue (Z-JVM-02).
                if (idleWorkers > handoffQueue.size()) {
                    handoffQueue.addLast(command);
                    taskHb.put(command);
                    taskAvailable.signal();
                } else if (activePool < maximumPoolSize && spawnWorkerLocked(command)) {
                    // Worker spawned with command as firstTask.
                } else {
                    rejected = true;
                }
            } else if (workQueue.offer(command)) {
                if (!workQueueSuppliesPerNodeHb()) {
                    taskHb.put(command);
                }
                if (activePool == 0 && maximumPoolSize > 0) {
                    if (!spawnWorkerLocked(null)) {
                        signalTaskAvailableLocked();
                    }
                } else {
                    signalTaskAvailableLocked();
                }
            } else if (activePool < maximumPoolSize && spawnWorkerLocked(command)) {
                // Worker spawned with command as firstTask.
            } else {
                rejected = true;
            }
        } catch (Throwable t) {
            primary = t;
            throw t;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                callTerminated = checkTerminatedLocked();
                unlockIfHeld();
            }
            invokeTerminatedAfterUnlock(callTerminated, primary);
        }
        if (rejected) {
            rejectedHandler.rejectedExecution(command, this);
        }
    }

    private void signalTaskAvailableLocked() {
        if (workQueue instanceof DelayQueue<?>) {
            taskAvailable.signalAll();
        } else {
            taskAvailable.signal();
        }
    }

    private void onDelayQueueHeadChanged() {
        if (lock.isHeldByCurrentThread()) {
            taskAvailable.signalAll();
            return;
        }
        lock.lock();
        try {
            taskAvailable.signalAll();
        } finally {
            unlockIfHeld();
        }
    }

    private long peekWorkQueueDelayNanosLocked() {
        if (workQueue instanceof RewindDelayQueue<?>) {
            return ((RewindDelayQueue<?>) workQueue).peekDelayNanos();
        }
        if (workQueue instanceof DelayQueue<?>) {
            Runnable head = workQueue.peek();
            if (head == null) {
                return Long.MIN_VALUE;
            }
            if (head instanceof Delayed) {
                RewindScheduler.HbOverlayToken overlay = taskHb.pushOverlay(head);
                try {
                    return Math.max(0L, ((Delayed) head).getDelay(TimeUnit.NANOSECONDS));
                } finally {
                    RewindScheduler.popHbOverlay(overlay);
                }
            }
            return 0L;
        }
        return Long.MIN_VALUE;
    }

    private Object peekRawDelayHeadLocked() {
        if (workQueue instanceof DelayQueue<?> && !(workQueue instanceof RewindDelayQueue<?>)) {
            return workQueue.peek();
        }
        return null;
    }

    private void signalTaskAvailableAfterRemovalLocked(boolean removed, Object oldRawDelayHead) {
        if (!removed) {
            return;
        }
        if (shutdown && isQueuesEmptyLocked()) {
            taskAvailable.signalAll();
            return;
        }
        if (workQueue instanceof DelayQueue<?> && !(workQueue instanceof RewindDelayQueue<?>)
                && workQueue.peek() != oldRawDelayHead) {
            taskAvailable.signalAll();
        }
    }

    private void invokeTerminatedAfterUnlock(boolean callTerminated, Throwable primary) {
        if (!callTerminated) {
            return;
        }
        if (primary == null) {
            finishTermination();
            return;
        }
        try {
            finishTermination();
        } catch (Throwable suppressed) {
            primary.addSuppressed(suppressed);
        }
    }

    private void finishTermination() {
        try {
            terminated();
        } finally {
            try {
                lock.lock();
                try {
                    exitHb.recordJoin();
                    tidying = false;
                    terminated = true;
                    terminatedCond.signalAll();
                } finally {
                    unlockIfHeld();
                }
            } catch (RewindAbortError abortErr) {
                tidying = false;
                terminated = true;
                throw abortErr;
            }
        }
    }

    private boolean spawnWorkerLocked(Runnable firstTask) {
        final Runnable initial = firstTask;
        final RewindScheduler.ScopedHb[] initialHbHolder =
                firstTask != null ? new RewindScheduler.ScopedHb[1] : null;
        Runnable loop = () -> workerLoop(initial, initialHbHolder != null ? initialHbHolder[0] : null);
        ThreadFactory factory = getThreadFactory();
        Thread t;
        if (factory != null) {
            t = factory.newThread(loop);
            if (t == null) {
                return false;
            }
            if (!(t instanceof RewindThread)) {
                RewindThread rt = new RewindThread(loop, t.getName());
                rt.setDaemon(t.isDaemon());
                if (t.getUncaughtExceptionHandler() != null) {
                    rt.setUncaughtExceptionHandler(t.getUncaughtExceptionHandler());
                }
                rt.setContextClassLoader(t.getContextClassLoader());
                rt.setPriority(t.getPriority());
                t = rt;
            }
        } else {
            t = new RewindThread(loop, "rewind-tpe-" + (workers.size() + 1));
        }
        if (initialHbHolder != null) {
            initialHbHolder[0] = RewindScheduler.snapshotScopedHb();
        }
        int addedIdx = workers.size();
        workers.add(t);
        boolean started = false;
        try {
            t.start();
            started = true;
            if (workers.size() > largestPoolSize) {
                largestPoolSize = workers.size();
            }
        } finally {
            if (!started) {
                if (addedIdx < workers.size() && workers.get(addedIdx) == t) {
                    workers.remove(addedIdx);
                } else {
                    RewindExecutor.removeWorkerByIdentity(workers, t);
                }
            }
        }
        return true;
    }

    private void workerLoop(Runnable firstTask, RewindScheduler.ScopedHb firstTaskHb) {
        Runnable task = firstTask;
        RewindScheduler.ScopedHb pendingFirstTaskHb = firstTaskHb;
        boolean countedActive = false;
        boolean countedRetiring = false;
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
                                countedRetiring = true;
                                retiringWorkers++;
                                return;
                            }
                            RewindExecutor.clearCurrentThreadInterruptWithoutHb();
                            task = pollTaskLocked();
                            if (task != null) {
                                activeCount++;
                                countedActive = true;
                                break;
                            }
                            if (shutdown && isQueuesEmptyLocked()) {
                                countedRetiring = true;
                                retiringWorkers++;
                                return;
                            }
                            long ka = keepAliveTimeNs;
                            int activePool = workers.size() - retiringWorkers;
                            boolean overMax = activePool > maximumPoolSize;
                            boolean canTimeout = (allowCoreTimeOut || activePool > corePoolSize)
                                    && (activePool > 1 || isQueuesEmptyLocked());
                            if (overMax || (canTimeout && (ka <= 0L || (timedWait && remainingNanos <= 0L)))) {
                                countedRetiring = true;
                                retiringWorkers++;
                                return;
                            }
                            boolean timedKeepAlive = canTimeout && ka > 0L;
                            if (timedKeepAlive) {
                                remainingNanos = !timedWait ? ka : Math.min(remainingNanos, ka);
                                timedWait = true;
                            } else {
                                timedWait = false;
                                remainingNanos = -1L;
                            }
                            long headDelayNanos = peekWorkQueueDelayNanosLocked();
                            boolean hasHeadDelay = headDelayNanos >= 0L;
                            long waitNanos;
                            if (timedKeepAlive && hasHeadDelay) {
                                waitNanos = Math.min(remainingNanos, headDelayNanos);
                            } else if (timedKeepAlive) {
                                waitNanos = remainingNanos;
                            } else if (hasHeadDelay) {
                                waitNanos = headDelayNanos;
                            } else {
                                waitNanos = -1L;
                            }
                            idleWorkers++;
                            try {
                                if (waitNanos >= 0L) {
                                    long rem = taskAvailable.awaitNanos(waitNanos);
                                    if (timedKeepAlive) {
                                        long elapsed = rem <= 0L
                                                ? RewindScheduler.satAdd(waitNanos, -rem)
                                                : Math.max(0L, waitNanos - rem);
                                        remainingNanos = Math.max(0L, remainingNanos - elapsed);
                                    }
                                } else {
                                    taskAvailable.await();
                                }
                            } catch (InterruptedException e) {
                                if (shutdownNow || (shutdown && isQueuesEmptyLocked())) {
                                    countedRetiring = true;
                                    retiringWorkers++;
                                    return;
                                }
                            } finally {
                                idleWorkers--;
                            }
                        }
                    } finally {
                        unlockIfHeld();
                    }
                } else {
                    lock.lock();
                    try {
                        RewindScheduler.mergeScopedHb(pendingFirstTaskHb);
                        pendingFirstTaskHb = null;
                        activeCount++;
                        countedActive = true;
                        if (!shutdownNow) {
                            RewindExecutor.clearCurrentThreadInterruptWithoutHb();
                        }
                    } finally {
                        unlockIfHeld();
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
                        unlockIfHeld();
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
            Throwable pendingSpawnFailure = null;
            lock.lock();
            try {
                if (countedActive) {
                    activeCount--;
                }
                if (countedRetiring) {
                    retiringWorkers--;
                }
                exitHb.recordJoin();
                Thread currWorker = Thread.currentThread();
                RewindExecutor.removeWorkerByIdentity(workers, currWorker);
                if (currWorker instanceof RewindThread) {
                    ((RewindThread) currWorker).markExiting();
                }
                int liveAfterRemove = workers.size() - retiringWorkers;
                if (!aborted && !shutdownNow && maximumPoolSize > 0
                        && ((!isQueuesEmptyLocked() && (workers.isEmpty()
                        || (completedAbruptly && liveAfterRemove < maximumPoolSize)))
                        || (completedAbruptly && !shutdown && liveAfterRemove < corePoolSize))) {
                    try {
                        spawnWorkerLocked(null);
                    } catch (Throwable t) {
                        pendingSpawnFailure = t;
                    }
                }
                callTerminated = checkTerminatedLocked();
            } finally {
                unlockIfHeld();
            }
            try {
                invokeTerminatedAfterUnlock(callTerminated, pendingSpawnFailure);
            } catch (Throwable t) {
                pendingSpawnFailure = t;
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
            if (pendingSpawnFailure != null) {
                if (pendingSpawnFailure instanceof RuntimeException) {
                    throw (RuntimeException) pendingSpawnFailure;
                }
                if (pendingSpawnFailure instanceof Error) {
                    throw (Error) pendingSpawnFailure;
                }
                throw new RuntimeException(pendingSpawnFailure);
            }
        }
    }

    private void unlockIfHeld() {
        if (lock.isHeldByCurrentThread()) {
            lock.unlock();
        }
    }

    private boolean workQueueSuppliesPerNodeHb() {
        return workQueue instanceof ElementHb.PerNodeClockQueue;
    }

    private void reconcileTaskHbIfExcessLocked() {
        int trackedCapacity = handoffQueue.size() + (workQueueSuppliesPerNodeHb() ? 0 : workQueue.size());
        if (taskHb.size() > trackedCapacity) {
            reconcileTaskHbLocked();
        }
    }

    private void reconcileTaskHbLocked() {
        if (workQueueSuppliesPerNodeHb()) {
            if (handoffQueue.isEmpty()) {
                taskHb.clear();
            } else {
                taskHb.retainPresent(handoffQueue);
            }
        } else {
            taskHb.retainPresent(handoffQueue, workQueue);
        }
    }

    private static int countIdentity(Iterable<?> items, Object target) {
        if (target == null) {
            return 0;
        }
        int c = 0;
        if (items instanceof ElementHb.BookkeepingQueue) {
            for (Object item : ((ElementHb.BookkeepingQueue) items).snapshotItemsWithoutHb()) {
                if (item == target) {
                    c++;
                }
            }
            return c;
        }
        for (Object item : items) {
            if (item == target) {
                c++;
            }
        }
        return c;
    }

    private boolean checkTerminatedLocked() {
        if (shutdown && !tidying && !terminated && workers.isEmpty() && isQueuesEmptyLocked()) {
            tidying = true;
            return true;
        }
        return false;
    }

    private Runnable pollTaskLocked() {
        reconcileTaskHbIfExcessLocked();
        Runnable r = handoffQueue.pollFirst();
        if (r != null) {
            taskHb.take(r);
            return r;
        }
        r = workQueue.poll();
        if (r != null && !workQueueSuppliesPerNodeHb()) {
            taskHb.take(r);
        }
        return r;
    }

    private boolean isQueuesEmptyLocked() {
        return handoffQueue.isEmpty() && workQueue.isEmpty();
    }

    @Override
    public void shutdown() {
        boolean callTerminated;
        lock.lock();
        try {
            shutdown = true;
            taskAvailable.signalAll();
            callTerminated = checkTerminatedLocked();
        } finally {
            unlockIfHeld();
        }
        invokeTerminatedAfterUnlock(callTerminated, null);
    }

    @Override
    public List<Runnable> shutdownNow() {
        boolean callTerminated;
        List<Runnable> remaining;
        lock.lock();
        try {
            shutdown = true;
            shutdownNow = true;
            remaining = new ArrayList<>(handoffQueue);
            handoffQueue.clear();
            workQueue.drainTo(remaining);
            if (!workQueue.isEmpty()) {
                Object[] residual = workQueue instanceof ElementHb.BookkeepingQueue
                        ? ((ElementHb.BookkeepingQueue) workQueue).snapshotItemsWithoutHb()
                        : workQueue.toArray();
                for (Object item : residual) {
                    if (workQueue.remove(item) && item instanceof Runnable) {
                        remaining.add((Runnable) item);
                    }
                }
            }
            if (isQueuesEmptyLocked()) {
                taskHb.clear();
            } else {
                reconcileTaskHbLocked();
            }
            taskAvailable.signalAll();
            for (Thread w : workers) {
                w.interrupt();
            }
            callTerminated = checkTerminatedLocked();
        } finally {
            unlockIfHeld();
        }
        invokeTerminatedAfterUnlock(callTerminated, null);
        return remaining;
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
            return shutdown && !terminated;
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
            return terminated;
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
            while (!terminated) {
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
        return queueView;
    }

    @Override
    public boolean remove(Runnable task) {
        if (task == null) {
            return false;
        }
        boolean removed;
        boolean callTerminated = false;
        lock.lock();
        try {
            Object oldRawDelayHead = peekRawDelayHeadLocked();
            Object victim = ElementHb.firstEqual(task, handoffQueue);
            removed = victim != null && handoffQueue.remove(victim);
            if (removed) {
                taskHb.drop(victim);
                reconcileTaskHbIfExcessLocked();
            } else if (workQueueSuppliesPerNodeHb()) {
                removed = workQueue.remove(task);
            } else {
                victim = ElementHb.firstEqual(task, workQueue);
                removed = workQueue.remove(task);
                if (removed) {
                    taskHb.drop(victim != null ? victim : task);
                    reconcileTaskHbIfExcessLocked();
                }
            }
            if (removed) {
                signalTaskAvailableAfterRemovalLocked(true, oldRawDelayHead);
                callTerminated = checkTerminatedLocked();
            }
        } finally {
            unlockIfHeld();
        }
        invokeTerminatedAfterUnlock(callTerminated, null);
        return removed;
    }

    @Override
    public void purge() {
        boolean callTerminated = false;
        lock.lock();
        try {
            Object oldRawDelayHead = peekRawDelayHeadLocked();
            boolean removedAny = false;
            Iterator<Runnable> hit = handoffQueue.iterator();
            while (hit.hasNext()) {
                Runnable r = hit.next();
                if (r instanceof Future<?> && ((Future<?>) r).isCancelled()) {
                    hit.remove();
                    taskHb.drop(r);
                    removedAny = true;
                }
            }
            int beforeSize = workQueue.size();
            if (workQueue instanceof ElementHb.PurgeableQueue) {
                ((ElementHb.PurgeableQueue) workQueue).purgeCancelledFutures();
                reconcileTaskHbLocked();
                if (workQueue.size() < beforeSize) {
                    removedAny = true;
                }
            } else {
                try {
                    Map<Object, Integer> keptCounts = null;
                    Iterator<Runnable> it = workQueue.iterator();
                    while (it.hasNext()) {
                        Runnable r = it.next();
                        if (r instanceof Future<?> && ((Future<?>) r).isCancelled()) {
                            int before = countIdentity(workQueue, r);
                            it.remove();
                            removedAny = true;
                            int after = countIdentity(workQueue, r);
                            if (after < before) {
                                if (taskHb.count(r) <= 1) {
                                    taskHb.drop(r);
                                } else {
                                    int idx = (keptCounts != null && keptCounts.containsKey(r)) ? keptCounts.get(r) : 0;
                                    taskHb.dropAt(r, idx);
                                }
                            }
                        } else if (taskHb.count(r) > 1) {
                            if (keptCounts == null) {
                                keptCounts = new IdentityHashMap<>();
                            }
                            Integer prev = keptCounts.get(r);
                            keptCounts.put(r, prev != null ? prev + 1 : 1);
                        }
                    }
                } catch (ConcurrentModificationException fallThrough) {
                    for (Object obj : workQueue.toArray()) {
                        if (obj instanceof Future<?> && ((Future<?>) obj).isCancelled()) {
                            if (workQueue.remove(obj)) {
                                taskHb.drop(obj);
                                removedAny = true;
                            }
                        }
                    }
                }
                reconcileTaskHbIfExcessLocked();
            }
            signalTaskAvailableAfterRemovalLocked(removedAny, oldRawDelayHead);
            callTerminated = checkTerminatedLocked();
        } finally {
            unlockIfHeld();
        }
        invokeTerminatedAfterUnlock(callTerminated, null);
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
        boolean callTerminated = false;
        Throwable primary = null;
        lock.lock();
        try {
            if (corePoolSize > this.maximumPoolSize) {
                throw new IllegalArgumentException();
            }
            this.corePoolSize = corePoolSize;
            if (!shutdown) {
                int queued = handoffQueue.size() + workQueue.size();
                int activePool = workers.size() - retiringWorkers;
                if (corePoolSize > activePool && queued > 0) {
                    int target = Math.min(corePoolSize, activePool + queued);
                    while (workers.size() - retiringWorkers < target) {
                        if (!spawnWorkerLocked(null)) {
                            break;
                        }
                    }
                }
            }
            taskAvailable.signalAll();
        } catch (Throwable t) {
            primary = t;
            throw t;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                callTerminated = checkTerminatedLocked();
                unlockIfHeld();
            }
            invokeTerminatedAfterUnlock(callTerminated, primary);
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
        if (maximumPoolSize <= 0) throw new IllegalArgumentException();
        lock.lock();
        try {
            if (maximumPoolSize < this.corePoolSize) {
                throw new IllegalArgumentException();
            }
            this.maximumPoolSize = maximumPoolSize;
            if (workers.size() - retiringWorkers > maximumPoolSize) {
                taskAvailable.signalAll();
            }
        } finally {
            unlockIfHeld();
        }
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
        boolean callTerminated = false;
        Throwable primary = null;
        lock.lock();
        try {
            if (workers.size() - retiringWorkers < corePoolSize && !shutdown) {
                return spawnWorkerLocked(null);
            }
            return false;
        } catch (Throwable t) {
            primary = t;
            throw t;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                callTerminated = checkTerminatedLocked();
                unlockIfHeld();
            }
            invokeTerminatedAfterUnlock(callTerminated, primary);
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

    private final class WorkQueueView extends AbstractQueue<Runnable> implements BlockingQueue<Runnable> {
        @Override
        public int size() {
            return workQueue.size();
        }

        @Override
        public boolean isEmpty() {
            return workQueue.isEmpty();
        }

        @Override
        public int remainingCapacity() {
            return workQueue.remainingCapacity();
        }

        @Override
        public boolean contains(Object o) {
            return workQueue.contains(o);
        }

        @Override
        public boolean containsAll(Collection<?> c) {
            return workQueue.containsAll(c);
        }

        @Override
        public Runnable peek() {
            return workQueue.peek();
        }

        @Override
        public Object[] toArray() {
            return workQueue.toArray();
        }

        @Override
        public <T> T[] toArray(T[] a) {
            return workQueue.toArray(a);
        }

        @Override
        public String toString() {
            return workQueue.toString();
        }

        @Override
        public Spliterator<Runnable> spliterator() {
            return workQueue.spliterator();
        }

        @Override
        public void forEach(Consumer<? super Runnable> action) {
            workQueue.forEach(action);
        }

        @Override
        public boolean addAll(Collection<? extends Runnable> c) {
            Objects.requireNonNull(c);
            if (c == this || c == workQueue) {
                throw new IllegalArgumentException();
            }
            boolean modified = false;
            for (Runnable e : c) {
                if (add(e)) {
                    modified = true;
                }
            }
            return modified;
        }

        @Override
        public boolean offer(Runnable e) {
            Objects.requireNonNull(e);
            lock.lock();
            try {
                boolean added = workQueue.offer(e);
                if (added) {
                    if (!workQueueSuppliesPerNodeHb()) {
                        taskHb.put(e);
                    }
                    signalTaskAvailableLocked();
                }
                return added;
            } finally {
                unlockIfHeld();
            }
        }

        @Override
        public void put(Runnable e) throws InterruptedException {
            Objects.requireNonNull(e);
            if (RewindHooks.threadInterrupted()) {
                throw new InterruptedException();
            }
            lock.lockInterruptibly();
            try {
                if (workQueue.offer(e)) {
                    if (!workQueueSuppliesPerNodeHb()) {
                        taskHb.put(e);
                    }
                    signalTaskAvailableLocked();
                    return;
                }
            } finally {
                unlockIfHeld();
            }
            long epoch = 0L;
            long[] snap = null;
            if (!workQueueSuppliesPerNodeHb()) {
                epoch = RewindScheduler.currentSessionEpoch();
                snap = epoch != 0L ? RewindScheduler.snapshotAndBumpHbClock() : null;
            }
            workQueue.put(e);
            lock.lock();
            try {
                if (!workQueueSuppliesPerNodeHb()
                        && taskHb.count(e) < countIdentity(handoffQueue, e) + countIdentity(workQueue, e)) {
                    taskHb.putWithClock(e, epoch, snap);
                }
                signalTaskAvailableLocked();
            } finally {
                unlockIfHeld();
            }
        }

        @Override
        public boolean offer(Runnable e, long timeout, TimeUnit unit) throws InterruptedException {
            Objects.requireNonNull(e);
            long nanos = unit.toNanos(timeout);
            if (RewindHooks.threadInterrupted()) {
                throw new InterruptedException();
            }
            lock.lockInterruptibly();
            try {
                if (workQueue.offer(e)) {
                    if (!workQueueSuppliesPerNodeHb()) {
                        taskHb.put(e);
                    }
                    signalTaskAvailableLocked();
                    return true;
                }
            } finally {
                unlockIfHeld();
            }
            if (nanos <= 0L) {
                return false;
            }
            long epoch = 0L;
            long[] snap = null;
            if (!workQueueSuppliesPerNodeHb()) {
                epoch = RewindScheduler.currentSessionEpoch();
                snap = epoch != 0L ? RewindScheduler.snapshotAndBumpHbClock() : null;
            }
            boolean added = workQueue.offer(e, nanos, TimeUnit.NANOSECONDS);
            if (added) {
                lock.lock();
                try {
                    if (!workQueueSuppliesPerNodeHb()
                            && taskHb.count(e) < countIdentity(handoffQueue, e) + countIdentity(workQueue, e)) {
                        taskHb.putWithClock(e, epoch, snap);
                    }
                    signalTaskAvailableLocked();
                } finally {
                    unlockIfHeld();
                }
            }
            return added;
        }

        @Override
        public Runnable poll() {
            Runnable r;
            boolean callTerminated = false;
            lock.lock();
            try {
                r = workQueue.poll();
                if (r != null) {
                    if (!workQueueSuppliesPerNodeHb()) {
                        taskHb.take(r);
                        reconcileTaskHbIfExcessLocked();
                    }
                    if ((shutdown && isQueuesEmptyLocked()) || workQueue instanceof DelayQueue<?>) {
                        taskAvailable.signalAll();
                    }
                    callTerminated = checkTerminatedLocked();
                }
            } finally {
                unlockIfHeld();
            }
            invokeTerminatedAfterUnlock(callTerminated, null);
            return r;
        }

        @Override
        public Runnable take() throws InterruptedException {
            if (RewindHooks.threadInterrupted()) {
                throw new InterruptedException();
            }
            boolean callTerminated = false;
            lock.lockInterruptibly();
            try {
                Runnable r = workQueue.poll();
                if (r != null) {
                    if (!workQueueSuppliesPerNodeHb()) {
                        taskHb.take(r);
                        reconcileTaskHbIfExcessLocked();
                    }
                    if ((shutdown && isQueuesEmptyLocked()) || workQueue instanceof DelayQueue<?>) {
                        taskAvailable.signalAll();
                    }
                    callTerminated = checkTerminatedLocked();
                    return r;
                }
            } finally {
                unlockIfHeld();
                invokeTerminatedAfterUnlock(callTerminated, null);
            }
            Runnable r = workQueue.take();
            callTerminated = false;
            lock.lock();
            try {
                if (r != null && !workQueueSuppliesPerNodeHb()) {
                    if (taskHb.count(r) > countIdentity(handoffQueue, r) + countIdentity(workQueue, r)) {
                        taskHb.take(r);
                    }
                    reconcileTaskHbIfExcessLocked();
                }
                if (r != null && ((shutdown && isQueuesEmptyLocked()) || workQueue instanceof DelayQueue<?>)) {
                    taskAvailable.signalAll();
                }
                callTerminated = checkTerminatedLocked();
            } finally {
                unlockIfHeld();
            }
            invokeTerminatedAfterUnlock(callTerminated, null);
            return r;
        }

        @Override
        public Runnable poll(long timeout, TimeUnit unit) throws InterruptedException {
            long nanos = unit.toNanos(timeout);
            if (RewindHooks.threadInterrupted()) {
                throw new InterruptedException();
            }
            boolean callTerminated = false;
            lock.lockInterruptibly();
            try {
                Runnable r = workQueue.poll();
                if (r != null) {
                    if (!workQueueSuppliesPerNodeHb()) {
                        taskHb.take(r);
                        reconcileTaskHbIfExcessLocked();
                    }
                    if ((shutdown && isQueuesEmptyLocked()) || workQueue instanceof DelayQueue<?>) {
                        taskAvailable.signalAll();
                    }
                    callTerminated = checkTerminatedLocked();
                    return r;
                }
            } finally {
                unlockIfHeld();
                invokeTerminatedAfterUnlock(callTerminated, null);
            }
            if (nanos <= 0L) {
                return null;
            }
            Runnable r = workQueue.poll(nanos, TimeUnit.NANOSECONDS);
            if (r != null) {
                callTerminated = false;
                lock.lock();
                try {
                    if (!workQueueSuppliesPerNodeHb()) {
                        if (taskHb.count(r) > countIdentity(handoffQueue, r) + countIdentity(workQueue, r)) {
                            taskHb.take(r);
                        }
                        reconcileTaskHbIfExcessLocked();
                    }
                    if ((shutdown && isQueuesEmptyLocked()) || workQueue instanceof DelayQueue<?>) {
                        taskAvailable.signalAll();
                    }
                    callTerminated = checkTerminatedLocked();
                } finally {
                    unlockIfHeld();
                }
                invokeTerminatedAfterUnlock(callTerminated, null);
            }
            return r;
        }

        @Override
        public boolean remove(Object o) {
            if (o == null) {
                return false;
            }
            boolean removed;
            boolean callTerminated = false;
            lock.lock();
            try {
                Object oldRawDelayHead = peekRawDelayHeadLocked();
                if (workQueueSuppliesPerNodeHb()) {
                    removed = workQueue.remove(o);
                } else {
                    Object victim = ElementHb.firstEqual(o, workQueue);
                    removed = workQueue.remove(o);
                    if (removed) {
                        taskHb.drop(victim != null ? victim : o);
                        reconcileTaskHbIfExcessLocked();
                    }
                }
                if (removed) {
                    signalTaskAvailableAfterRemovalLocked(true, oldRawDelayHead);
                    callTerminated = checkTerminatedLocked();
                }
            } finally {
                unlockIfHeld();
            }
            invokeTerminatedAfterUnlock(callTerminated, null);
            return removed;
        }

        @Override
        public void clear() {
            boolean callTerminated = false;
            lock.lock();
            try {
                boolean wasNonEmpty = !workQueue.isEmpty();
                workQueue.clear();
                if (!workQueueSuppliesPerNodeHb()) {
                    if (handoffQueue.isEmpty()) {
                        taskHb.clear();
                    } else {
                        taskHb.retainPresent(handoffQueue);
                    }
                }
                if ((shutdown && isQueuesEmptyLocked())
                        || (wasNonEmpty && workQueue instanceof DelayQueue<?>
                        && !(workQueue instanceof RewindDelayQueue<?>))) {
                    taskAvailable.signalAll();
                }
                callTerminated = checkTerminatedLocked();
            } finally {
                unlockIfHeld();
            }
            invokeTerminatedAfterUnlock(callTerminated, null);
        }

        @Override
        public int drainTo(Collection<? super Runnable> c) {
            return drainTo(c, Integer.MAX_VALUE);
        }

        @Override
        public int drainTo(Collection<? super Runnable> c, int maxElements) {
            Objects.requireNonNull(c);
            if (c == this || c == workQueue) {
                throw new IllegalArgumentException();
            }
            if (maxElements <= 0) {
                return 0;
            }
            List<Runnable> drained = new ArrayList<>();
            boolean callTerminated = false;
            lock.lock();
            try {
                workQueue.drainTo(drained, maxElements);
                if (!workQueueSuppliesPerNodeHb()) {
                    for (Runnable r : drained) {
                        taskHb.take(r);
                    }
                    reconcileTaskHbIfExcessLocked();
                }
                if (!drained.isEmpty() && ((shutdown && isQueuesEmptyLocked())
                        || (workQueue instanceof DelayQueue<?> && !(workQueue instanceof RewindDelayQueue<?>)))) {
                    taskAvailable.signalAll();
                }
                callTerminated = checkTerminatedLocked();
            } finally {
                unlockIfHeld();
            }
            invokeTerminatedAfterUnlock(callTerminated, null);
            c.addAll(drained);
            return drained.size();
        }

        @Override
        public boolean removeIf(Predicate<? super Runnable> filter) {
            Objects.requireNonNull(filter);
            boolean removed;
            boolean callTerminated = false;
            lock.lock();
            try {
                Object oldRawDelayHead = peekRawDelayHeadLocked();
                if (workQueueSuppliesPerNodeHb()) {
                    removed = workQueue.removeIf(filter);
                } else {
                    final Map<Object, Integer> seenCounts = new IdentityHashMap<>();
                    final List<Runnable> matchedItems = new ArrayList<>();
                    final List<Integer> matchedIndices = new ArrayList<>();
                    removed = workQueue.removeIf(r -> {
                        Integer prev = seenCounts.get(r);
                        int seenIdx = prev != null ? prev : 0;
                        boolean match = filter.test(r);
                        if (match) {
                            matchedItems.add(r);
                            matchedIndices.add(seenIdx);
                        } else {
                            seenCounts.put(r, seenIdx + 1);
                        }
                        return match;
                    });
                    if (removed) {
                        for (int i = 0; i < matchedItems.size(); i++) {
                            Runnable r = matchedItems.get(i);
                            int idx = matchedIndices.get(i);
                            if (taskHb.count(r) <= 1) {
                                taskHb.drop(r);
                            } else {
                                taskHb.dropAt(r, idx);
                            }
                        }
                        reconcileTaskHbIfExcessLocked();
                    }
                }
                if (removed) {
                    signalTaskAvailableAfterRemovalLocked(true, oldRawDelayHead);
                    callTerminated = checkTerminatedLocked();
                }
            } finally {
                unlockIfHeld();
            }
            invokeTerminatedAfterUnlock(callTerminated, null);
            return removed;
        }

        @Override
        public boolean removeAll(Collection<?> c) {
            Objects.requireNonNull(c);
            boolean modified;
            boolean callTerminated = false;
            lock.lock();
            try {
                Object oldRawDelayHead = peekRawDelayHeadLocked();
                modified = workQueue.removeAll(c);
                if (modified) {
                    if (!workQueueSuppliesPerNodeHb()) {
                        reconcileTaskHbLocked();
                    }
                    signalTaskAvailableAfterRemovalLocked(true, oldRawDelayHead);
                    callTerminated = checkTerminatedLocked();
                }
            } finally {
                unlockIfHeld();
            }
            invokeTerminatedAfterUnlock(callTerminated, null);
            return modified;
        }

        @Override
        public boolean retainAll(Collection<?> c) {
            Objects.requireNonNull(c);
            boolean modified;
            boolean callTerminated = false;
            lock.lock();
            try {
                Object oldRawDelayHead = peekRawDelayHeadLocked();
                modified = workQueue.retainAll(c);
                if (modified) {
                    if (!workQueueSuppliesPerNodeHb()) {
                        reconcileTaskHbLocked();
                    }
                    signalTaskAvailableAfterRemovalLocked(true, oldRawDelayHead);
                    callTerminated = checkTerminatedLocked();
                }
            } finally {
                unlockIfHeld();
            }
            invokeTerminatedAfterUnlock(callTerminated, null);
            return modified;
        }

        @Override
        public Iterator<Runnable> iterator() {
            final Iterator<Runnable> it = workQueue.iterator();
            final boolean perNodeHb = workQueueSuppliesPerNodeHb();
            return new Iterator<Runnable>() {
                private final Map<Object, Integer> seenCounts = perNodeHb ? null : new IdentityHashMap<>();
                private Runnable last;
                private int lastOccurrenceIdx = -1;
                private boolean canRemove;

                @Override
                public boolean hasNext() {
                    return it.hasNext();
                }

                @Override
                public Runnable next() {
                    last = it.next();
                    if (!perNodeHb) {
                        Integer prev = seenCounts.get(last);
                        int idx = prev != null ? prev : 0;
                        seenCounts.put(last, idx + 1);
                        lastOccurrenceIdx = idx;
                    }
                    canRemove = true;
                    return last;
                }

                @Override
                public void remove() {
                    if (!canRemove) {
                        it.remove();
                        return;
                    }
                    boolean callTerminated = false;
                    lock.lock();
                    try {
                        Object oldRawDelayHead = peekRawDelayHeadLocked();
                        if (perNodeHb) {
                            int beforeSize = workQueue.size();
                            it.remove();
                            canRemove = false;
                            if (workQueue.size() < beforeSize) {
                                signalTaskAvailableAfterRemovalLocked(true, oldRawDelayHead);
                            }
                            callTerminated = checkTerminatedLocked();
                        } else {
                            int before = countIdentity(workQueue, last);
                            it.remove();
                            canRemove = false;
                            int after = countIdentity(workQueue, last);
                            if (after < before) {
                                if (taskHb.count(last) <= 1) {
                                    taskHb.drop(last);
                                } else {
                                    int dropIdx = Math.min(lastOccurrenceIdx, Math.max(0, before - 1));
                                    taskHb.dropAt(last, dropIdx);
                                }
                                Integer cur = seenCounts.get(last);
                                if (cur != null && cur > 1) {
                                    seenCounts.put(last, cur - 1);
                                } else {
                                    seenCounts.remove(last);
                                }
                                reconcileTaskHbIfExcessLocked();
                                signalTaskAvailableAfterRemovalLocked(true, oldRawDelayHead);
                                callTerminated = checkTerminatedLocked();
                            }
                        }
                    } finally {
                        unlockIfHeld();
                    }
                    invokeTerminatedAfterUnlock(callTerminated, null);
                }
            };
        }
    }
}
