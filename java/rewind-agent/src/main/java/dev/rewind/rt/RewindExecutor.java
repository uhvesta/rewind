package dev.rewind.rt;

import java.lang.ref.WeakReference;
import java.util.ArrayList;
import java.util.Collection;
import java.util.Collections;
import java.util.IdentityHashMap;
import java.util.Iterator;
import java.util.List;
import java.util.Objects;
import java.util.PriorityQueue;
import java.util.Set;
import java.util.concurrent.AbstractExecutorService;
import java.util.concurrent.Callable;
import java.util.concurrent.CancellationException;
import java.util.concurrent.Delayed;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Executor;
import java.util.concurrent.ExecutorCompletionService;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Future;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.RejectedExecutionHandler;
import java.util.concurrent.RunnableFuture;
import java.util.concurrent.RunnableScheduledFuture;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.ThreadFactory;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.locks.Condition;

/**
 * Cooperative ExecutorService backed by RewindThread workers and
 * RewindReentrantLock/Condition so pool tasks execute deterministically without OS blocking.
 * Does not implement ScheduledExecutorService directly; RewindScheduledThreadPoolExecutor
 * delegates scheduled execution to an instance of this class.
 */
public final class RewindExecutor extends AbstractExecutorService {

    private static final List<WeakReference<RewindExecutor>> SESSION_EXECUTORS = new ArrayList<>();
    private static final Set<Thread> IDLE_WORKERS =
            Collections.synchronizedSet(Collections.newSetFromMap(new IdentityHashMap<>()));

    public static boolean isIdleWorker(Thread t) {
        return t != null && IDLE_WORKERS.contains(t);
    }

    private volatile int maxPoolSize;
    private volatile ThreadFactory threadFactory;
    private final boolean virtualThreads;
    private final RewindScheduledThreadPoolExecutor owner;
    // A2:JMM-11: no HB through the bookkeeping lock. Submit -> run travels on QueueEntry.submitHb; worker
    // exits accumulate into exitHb, acquired by an awaitTermination() that returns true.
    private final RewindReentrantLock lock = new RewindReentrantLock(false, true, false);
    private final RewindScheduler.SessionHb exitHb = new RewindScheduler.SessionHb();
    private final Condition notEmpty = lock.newCondition();
    private final Condition terminatedCond = lock.newCondition();
    private final PriorityQueue<QueueEntry> queue = new PriorityQueue<>();
    private final List<Thread> workers = new ArrayList<>();
    private long nextSeq = 0L;
    private volatile boolean shutdown = false;
    private boolean shutdownNow = false;
    private boolean tidying = false;
    private volatile boolean terminated = false;
    private int activeWorkers = 0;
    private int largestPoolSize = 0;
    private long completedTaskCount = 0L;
    private int inFlightTasks = 0;
    private final java.util.concurrent.atomic.AtomicInteger executingTasks =
            new java.util.concurrent.atomic.AtomicInteger(0);
    private volatile boolean removeOnCancel = false;
    private volatile boolean sessionRegistered = false;
    private volatile boolean internalPool = false;
    private final String createdLoc;

    public RewindExecutor(int poolSize, ThreadFactory threadFactory) {
        this(poolSize, threadFactory, false, null);
    }

    /**
     * Executor for {@code Executors.newVirtualThreadPerTaskExecutor()} / {@code newThreadPerTaskExecutor}
     * (their only callers). An unbounded {@code poolSize} selects thread-per-task mode (A2:CON-03): every
     * task gets a fresh logical thread (own identity and thread-locals) that ends with the task, as in
     * the JDK, instead of reusable pooled workers. Not modelled: the thread is a platform-backed
     * RewindThread (instrumented code sees {@code isVirtual()} via the virtual flag; native or
     * uninstrumented code sees a platform thread), and carrier pinning is not simulated.
     */
    public RewindExecutor(int poolSize, ThreadFactory threadFactory, boolean virtualThreads) {
        this(poolSize, threadFactory, virtualThreads, null);
        this.threadPerTask = poolSize == Integer.MAX_VALUE;
    }

    private boolean threadPerTask = false;

    RewindExecutor(
            int poolSize,
            ThreadFactory threadFactory,
            boolean virtualThreads,
            RewindScheduledThreadPoolExecutor owner) {
        this.maxPoolSize = Math.max(1, poolSize);
        this.threadFactory = threadFactory;
        this.virtualThreads = virtualThreads;
        this.owner = owner;
        if (RewindScheduler.isCheckResourceLeaksActive()) {
            this.createdLoc = RewindHooks.captureUserCallerLoc();
        } else {
            RewindLoc.clear();
            this.createdLoc = "";
        }
        registerIfActive();
    }

    void markInternalPool() {
        this.internalPool = true;
    }

    void setMaxPoolSize(int maxPoolSize) {
        lock.lock();
        try {
            this.maxPoolSize = Math.max(1, maxPoolSize);
            if (workers.size() - joinBlockedWorkers > this.maxPoolSize) {
                notEmpty.signalAll();
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    void setThreadFactory(ThreadFactory threadFactory) {
        this.threadFactory = Objects.requireNonNull(threadFactory);
    }

    void updateCorePoolSize(int newCorePoolSize, RewindScheduledThreadPoolExecutor ownerPool) {
        boolean terminatedNow = false;
        Throwable primary = null;
        lock.lock();
        try {
            if (newCorePoolSize < 0 || newCorePoolSize > ownerPool.getMaximumPoolSizeRaw()) {
                throw new IllegalArgumentException();
            }
            int oldCore = ownerPool.getCorePoolSizeRaw();
            ownerPool.setCorePoolSizeRaw(newCorePoolSize);
            this.maxPoolSize = Math.max(1, newCorePoolSize);
            if (!shutdown && newCorePoolSize > oldCore) {
                registerIfActive();
                int queued = queue.size();
                int livePool = workers.size() - joinBlockedWorkers;
                if (newCorePoolSize > livePool && queued > 0) {
                    int target = Math.min(newCorePoolSize, livePool + queued);
                    while (workers.size() - joinBlockedWorkers < target) {
                        if (!spawnWorkerLocked()) {
                            break;
                        }
                    }
                }
            }
            if (workers.size() - joinBlockedWorkers > this.maxPoolSize) {
                notEmpty.signalAll();
            }
        } catch (Throwable t) {
            primary = t;
            throw t;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                terminatedNow = checkTerminatedLocked();
                lock.unlock();
            }
            invokeTerminatedAfterUnlock(terminatedNow, primary);
        }
    }

    void updateMaximumPoolSize(int newMaximumPoolSize, RewindScheduledThreadPoolExecutor ownerPool) {
        lock.lock();
        try {
            if (newMaximumPoolSize <= 0 || newMaximumPoolSize < ownerPool.getCorePoolSizeRaw()) {
                throw new IllegalArgumentException();
            }
            ownerPool.setMaximumPoolSizeRaw(newMaximumPoolSize);
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    boolean prestartCoreWorker() {
        boolean terminatedNow = false;
        Throwable primary = null;
        lock.lock();
        try {
            registerIfActive();
            int targetCore = owner != null ? owner.getCorePoolSizeRaw() : maxPoolSize;
            if (shutdown || workers.size() >= targetCore) {
                return false;
            }
            return spawnWorkerLocked();
        } catch (Throwable t) {
            primary = t;
            throw t;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                terminatedNow = checkTerminatedLocked();
                lock.unlock();
            }
            invokeTerminatedAfterUnlock(terminatedNow, primary);
        }
    }

    boolean prestartWorker(int targetCorePoolSize) {
        boolean terminatedNow = false;
        Throwable primary = null;
        lock.lock();
        try {
            registerIfActive();
            if (shutdown || workers.size() >= targetCorePoolSize) {
                return false;
            }
            return spawnWorkerLocked();
        } catch (Throwable t) {
            primary = t;
            throw t;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                terminatedNow = checkTerminatedLocked();
                lock.unlock();
            }
            invokeTerminatedAfterUnlock(terminatedNow, primary);
        }
    }

    private void registerIfActive() {
        if (sessionRegistered || !RewindScheduler.isActive()) {
            return;
        }
        synchronized (SESSION_EXECUTORS) {
            if (!sessionRegistered && RewindScheduler.isActive()) {
                Iterator<WeakReference<RewindExecutor>> it = SESSION_EXECUTORS.iterator();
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
     * Shuts down all RewindExecutor instances registered during the current session.
     * Called at session end so worker RewindThreads exit cleanly without leaking across runs.
     */
    public static void shutdownAllForSession() {
        List<RewindExecutor> toShutdown;
        synchronized (SESSION_EXECUTORS) {
            toShutdown = new ArrayList<>(SESSION_EXECUTORS.size());
            for (WeakReference<RewindExecutor> ref : SESSION_EXECUTORS) {
                RewindExecutor exec = ref.get();
                if (exec != null) {
                    exec.sessionRegistered = false;
                    toShutdown.add(exec);
                }
            }
            SESSION_EXECUTORS.clear();
        }
        for (RewindExecutor exec : toShutdown) {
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
            Iterator<WeakReference<RewindExecutor>> it = SESSION_EXECUTORS.iterator();
            while (it.hasNext()) {
                RewindExecutor exec = it.next().get();
                if (exec == null) {
                    it.remove();
                    continue;
                }
                if (!exec.internalPool && !exec.shutdown) {
                    out.add(exec.createdLoc != null ? exec.createdLoc : "");
                }
            }
        }
    }

    private void rejectTask(Runnable task) {
        if (owner != null) {
            RejectedExecutionHandler handler = owner.getRejectedExecutionHandler();
            if (handler != null) {
                handler.rejectedExecution(task, owner);
                return;
            }
        }
        throw new RejectedExecutionException("Executor is shut down");
    }

    @Override
    public void execute(Runnable command) {
        if (command == null) {
            throw new NullPointerException();
        }
        boolean rejected = false;
        boolean terminatedNow = false;
        Throwable primary = null;
        lock.lock();
        try {
            if (shutdown) {
                rejected = true;
            } else if (threadPerTask) {
                registerIfActive();
                RewindScheduler.ScopedHb submitHb = RewindScheduler.snapshotScopedHb();
                if (spawnWorkerLocked(command, submitHb)) {
                    inFlightTasks++;
                } else {
                    rejected = true;
                }
            } else {
                enqueueLocked(command, RewindHooks.nanoTime(), false);
            }
        } catch (Throwable t) {
            primary = t;
            throw t;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                terminatedNow = checkTerminatedLocked();
                lock.unlock();
            }
            invokeTerminatedAfterUnlock(terminatedNow, primary);
        }
        if (rejected) {
            rejectTask(command);
        }
    }

    private void enqueueLocked(Runnable command, long deadlineNs, boolean delayed) {
        RewindScheduledFuture<?> sf = (command instanceof RewindScheduledFuture<?>)
                ? (RewindScheduledFuture<?>) command
                : null;
        enqueueLocked(command, sf, deadlineNs, delayed);
    }

    private void enqueueLocked(
            Runnable command,
            RewindScheduledFuture<?> scheduledFuture,
            long deadlineNs,
            boolean delayed) {
        registerIfActive();
        RewindScheduler sched = delayed && RewindScheduler.isActive() ? RewindScheduler.current() : null;
        boolean countTimer = sched != null;
        if (countTimer) {
            sched.adjustPendingVirtualTimers(1);
        }
        QueueEntry entry = new QueueEntry(command, scheduledFuture, deadlineNs, nextSeq++, countTimer);
        entry.submitHb = RewindScheduler.snapshotScopedHb();
        queue.add(entry);
        if (workers.size() - joinBlockedWorkers < maxPoolSize) {
            boolean creationCompleted = false;
            try {
                Thread created = createWorkerThreadLocked(null, null);
                creationCompleted = true;
                if (created != null) {
                    startCreatedWorkerLocked(created);
                }
            } catch (Throwable t) {
                if (!creationCompleted || owner == null) {
                    rollbackEnqueuedEntryLocked(entry);
                }
                throw t;
            }
        }
        notEmpty.signalAll();
    }

    private void rollbackEnqueuedEntryLocked(QueueEntry entry) {
        Iterator<QueueEntry> it = queue.iterator();
        while (it.hasNext()) {
            if (it.next() == entry) {
                it.remove();
                break;
            }
        }
        entry.resolveTimer();
    }

    static boolean containsWorkerIdentity(List<Thread> workers, Thread target) {
        if (target == null) {
            return false;
        }
        for (int i = 0, n = workers.size(); i < n; i++) {
            if (workers.get(i) == target) {
                return true;
            }
        }
        return false;
    }

    static boolean removeWorkerByIdentity(List<Thread> workers, Thread target) {
        if (target == null) {
            return false;
        }
        for (int i = 0, n = workers.size(); i < n; i++) {
            if (workers.get(i) == target) {
                workers.remove(i);
                return true;
            }
        }
        return false;
    }

    private void onFutureCancelled(RewindScheduledFuture<?> future) {
        boolean terminatedNow = false;
        lock.lock();
        try {
            if (future != null) {
                Iterator<QueueEntry> it = queue.iterator();
                while (it.hasNext()) {
                    QueueEntry entry = it.next();
                    if (entry.scheduledFuture == future || entry.task == future) {
                        entry.resolveTimer();
                        if (removeOnCancel) {
                            it.remove();
                        }
                    }
                }
                if (removeOnCancel) {
                    terminatedNow = checkTerminatedLocked();
                }
            }
            notEmpty.signalAll();
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
        if (terminatedNow) {
            invokeTerminatedAfterUnlock(true, null);
        }
    }

    private void invokeTerminatedAfterUnlock(boolean terminatedNow, Throwable primary) {
        if (!terminatedNow || owner == null) {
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
            owner.invokeTerminated();
        } finally {
            try {
                lock.lock();
                try {
                    exitHb.recordJoin();
                    tidying = false;
                    terminated = true;
                    terminatedCond.signalAll();
                } finally {
                    if (lock.isHeldByCurrentThread()) {
                        lock.unlock();
                    }
                }
            } catch (RewindAbortError abortErr) {
                tidying = false;
                terminated = true;
                throw abortErr;
            }
        }
    }

    private static long remainingDelayNs(long deadlineNs, long nowNs) {
        if (deadlineNs <= nowNs) {
            return 0L;
        }
        long diff = deadlineNs - nowNs;
        return diff < 0L ? Long.MAX_VALUE : diff;
    }

    private boolean spawnWorkerLocked() {
        return spawnWorkerLocked(null, null);
    }

    private boolean spawnWorkerLocked(Runnable boundTask, RewindScheduler.ScopedHb boundSubmitHb) {
        Thread t = createWorkerThreadLocked(boundTask, boundSubmitHb);
        if (t == null) {
            return false;
        }
        startCreatedWorkerLocked(t);
        return true;
    }

    private Thread createWorkerThreadLocked(Runnable boundTask, RewindScheduler.ScopedHb boundSubmitHb) {
        Runnable loop = boundTask != null
                ? () -> workerLoop(boundTask, boundSubmitHb)
                : this::workerLoop;
        Thread t;
        boolean markVirtual = virtualThreads;
        ThreadFactory factory = owner != null ? owner.getThreadFactory() : this.threadFactory;
        if (factory != null) {
            t = factory.newThread(loop);
            if (t == null) {
                return null;
            }
            if (t instanceof RewindThread) {
                markVirtual = markVirtual || ((RewindThread) t).isVirtualFlag();
            } else {
                boolean wasVirtual = RewindHooks.threadIsVirtual(t);
                markVirtual = markVirtual || wasVirtual;
                RewindThread rt = new RewindThread(loop, t.getName());
                rt.setDaemon(t.isDaemon() || wasVirtual);
                if (t.getUncaughtExceptionHandler() != null) {
                    rt.setUncaughtExceptionHandler(t.getUncaughtExceptionHandler());
                }
                rt.setContextClassLoader(t.getContextClassLoader());
                rt.setPriority(t.getPriority());
                t = rt;
            }
        } else {
            RewindThread rt = new RewindThread(loop, "rewind-pool-" + (workers.size() + 1));
            rt.setContextClassLoader(ClassLoader.getSystemClassLoader());
            t = rt;
        }
        if (markVirtual && t instanceof RewindThread) {
            ((RewindThread) t).setVirtualFlag(true);
            t.setDaemon(true);
        }
        return t;
    }

    private void startCreatedWorkerLocked(Thread t) {
        int addedIdx = workers.size();
        workers.add(t);
        activeWorkers++;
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
                    removeWorkerByIdentity(workers, t);
                }
                activeWorkers--;
            }
        }
    }

    private void workerLoop() {
        workerLoop(null, null);
    }

    private void workerLoop(Runnable boundTask, RewindScheduler.ScopedHb boundSubmitHb) {
        boolean isBound = (boundTask != null);
        Throwable uncaught = null;
        boolean completedAbruptly = false;
        boolean aborted = false;
        boolean terminatedNow = false;
        try {
            while (true) {
                Runnable task = null;
                lock.lock();
                try {
                    if (isBound) {
                        if (shutdownNow) {
                            if (inFlightTasks > 0) {
                                inFlightTasks--;
                            }
                            return;
                        }
                        clearCurrentThreadInterruptWithoutHb();
                        RewindScheduler.mergeScopedHb(boundSubmitHb);
                        task = boundTask;
                    } else {
                        while (!shutdownNow) {
                            // Clear any residual interrupt left by a prior task before checking the queue or awaiting (Z-JVM-05).
                            clearCurrentThreadInterruptWithoutHb();
                            while (!queue.isEmpty()) {
                                QueueEntry peek = queue.peek();
                                if (peek.isCancelledFast()) {
                                    QueueEntry cancelledEntry = queue.poll();
                                    if (cancelledEntry != null) {
                                        cancelledEntry.resolveTimer();
                                    }
                                    continue;
                                }
                                break;
                            }
                            if (queue.isEmpty()) {
                                if (shutdown || threadPerTask) {
                                    return;
                                }
                                if (workers.size() - joinBlockedWorkers > maxPoolSize) {
                                    // Retire a compensation spare once the joiners it replaced have resumed.
                                    return;
                                }
                                Thread me = Thread.currentThread();
                                IDLE_WORKERS.add(me);
                                try {
                                    notEmpty.await();
                                } finally {
                                    IDLE_WORKERS.remove(me);
                                }
                                continue;
                            }
                            QueueEntry head = queue.peek();
                            long remainingNs = remainingDelayNs(head.deadlineNs, RewindHooks.nanoTime());
                            if (remainingNs > 0L) {
                                Thread me = Thread.currentThread();
                                IDLE_WORKERS.add(me);
                                try {
                                    notEmpty.awaitNanos(remainingNs);
                                } finally {
                                    IDLE_WORKERS.remove(me);
                                }
                                continue;
                            }
                            QueueEntry due = queue.poll();
                            due.resolveTimer();
                            RewindScheduler.mergeScopedHb(due.submitHb);
                            inFlightTasks++;
                            task = due.task;
                            break;
                        }
                        if (shutdownNow) {
                            return;
                        }
                    }
                } catch (InterruptedException e) {
                    if (shutdownNow || (shutdown && queue.isEmpty())) {
                        return;
                    }
                    continue;
                } finally {
                    if (lock.isHeldByCurrentThread()) {
                        lock.unlock();
                    }
                }
                if (task != null) {
                    executingTasks.incrementAndGet();
                    boolean taskAborted = false;
                    try {
                        RewindHooks.onWorkerTaskBegin();
                        try {
                            if (owner != null) {
                                Throwable thrown = null;
                                owner.invokeBeforeExecute(Thread.currentThread(), task);
                                try {
                                    task.run();
                                } catch (RewindAbortError err) {
                                    thrown = err;
                                    taskAborted = true;
                                    throw err;
                                } catch (Throwable t) {
                                    thrown = t;
                                    throw t;
                                } finally {
                                    if (!(thrown instanceof RewindAbortError)) {
                                        recordNonCooperativeFutureHbBeforeAfterExecute(task);
                                        owner.invokeAfterExecute(task, thrown);
                                    }
                                }
                            } else {
                                boolean abortedTask = false;
                                try {
                                    task.run();
                                } catch (RewindAbortError err) {
                                    abortedTask = true;
                                    taskAborted = true;
                                    throw err;
                                } finally {
                                    if (!abortedTask) {
                                        recordNonCooperativeFutureHbBeforeAfterExecute(task);
                                    }
                                }
                            }
                        } finally {
                            RewindHooks.onWorkerTaskEnd();
                        }
                    } finally {
                        executingTasks.decrementAndGet();
                        if (!taskAborted) {
                            lock.lock();
                            try {
                                if (inFlightTasks > 0) {
                                    inFlightTasks--;
                                }
                                completedTaskCount++;
                            } finally {
                                if (lock.isHeldByCurrentThread()) {
                                    lock.unlock();
                                }
                            }
                        }
                    }
                    if (threadPerTask) {
                        return; // the task's thread ends with the task (A2:CON-03)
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
            Throwable pendingSpawnFailure = null;
            lock.lock();
            try {
                activeWorkers--;
                exitHb.recordJoin();
                Thread currWorker = Thread.currentThread();
                removeWorkerByIdentity(workers, currWorker);
                if (currWorker instanceof RewindThread) {
                    ((RewindThread) currWorker).markExiting();
                }
                if (!aborted && !shutdownNow
                        && ((!queue.isEmpty() && (workers.isEmpty()
                        || (completedAbruptly && !virtualThreads && !threadPerTask
                                && workers.size() - joinBlockedWorkers < maxPoolSize)))
                        || (completedAbruptly && !shutdown && !virtualThreads && !threadPerTask
                                && workers.size() < maxPoolSize))) {
                    try {
                        spawnWorkerLocked();
                    } catch (Throwable t) {
                        pendingSpawnFailure = t;
                    }
                }
                terminatedNow = checkTerminatedLocked();
            } finally {
                if (lock.isHeldByCurrentThread()) {
                    lock.unlock();
                }
            }
            try {
                invokeTerminatedAfterUnlock(terminatedNow, pendingSpawnFailure);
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

    private boolean checkTerminatedLocked() {
        if (shutdown && !tidying && !terminated && activeWorkers == 0 && queue.isEmpty()) {
            if (owner == null) {
                terminated = true;
                terminatedCond.signalAll();
                return false;
            }
            tidying = true;
            return true;
        }
        return false;
    }

    @Override
    public void shutdown() {
        List<Runnable> toCancel = null;
        boolean terminatedNow;
        lock.lock();
        try {
            shutdown = true;
            toCancel = purgeForShutdownPoliciesLocked();
            notEmpty.signalAll();
            terminatedNow = checkTerminatedLocked();
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
        cancelAll(toCancel);
        invokeTerminatedAfterUnlock(terminatedNow, null);
    }

    @Override
    public List<Runnable> shutdownNow() {
        boolean terminatedNow;
        List<Runnable> remaining;
        lock.lock();
        try {
            shutdown = true;
            shutdownNow = true;
            remaining = new ArrayList<>(queue.size());
            for (QueueEntry entry : queue) {
                entry.resolveTimer();
                remaining.add(entry.task);
            }
            queue.clear();
            notEmpty.signalAll();
            for (Thread w : workers) {
                w.interrupt();
            }
            terminatedNow = checkTerminatedLocked();
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
        invokeTerminatedAfterUnlock(terminatedNow, null);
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
                if (nanos <= 0L) {
                    return false;
                }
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

    public int getActiveWorkerCount() {
        return executingTasks.get();
    }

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

    public long getTaskCount() {
        lock.lock();
        try {
            return completedTaskCount + inFlightTasks + queue.size();
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    public int getQueuedTaskCount() {
        lock.lock();
        try {
            return queue.size();
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    void setRemoveOnCancelPolicy(boolean value) {
        this.removeOnCancel = value;
    }

    boolean getRemoveOnCancelPolicy() {
        return this.removeOnCancel;
    }

    private static boolean matchesTask(Runnable queued, Object target) {
        if (queued == target || target.equals(queued)) {
            return true;
        }
        return !(queued instanceof RewindScheduledFuture<?>) && queued.equals(target);
    }

    boolean queueContains(Object target) {
        if (target == null) {
            return false;
        }
        lock.lock();
        try {
            for (QueueEntry entry : queue) {
                RewindScheduler.HbOverlayToken overlay = RewindScheduler.pushHbOverlay(entry.submitHb);
                try {
                    if (matchesTask(entry.task, target)) {
                        return true;
                    }
                } finally {
                    RewindScheduler.popHbOverlay(overlay);
                }
            }
            return false;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    boolean removeQueuedTask(Object target) {
        if (target == null) {
            return false;
        }
        boolean terminatedNow = false;
        lock.lock();
        try {
            Iterator<QueueEntry> it = queue.iterator();
            while (it.hasNext()) {
                QueueEntry entry = it.next();
                boolean match;
                RewindScheduler.HbOverlayToken overlay = RewindScheduler.pushHbOverlay(entry.submitHb);
                try {
                    match = matchesTask(entry.task, target);
                } finally {
                    RewindScheduler.popHbOverlay(overlay);
                }
                if (match) {
                    entry.resolveTimer();
                    it.remove();
                    RewindScheduler.mergeScopedHb(entry.submitHb);
                    notEmpty.signalAll();
                    terminatedNow = checkTerminatedLocked();
                    return true;
                }
            }
            return false;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
            invokeTerminatedAfterUnlock(terminatedNow, null);
        }
    }

    /**
     * Removes the still-queued (unstarted) runner for {@code task} that a fork/submit placed in this
     * pool, so a joiner can execute it itself (ForkJoinPool "unfork"/tryUnpush). Returns the runner,
     * or {@code null} when the task is not queued here (already taken by a worker, or never forked here).
     * The queue is only mutated under the cooperative lock, so the outcome is a function of the
     * scheduled execution and replays identically.
     */
    Runnable removeQueuedForkJoinTask(java.util.concurrent.ForkJoinTask<?> task) {
        if (task == null) {
            return null;
        }
        boolean terminatedNow = false;
        lock.lock();
        try {
            Iterator<QueueEntry> it = queue.iterator();
            while (it.hasNext()) {
                QueueEntry entry = it.next();
                if (entry.task instanceof RewindForkJoinPoolSupport.ForkJoinTaskRunner
                        && ((RewindForkJoinPoolSupport.ForkJoinTaskRunner) entry.task).task == task) {
                    entry.resolveTimer();
                    it.remove();
                    // fork -> run edge, as when a worker dequeues it (A2:JMM-11)
                    RewindScheduler.mergeScopedHb(entry.submitHb);
                    terminatedNow = checkTerminatedLocked();
                    return entry.task;
                }
            }
            return null;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
            invokeTerminatedAfterUnlock(terminatedNow, null);
        }
    }

    /** Workers of this pool currently blocked in a ForkJoin join/invoke (compensated: not counted against capacity). */
    private int joinBlockedWorkers = 0;

    /**
     * ForkJoinPool compensation: called before the current thread blocks waiting for a ForkJoinTask.
     * If the current thread is a worker of this pool, it stops counting against the pool's
     * parallelism and a spare worker is started when queued work would otherwise have no worker.
     * Returns {@code true} when the caller must call {@link #endJoinBlock()} afterwards.
     */
    boolean beginJoinBlock() {
        boolean terminatedNow = false;
        boolean incremented = false;
        Throwable primary = null;
        lock.lock();
        try {
            if (shutdownNow || !containsWorkerIdentity(workers, Thread.currentThread())) {
                return false;
            }
            joinBlockedWorkers++;
            incremented = true;
            if (!queue.isEmpty() && workers.size() - joinBlockedWorkers < maxPoolSize) {
                spawnWorkerLocked();
            }
            return true;
        } catch (Throwable t) {
            primary = t;
            if (incremented && joinBlockedWorkers > 0) {
                joinBlockedWorkers--;
            }
            throw t;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                terminatedNow = checkTerminatedLocked();
                lock.unlock();
            }
            invokeTerminatedAfterUnlock(terminatedNow, primary);
        }
    }

    void endJoinBlock() {
        lock.lock();
        try {
            if (joinBlockedWorkers > 0) {
                joinBlockedWorkers--;
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    void purgeCancelledTasks() {
        boolean terminatedNow = false;
        lock.lock();
        try {
            boolean removed = false;
            Iterator<QueueEntry> it = queue.iterator();
            while (it.hasNext()) {
                QueueEntry entry = it.next();
                if (entry.isCancelledFast()) {
                    entry.resolveTimer();
                    it.remove();
                    removed = true;
                }
            }
            if (removed) {
                notEmpty.signalAll();
                terminatedNow = checkTerminatedLocked();
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
        invokeTerminatedAfterUnlock(terminatedNow, null);
    }

    List<QueueEntry> snapshotQueueEntries() {
        lock.lock();
        try {
            List<QueueEntry> sorted = new ArrayList<>(queue);
            Collections.sort(sorted);
            return sorted;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    List<Runnable> snapshotQueueWithHb() {
        lock.lock();
        try {
            List<QueueEntry> sorted = new ArrayList<>(queue);
            Collections.sort(sorted);
            List<Runnable> tasks = new ArrayList<>(sorted.size());
            for (QueueEntry entry : sorted) {
                RewindScheduler.mergeScopedHb(entry.submitHb);
                tasks.add(entry.task);
            }
            return tasks;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    boolean removeQueuedEntry(QueueEntry target) {
        if (target == null) {
            return false;
        }
        boolean terminatedNow = false;
        boolean removed = false;
        lock.lock();
        try {
            Iterator<QueueEntry> it = queue.iterator();
            while (it.hasNext()) {
                QueueEntry entry = it.next();
                if (entry == target) {
                    entry.resolveTimer();
                    it.remove();
                    notEmpty.signalAll();
                    terminatedNow = checkTerminatedLocked();
                    removed = true;
                    break;
                }
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
        invokeTerminatedAfterUnlock(terminatedNow, null);
        return removed;
    }

    void clearQueue() {
        boolean terminatedNow = false;
        lock.lock();
        try {
            for (QueueEntry entry : queue) {
                entry.resolveTimer();
            }
            queue.clear();
            notEmpty.signalAll();
            terminatedNow = checkTerminatedLocked();
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
        invokeTerminatedAfterUnlock(terminatedNow, null);
    }

    Runnable peekQueuedTask() {
        lock.lock();
        try {
            QueueEntry head = queue.peek();
            if (head == null) {
                return null;
            }
            RewindScheduler.mergeScopedHb(head.submitHb);
            return head.task;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    Runnable pollQueuedTask() {
        boolean terminatedNow = false;
        Runnable polled = null;
        lock.lock();
        try {
            QueueEntry head = queue.peek();
            if (head != null && remainingDelayNs(head.deadlineNs, RewindHooks.nanoTime()) <= 0L) {
                queue.poll();
                head.resolveTimer();
                RewindScheduler.mergeScopedHb(head.submitHb);
                if (!queue.isEmpty() || shutdown) {
                    notEmpty.signalAll();
                }
                terminatedNow = checkTerminatedLocked();
                polled = head.task;
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
        invokeTerminatedAfterUnlock(terminatedNow, null);
        return polled;
    }

    Runnable takeQueuedTask() throws InterruptedException {
        if (RewindHooks.threadInterrupted()) {
            throw new InterruptedException();
        }
        boolean terminatedNow = false;
        Runnable taken = null;
        lock.lockInterruptibly();
        try {
            for (;;) {
                QueueEntry head = queue.peek();
                if (head == null) {
                    notEmpty.await();
                } else {
                    long delayNs = remainingDelayNs(head.deadlineNs, RewindHooks.nanoTime());
                    if (delayNs <= 0L) {
                        queue.poll();
                        head.resolveTimer();
                        RewindScheduler.mergeScopedHb(head.submitHb);
                        if (!queue.isEmpty() || shutdown) {
                            notEmpty.signalAll();
                        }
                        terminatedNow = checkTerminatedLocked();
                        taken = head.task;
                        break;
                    }
                    head = null;
                    notEmpty.awaitNanos(delayNs);
                }
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
        invokeTerminatedAfterUnlock(terminatedNow, null);
        return taken;
    }

    Runnable pollQueuedTask(long timeout, TimeUnit unit) throws InterruptedException {
        long nanos = unit.toNanos(timeout);
        if (RewindHooks.threadInterrupted()) {
            throw new InterruptedException();
        }
        boolean terminatedNow = false;
        Runnable polled = null;
        lock.lockInterruptibly();
        try {
            for (;;) {
                QueueEntry head = queue.peek();
                if (head == null) {
                    if (nanos <= 0L) {
                        return null;
                    }
                    if (RewindScheduler.shouldInjectTimeoutChaosIfActive("queue.poll", "")) {
                        return null;
                    }
                    nanos = notEmpty.awaitNanos(nanos);
                } else {
                    long delayNs = remainingDelayNs(head.deadlineNs, RewindHooks.nanoTime());
                    if (delayNs <= 0L) {
                        queue.poll();
                        head.resolveTimer();
                        RewindScheduler.mergeScopedHb(head.submitHb);
                        if (!queue.isEmpty() || shutdown) {
                            notEmpty.signalAll();
                        }
                        terminatedNow = checkTerminatedLocked();
                        polled = head.task;
                        break;
                    }
                    if (nanos <= 0L) {
                        return null;
                    }
                    if (RewindScheduler.shouldInjectTimeoutChaosIfActive("queue.poll", "")) {
                        return null;
                    }
                    head = null;
                    long waitNs = Math.min(nanos, delayNs);
                    long timeLeft = notEmpty.awaitNanos(waitNs);
                    long elapsed = timeLeft <= 0L
                            ? RewindScheduler.satAdd(waitNs, -timeLeft)
                            : Math.max(0L, waitNs - timeLeft);
                    nanos = elapsed >= nanos ? 0L : nanos - elapsed;
                }
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
        invokeTerminatedAfterUnlock(terminatedNow, null);
        return polled;
    }

    int drainQueueTo(Collection<? super Runnable> c, int maxElements) {
        Objects.requireNonNull(c);
        if (maxElements <= 0) {
            return 0;
        }
        boolean terminatedNow = false;
        int n = 0;
        Throwable primary = null;
        lock.lock();
        try {
            long now = RewindHooks.nanoTime();
            while (n < maxElements && !queue.isEmpty()) {
                QueueEntry head = queue.peek();
                if (remainingDelayNs(head.deadlineNs, now) > 0L) {
                    break;
                }
                RewindScheduler.mergeScopedHb(head.submitHb);
                c.add(head.task);
                queue.poll();
                head.resolveTimer();
                n++;
            }
            return n;
        } catch (Throwable t) {
            primary = t;
            throw t;
        } finally {
            if (n > 0) {
                if (!queue.isEmpty() || shutdown) {
                    notEmpty.signalAll();
                }
                terminatedNow = checkTerminatedLocked();
            }
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
            invokeTerminatedAfterUnlock(terminatedNow, primary);
        }
    }

    boolean offerToQueue(Runnable r) {
        Objects.requireNonNull(r);
        boolean terminatedNow = false;
        Throwable primary = null;
        lock.lock();
        try {
            if (shutdown) {
                return false;
            }
            long now = RewindHooks.nanoTime();
            long deadlineNs;
            if (r instanceof RewindScheduledFuture<?>) {
                deadlineNs = ((RewindScheduledFuture<?>) r).deadlineNs;
            } else if (r instanceof Delayed) {
                long delayNs = ((Delayed) r).getDelay(TimeUnit.NANOSECONDS);
                deadlineNs = RewindScheduler.satAdd(now, delayNs);
            } else {
                deadlineNs = now;
            }
            boolean delayed = deadlineNs > now;
            enqueueLocked(r, deadlineNs, delayed);
            return true;
        } catch (Throwable t) {
            primary = t;
            throw t;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                terminatedNow = checkTerminatedLocked();
                lock.unlock();
            }
            invokeTerminatedAfterUnlock(terminatedNow, primary);
        }
    }

    @FunctionalInterface
    interface TaskFactory<T> {
        RunnableFuture<T> create(Callable<T> task);
    }

    @Override
    public <T> List<Future<T>> invokeAll(Collection<? extends Callable<T>> tasks)
            throws InterruptedException {
        return doInvokeAll(this, this::newTaskFor, tasks);
    }

    @Override
    public <T> List<Future<T>> invokeAll(Collection<? extends Callable<T>> tasks, long timeout, TimeUnit unit)
            throws InterruptedException {
        return doInvokeAll(this, this::newTaskFor, tasks, timeout, unit);
    }

    static <T> List<Future<T>> doInvokeAll(
            Executor executor,
            TaskFactory<T> newTaskFor,
            Collection<? extends Callable<T>> tasks) throws InterruptedException {
        if (tasks == null) {
            throw new NullPointerException();
        }
        ArrayList<Future<T>> futures = new ArrayList<>(tasks.size());
        boolean done = false;
        try {
            for (Callable<T> t : tasks) {
                RunnableFuture<T> f = newTaskFor.create(t);
                futures.add(f);
                executor.execute(f);
            }
            for (int i = 0, size = futures.size(); i < size; i++) {
                Future<T> f = futures.get(i);
                if (!f.isDone()) {
                    try {
                        f.get();
                    } catch (CancellationException | ExecutionException ignore) {
                    }
                } else {
                    mergeCompletedFutureHb(f);
                }
            }
            done = true;
            return futures;
        } finally {
            if (!done) {
                for (int i = 0, size = futures.size(); i < size; i++) {
                    futures.get(i).cancel(true);
                }
            }
        }
    }

    static <T> List<Future<T>> doInvokeAll(
            Executor executor,
            TaskFactory<T> newTaskFor,
            Collection<? extends Callable<T>> tasks,
            long timeout,
            TimeUnit unit) throws InterruptedException {
        if (tasks == null) {
            throw new NullPointerException();
        }
        long nanos = unit.toNanos(timeout);
        ArrayList<Future<T>> futures = new ArrayList<>(tasks.size());
        boolean done = false;
        try {
            for (Callable<T> t : tasks) {
                futures.add(newTaskFor.create(t));
            }
            final long deadline = RewindScheduler.satAdd(RewindHooks.nanoTime(), nanos);
            final int size = futures.size();

            for (int i = 0; i < size; i++) {
                executor.execute((Runnable) futures.get(i));
                nanos = deadline - RewindHooks.nanoTime();
                if (nanos <= 0L) {
                    return futures;
                }
            }

            for (int i = 0; i < size; i++) {
                Future<T> f = futures.get(i);
                if (!f.isDone()) {
                    if (nanos <= 0L) {
                        return futures;
                    }
                    try {
                        f.get(nanos, TimeUnit.NANOSECONDS);
                    } catch (CancellationException | ExecutionException ignore) {
                    } catch (TimeoutException toe) {
                        return futures;
                    }
                    nanos = deadline - RewindHooks.nanoTime();
                } else {
                    mergeCompletedFutureHb(f);
                }
            }
            done = true;
            return futures;
        } finally {
            if (!done) {
                for (int i = 0, size = futures.size(); i < size; i++) {
                    futures.get(i).cancel(true);
                }
            }
        }
    }

    private static void mergeCompletedFutureHb(Future<?> f) {
        if (f instanceof RewindFutureTask<?>) {
            ((RewindFutureTask<?>) f).mergeCompletionHb();
        } else if (f instanceof RewindScheduledFuture<?>) {
            ((RewindScheduledFuture<?>) f).mergeCompletionHb();
        } else if (!f.isCancelled()) {
            RewindHooks.mergeFutureCompletionHb(f);
        }
    }

    static void recordNonCooperativeFutureHbBeforeAfterExecute(Runnable task) {
        if (task instanceof Future<?>
                && !(task instanceof RewindCooperativeFuture)
                && !(task instanceof RewindCompletableFuture<?>)) {
            Future<?> f = (Future<?>) task;
            if (f.isDone() && !f.isCancelled()) {
                RewindHooks.recordFutureCompletionHb(f);
            }
        }
    }

    @Override
    public <T> T invokeAny(Collection<? extends Callable<T>> tasks)
            throws InterruptedException, ExecutionException {
        try {
            return doInvokeAny(this, tasks, false, 0L);
        } catch (TimeoutException cannotHappen) {
            throw new ExecutionException(cannotHappen);
        }
    }

    @Override
    public <T> T invokeAny(Collection<? extends Callable<T>> tasks, long timeout, TimeUnit unit)
            throws InterruptedException, ExecutionException, TimeoutException {
        return doInvokeAny(this, tasks, true, unit.toNanos(timeout));
    }

    static <T> T doInvokeAny(
            ExecutorService executor,
            Collection<? extends Callable<T>> tasks,
            boolean timed,
            long nanos) throws InterruptedException, ExecutionException, TimeoutException {
        if (tasks == null) {
            throw new NullPointerException();
        }
        int ntasks = tasks.size();
        if (ntasks == 0) {
            throw new IllegalArgumentException();
        }
        ArrayList<Future<T>> futures = new ArrayList<>(ntasks);
        ExecutorCompletionService<T> ecs =
                new ExecutorCompletionService<>(executor, new RewindLinkedBlockingQueue<>());
        try {
            ExecutionException ee = null;
            final long deadline = timed ? RewindScheduler.satAdd(RewindHooks.nanoTime(), nanos) : 0L;
            Iterator<? extends Callable<T>> it = tasks.iterator();

            futures.add(ecs.submit(it.next()));
            --ntasks;
            int active = 1;

            for (;;) {
                Future<T> f = ecs.poll();
                if (f == null) {
                    if (ntasks > 0) {
                        --ntasks;
                        futures.add(ecs.submit(it.next()));
                        ++active;
                    } else if (active == 0) {
                        break;
                    } else if (timed) {
                        f = ecs.poll(nanos, TimeUnit.NANOSECONDS);
                        if (f == null) {
                            throw new TimeoutException();
                        }
                        nanos = deadline - RewindHooks.nanoTime();
                    } else {
                        f = ecs.take();
                    }
                }
                if (f != null) {
                    --active;
                    try {
                        T result = f.get();
                        RewindHooks.mergeFutureCompletionHb(f);
                        return result;
                    } catch (ExecutionException eex) {
                        ee = eex;
                    } catch (RuntimeException rex) {
                        ee = new ExecutionException(rex);
                    }
                }
            }

            if (ee == null) {
                ee = new ExecutionException((Throwable) null);
            }
            throw ee;
        } finally {
            for (Future<T> f : futures) {
                f.cancel(true);
            }
        }
    }

    @Override
    protected <T> java.util.concurrent.RunnableFuture<T> newTaskFor(Runnable runnable, T value) {
        return new RewindScheduledFuture<>(this, () -> {
            runnable.run();
            return value;
        }, RewindHooks.nanoTime(), 0L);
    }

    @Override
    protected <T> java.util.concurrent.RunnableFuture<T> newTaskFor(Callable<T> callable) {
        return new RewindScheduledFuture<>(this, callable, RewindHooks.nanoTime(), 0L);
    }

    private <V> RunnableScheduledFuture<V> decorateScheduledTask(
            Runnable runnable, RewindScheduledFuture<V> core) {
        RunnableScheduledFuture<V> decorated = owner != null
                ? Objects.requireNonNull(owner.invokeDecorateTask(runnable, core))
                : core;
        core.setQueuedTask(decorated);
        return decorated;
    }

    private <V> RunnableScheduledFuture<V> decorateScheduledTask(
            Callable<V> callable, RewindScheduledFuture<V> core) {
        RunnableScheduledFuture<V> decorated = owner != null
                ? Objects.requireNonNull(owner.invokeDecorateTask(callable, core))
                : core;
        core.setQueuedTask(decorated);
        return decorated;
    }

    public ScheduledFuture<?> schedule(Runnable command, long delay, TimeUnit unit) {
        if (command == null || unit == null) throw new NullPointerException();
        long delayNs = Math.max(0L, unit.toNanos(delay));
        long deadlineNs = RewindScheduler.satAdd(RewindHooks.nanoTime(), delayNs);
        RewindScheduledFuture<Void> core = new RewindScheduledFuture<>(this, () -> {
            command.run();
            return null;
        }, deadlineNs, 0L);
        RunnableScheduledFuture<Void> future = decorateScheduledTask(command, core);
        enqueueScheduled(future, core, deadlineNs, delayNs > 0L);
        return future;
    }

    public <V> ScheduledFuture<V> schedule(Callable<V> callable, long delay, TimeUnit unit) {
        if (callable == null || unit == null) throw new NullPointerException();
        long delayNs = Math.max(0L, unit.toNanos(delay));
        long deadlineNs = RewindScheduler.satAdd(RewindHooks.nanoTime(), delayNs);
        RewindScheduledFuture<V> core = new RewindScheduledFuture<>(this, callable, deadlineNs, 0L);
        RunnableScheduledFuture<V> future = decorateScheduledTask(callable, core);
        enqueueScheduled(future, core, deadlineNs, delayNs > 0L);
        return future;
    }

    public ScheduledFuture<?> scheduleAtFixedRate(Runnable command, long initialDelay, long period, TimeUnit unit) {
        if (command == null || unit == null) throw new NullPointerException();
        if (period <= 0L) throw new IllegalArgumentException();
        long initNs = Math.max(0L, unit.toNanos(initialDelay));
        long periodNs = Math.max(1L, unit.toNanos(period));
        long deadlineNs = RewindScheduler.satAdd(RewindHooks.nanoTime(), initNs);
        RewindScheduledFuture<Void> core = new RewindScheduledFuture<>(this, () -> {
            command.run();
            return null;
        }, deadlineNs, periodNs);
        RunnableScheduledFuture<Void> future = decorateScheduledTask(command, core);
        enqueueScheduled(future, core, deadlineNs, initNs > 0L);
        return future;
    }

    public ScheduledFuture<?> scheduleWithFixedDelay(Runnable command, long initialDelay, long delay, TimeUnit unit) {
        if (command == null || unit == null) throw new NullPointerException();
        if (delay <= 0L) throw new IllegalArgumentException();
        long initNs = Math.max(0L, unit.toNanos(initialDelay));
        long delayNs = Math.max(1L, unit.toNanos(delay));
        long deadlineNs = RewindScheduler.satAdd(RewindHooks.nanoTime(), initNs);
        RewindScheduledFuture<Void> core = new RewindScheduledFuture<>(this, () -> {
            command.run();
            return null;
        }, deadlineNs, -delayNs);
        RunnableScheduledFuture<Void> future = decorateScheduledTask(command, core);
        enqueueScheduled(future, core, deadlineNs, initNs > 0L);
        return future;
    }

    ScheduledFuture<?> scheduleTimerTask(Runnable command, long signedInitialDelayMs, long periodMs) {
        if (command == null) throw new NullPointerException();
        long initNs = RewindScheduler.satMul(signedInitialDelayMs, 1_000_000L);
        long deadlineNs = RewindScheduler.satAdd(RewindHooks.nanoTime(), initNs);
        long periodNs;
        if (periodMs == 0L) {
            periodNs = 0L;
        } else if (periodMs > 0L) {
            periodNs = Math.max(1L, RewindScheduler.satMul(periodMs, 1_000_000L));
        } else {
            periodNs = -Math.max(1L, RewindScheduler.satMul(-periodMs, 1_000_000L));
        }
        RewindScheduledFuture<Void> core = new RewindScheduledFuture<>(
                this,
                () -> {
                    command.run();
                    return null;
                },
                deadlineNs,
                periodNs,
                true,
                periodMs < 0L);
        core.setQueuedTask(core);
        enqueueScheduled(core, core, deadlineNs, signedInitialDelayMs > 0L);
        return core;
    }

    private static long peekCurrentNanoTime() {
        RewindScheduler sched = RewindScheduler.isActive() ? RewindScheduler.current() : null;
        return sched != null ? sched.peekVirtualNanoTime() : System.nanoTime();
    }

    private void enqueueScheduled(
            RunnableScheduledFuture<?> future,
            RewindScheduledFuture<?> core,
            long deadlineNs,
            boolean delayed) {
        boolean rejected = false;
        boolean terminatedNow = false;
        Throwable primary = null;
        lock.lock();
        try {
            if (shutdown) {
                rejected = true;
            } else {
                enqueueLocked(future, core, deadlineNs, delayed);
            }
        } catch (Throwable t) {
            primary = t;
            throw t;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                terminatedNow = checkTerminatedLocked();
                lock.unlock();
            }
            invokeTerminatedAfterUnlock(terminatedNow, primary);
        }
        if (rejected) {
            rejectTask(future);
        }
    }

    /** ScheduledThreadPoolExecutor shutdown policies (A2:TIME-10); JDK defaults. */
    private volatile boolean continuePeriodicAfterShutdown = false;
    private volatile boolean executeDelayedAfterShutdown = true;

    void setShutdownPolicies(boolean continuePeriodic, boolean executeDelayed) {
        List<Runnable> toCancel = null;
        boolean terminatedNow = false;
        lock.lock();
        try {
            this.continuePeriodicAfterShutdown = continuePeriodic;
            this.executeDelayedAfterShutdown = executeDelayed;
            if (shutdown) {
                toCancel = purgeForShutdownPoliciesLocked();
                notEmpty.signalAll();
                terminatedNow = checkTerminatedLocked();
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
        cancelAll(toCancel);
        invokeTerminatedAfterUnlock(terminatedNow, null);
    }

    /**
     * JDK ScheduledThreadPoolExecutor#canRunInCurrentRunState: may this (periodic or delayed) task still
     * run in the current run state?
     */
    private boolean canRunInCurrentRunStateLocked(RewindScheduledFuture<?> f) {
        if (!shutdown) {
            return true;
        }
        if (shutdownNow) {
            return false;
        }
        return f.periodic
                ? continuePeriodicAfterShutdown
                : (executeDelayedAfterShutdown || f.deadlineNs <= RewindHooks.nanoTime());
    }

    boolean canRunInCurrentRunState(RewindScheduledFuture<?> f) {
        if (!shutdown) {
            return true; // volatile fast path: no extra scheduling point while running normally
        }
        lock.lock();
        try {
            return canRunInCurrentRunStateLocked(f);
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    /** JDK ScheduledThreadPoolExecutor#onShutdown: drop queued tasks the shutdown policies no longer allow. */
    private List<Runnable> purgeForShutdownPoliciesLocked() {
        List<Runnable> toCancel = null;
        Iterator<QueueEntry> it = queue.iterator();
        while (it.hasNext()) {
            QueueEntry entry = it.next();
            RewindScheduledFuture<?> sf = entry.scheduledFuture;
            if (sf != null) {
                boolean scheduled = sf.periodic || owner != null;
                if (entry.isCancelledFast() || (scheduled && !canRunInCurrentRunStateLocked(sf))) {
                    entry.resolveTimer();
                    it.remove();
                    if (toCancel == null) {
                        toCancel = new ArrayList<>();
                    }
                    toCancel.add(entry.task);
                    if (entry.task != sf) {
                        toCancel.add(sf);
                    }
                }
            }
        }
        return toCancel;
    }

    private static void cancelAll(List<Runnable> toCancel) {
        if (toCancel != null) {
            for (Runnable r : toCancel) {
                if (r instanceof Future<?>) {
                    ((Future<?>) r).cancel(false);
                }
            }
        }
    }

    /**
     * Re-queues a periodic task after a run. Returns {@code false} when it must not run again (cancelled,
     * session over, or shut down without the continue-periodic policy); the caller then cancels it so the
     * future always settles (A2:TIME-09).
     */
    private boolean requeuePeriodic(RewindScheduledFuture<?> future, long nextDeadlineNs) {
        boolean terminatedNow = false;
        Throwable primary = null;
        lock.lock();
        try {
            RunnableScheduledFuture<?> qt = future.queuedTask();
            if (future.isCancelled() || (qt != future && qt.isCancelled())
                    || !RewindScheduler.isActive() || !canRunInCurrentRunStateLocked(future)) {
                return false;
            }
            RewindScheduler sched = RewindScheduler.current();
            boolean delayed = sched != null && nextDeadlineNs > sched.peekVirtualNanoTime();
            enqueueLocked(qt, future, nextDeadlineNs, delayed);
            return true;
        } catch (Throwable t) {
            primary = t;
            throw t;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                terminatedNow = checkTerminatedLocked();
                lock.unlock();
            }
            invokeTerminatedAfterUnlock(terminatedNow, primary);
        }
    }

    static final class QueueEntry implements Comparable<QueueEntry> {
        final Runnable task;
        final RewindScheduledFuture<?> scheduledFuture;
        final long deadlineNs;
        final long seq;
        final boolean countedTimer;
        boolean timerResolved;
        RewindScheduler.ScopedHb submitHb;

        QueueEntry(
                Runnable task,
                RewindScheduledFuture<?> scheduledFuture,
                long deadlineNs,
                long seq,
                boolean countedTimer) {
            this.task = task;
            this.scheduledFuture = scheduledFuture;
            this.deadlineNs = deadlineNs;
            this.seq = seq;
            this.countedTimer = countedTimer;
        }

        boolean isCancelledFast() {
            if (scheduledFuture != null && scheduledFuture.isCancelledFast()) {
                return true;
            }
            return task instanceof Future<?> && ((Future<?>) task).isCancelled();
        }

        void resolveTimer() {
            if (countedTimer && !timerResolved) {
                timerResolved = true;
                RewindScheduler sched = RewindScheduler.current();
                if (sched != null) {
                    sched.adjustPendingVirtualTimers(-1);
                }
            }
        }

        @Override
        public int compareTo(QueueEntry other) {
            int c = Long.compare(this.deadlineNs, other.deadlineNs);
            return c != 0 ? c : Long.compare(this.seq, other.seq);
        }
    }

    static void clearCurrentThreadInterruptWithoutHb() {
        if (RewindScheduler.isActive()) {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null) {
                sched.clearCurrentThreadInterruptWithoutHb();
                return;
            }
        }
        Thread.interrupted();
    }

    private static final class RewindScheduledFuture<V> implements RunnableScheduledFuture<V>, RewindCooperativeFuture {
        private static final int NEW = 0;
        private static final int NORMAL = 1;
        private static final int EXCEPTIONAL = 2;
        private static final int CANCELLED = 3;
        private static final int INTERRUPTING = 4;
        private static final int INTERRUPTED = 5;

        private final RewindExecutor owner;
        private Callable<V> callable;
        private volatile long deadlineNs;
        private final long periodNs;
        private final boolean periodic;
        private final boolean propagateUncaught;
        private final boolean timerFixedDelayFromStart;
        // A2:JMM-11: the task's completion clock (doneHb) is acquired by a get() that returns its value or
        // throws ExecutionException; isDone()/cancel/timeouts create no edge.
        private final RewindReentrantLock lock = new RewindReentrantLock(false, true, false);
        private final Condition doneCond = lock.newCondition();
        private final Condition interruptDoneCond = lock.newCondition();
        private volatile int state = NEW;
        private Thread runner = null;
        private Thread interruptTarget = null;
        private V value;
        private Throwable error;
        private final RewindScheduler.SessionHb doneHb = new RewindScheduler.SessionHb();
        private volatile RunnableScheduledFuture<V> queuedTask;

        RewindScheduledFuture(
                RewindExecutor owner,
                Callable<V> callable,
                long deadlineNs,
                long periodNs) {
            this(owner, callable, deadlineNs, periodNs, false, false);
        }

        RewindScheduledFuture(
                RewindExecutor owner,
                Callable<V> callable,
                long deadlineNs,
                long periodNs,
                boolean propagateUncaught,
                boolean timerFixedDelayFromStart) {
            this.owner = owner;
            this.callable = callable;
            this.deadlineNs = deadlineNs;
            this.periodNs = periodNs;
            this.periodic = periodNs != 0L;
            this.propagateUncaught = propagateUncaught;
            this.timerFixedDelayFromStart = timerFixedDelayFromStart;
        }

        private void clearPayloadIfTerminalLocked() {
            if (runner == null && state != NEW && state != INTERRUPTING) {
                callable = null;
                queuedTask = null;
            }
        }

        void setQueuedTask(RunnableScheduledFuture<V> queuedTask) {
            this.queuedTask = queuedTask;
        }

        RunnableScheduledFuture<V> queuedTask() {
            RunnableScheduledFuture<V> qt = queuedTask;
            return qt != null ? qt : this;
        }

        boolean isCancelledFast() {
            return state >= CANCELLED;
        }

        private void clearRunnerIfCurrent(Thread self) {
            lock.lock();
            try {
                if (runner == self) {
                    runner = null;
                }
                clearPayloadIfTerminalLocked();
            } finally {
                if (lock.isHeldByCurrentThread()) {
                    lock.unlock();
                }
            }
        }

        private void handlePossibleCancellationInterrupt(Thread self) {
            boolean clearInterrupt = false;
            lock.lock();
            try {
                if (runner == self) {
                    runner = null;
                }
                while (state == INTERRUPTING && interruptTarget == self) {
                    interruptDoneCond.awaitUninterruptibly();
                }
                if (state >= CANCELLED && interruptTarget == self) {
                    clearInterrupt = true;
                }
                clearPayloadIfTerminalLocked();
            } finally {
                if (lock.isHeldByCurrentThread()) {
                    lock.unlock();
                }
            }
            if (clearInterrupt) {
                // Prevent cancellation interrupt from leaking to the next task on this worker thread.
                clearCurrentThreadInterruptWithoutHb();
            }
        }

        void mergeCompletionHb() {
            int s = state;
            if (s == NORMAL || s == EXCEPTIONAL) {
                doneHb.mergeIntoCurrent();
            }
        }

        private void cancelQueuedAndSelf() {
            RunnableScheduledFuture<V> qt = queuedTask;
            if (qt != null && qt != this) {
                try {
                    qt.cancel(false);
                } finally {
                    cancel(false);
                }
            } else {
                cancel(false);
            }
        }

        @Override
        public void run() {
            Thread self = Thread.currentThread();
            lock.lock();
            try {
                if (state != NEW || runner != null) return;
                runner = self;
            } finally {
                if (lock.isHeldByCurrentThread()) {
                    lock.unlock();
                }
            }
            boolean aborted = false;
            try {
                if (isCancelled()) return;
                if ((periodic || owner.owner != null) && !owner.canRunInCurrentRunState(this)) {
                    // dequeued after a shutdown that no longer allows it (JDK ScheduledFutureTask#run)
                    cancelQueuedAndSelf();
                    clearRunnerIfCurrent(self);
                    return;
                }
                Callable<V> taskCallable = this.callable;
                if (taskCallable == null) {
                    clearRunnerIfCurrent(self);
                    return;
                }
                long firingTimeNs = (periodic && timerFixedDelayFromStart) ? peekCurrentNanoTime() : 0L;
                V res = taskCallable.call();
                if (periodic) {
                    clearRunnerIfCurrent(self);
                    if (state == NEW) {
                        long nextDeadline;
                        if (periodNs > 0L) {
                            nextDeadline = RewindScheduler.satAdd(deadlineNs, periodNs);
                        } else if (timerFixedDelayFromStart) {
                            nextDeadline = RewindScheduler.satAdd(firingTimeNs, -periodNs);
                        } else {
                            nextDeadline = RewindScheduler.satAdd(RewindHooks.nanoTime(), -periodNs);
                        }
                        deadlineNs = nextDeadline;
                        if (!owner.requeuePeriodic(this, nextDeadline)) {
                            // A2:TIME-09: shut down while running: settle the future (JDK reExecutePeriodic)
                            cancelQueuedAndSelf();
                        }
                    }
                    return;
                }
                lock.lock();
                try {
                    if (runner == self) {
                        runner = null;
                    }
                    if (state == NEW) {
                        value = res;
                        doneHb.replace();
                        state = NORMAL;
                        doneCond.signalAll();
                    }
                    clearPayloadIfTerminalLocked();
                } finally {
                    if (lock.isHeldByCurrentThread()) {
                        lock.unlock();
                    }
                }
            } catch (Throwable t) {
                if (t instanceof RewindAbortError) {
                    aborted = true;
                    clearRunnerIfCurrent(self);
                    throw (RewindAbortError) t;
                }
                lock.lock();
                try {
                    if (runner == self) {
                        runner = null;
                    }
                    if (state == NEW) {
                        error = t;
                        doneHb.replace();
                        state = EXCEPTIONAL;
                        doneCond.signalAll();
                    }
                    clearPayloadIfTerminalLocked();
                } finally {
                    if (lock.isHeldByCurrentThread()) {
                        lock.unlock();
                    }
                }
                if (propagateUncaught) {
                    if (t instanceof RuntimeException) {
                        throw (RuntimeException) t;
                    }
                    if (t instanceof Error) {
                        throw (Error) t;
                    }
                    throw new RuntimeException(t);
                }
            } finally {
                if (!aborted) {
                    handlePossibleCancellationInterrupt(self);
                } else {
                    clearRunnerIfCurrent(self);
                }
            }
        }

        @Override
        public boolean isPeriodic() {
            return periodic;
        }

        @Override
        public long getDelay(TimeUnit unit) {
            return unit.convert(deadlineNs - RewindHooks.nanoTime(), TimeUnit.NANOSECONDS);
        }

        @Override
        public int compareTo(Delayed o) {
            if (o instanceof RewindScheduledFuture<?>) {
                return Long.compare(this.deadlineNs, ((RewindScheduledFuture<?>) o).deadlineNs);
            }
            return Long.compare(getDelay(TimeUnit.NANOSECONDS), o.getDelay(TimeUnit.NANOSECONDS));
        }

        @Override
        public boolean cancel(boolean mayInterruptIfRunning) {
            Thread toInterrupt = null;
            lock.lock();
            try {
                if (state != NEW) return false;
                if (mayInterruptIfRunning) {
                    toInterrupt = runner;
                    if (toInterrupt != null) {
                        interruptTarget = toInterrupt;
                        state = INTERRUPTING;
                    } else {
                        state = INTERRUPTED;
                    }
                } else {
                    state = CANCELLED;
                }
                clearPayloadIfTerminalLocked();
                doneCond.signalAll();
            } finally {
                if (lock.isHeldByCurrentThread()) {
                    lock.unlock();
                }
            }
            if (toInterrupt != null) {
                try {
                    RewindHooks.threadInterrupt(toInterrupt);
                } finally {
                    lock.lock();
                    try {
                        state = INTERRUPTED;
                        clearPayloadIfTerminalLocked();
                        interruptDoneCond.signalAll();
                    } finally {
                        if (lock.isHeldByCurrentThread()) {
                            lock.unlock();
                        }
                    }
                }
            }
            owner.onFutureCancelled(this);
            return true;
        }

        @Override
        public boolean isCancelled() {
            lock.lock();
            try {
                return state >= CANCELLED;
            } finally {
                if (lock.isHeldByCurrentThread()) {
                    lock.unlock();
                }
            }
        }

        @Override
        public boolean isDone() {
            lock.lock();
            try {
                return state != NEW;
            } finally {
                if (lock.isHeldByCurrentThread()) {
                    lock.unlock();
                }
            }
        }

        @Override
        public V get() throws InterruptedException, ExecutionException {
            lock.lock();
            try {
                while (state == NEW) {
                    doneCond.await();
                }
                if (state >= CANCELLED) throw new CancellationException();
                doneHb.mergeIntoCurrent();
                if (error != null) throw new ExecutionException(error);
                return value;
            } finally {
                if (lock.isHeldByCurrentThread()) {
                    lock.unlock();
                }
            }
        }

        @Override
        public V get(long timeout, TimeUnit unit) throws InterruptedException, ExecutionException, TimeoutException {
            long nanos = unit.toNanos(timeout);
            lock.lock();
            try {
                while (state == NEW) {
                    if (nanos <= 0L) throw new TimeoutException();
                    nanos = doneCond.awaitNanos(nanos);
                }
                if (state >= CANCELLED) throw new CancellationException();
                doneHb.mergeIntoCurrent();
                if (error != null) throw new ExecutionException(error);
                return value;
            } finally {
                if (lock.isHeldByCurrentThread()) {
                    lock.unlock();
                }
            }
        }
    }
}
