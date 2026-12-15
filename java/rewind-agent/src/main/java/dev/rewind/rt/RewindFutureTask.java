package dev.rewind.rt;

import java.util.Objects;
import java.util.concurrent.Callable;
import java.util.concurrent.CancellationException;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.RunnableFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.locks.Condition;

/**
 * Cooperative RunnableFuture implementation backed by RewindReentrantLock/Condition and an explicit
 * completion clock (A2:JMM-11) so submit/invokeAll/invokeAny never block on JDK LockSupport.park()
 * while holding the scheduler turn, and always publish completion HB immediately when the task body finishes.
 */
public class RewindFutureTask<V> implements RunnableFuture<V>, RewindCooperativeFuture {
    private static final int NEW = 0;
    private static final int NORMAL = 1;
    private static final int EXCEPTIONAL = 2;
    private static final int CANCELLED = 3;
    private static final int INTERRUPTING = 4;
    private static final int INTERRUPTED = 5;

    private final Callable<V> callable;
    // Bookkeeping lock only (A2:JMM-11): completion ordering travels explicitly on doneHb.
    private final RewindReentrantLock lock = new RewindReentrantLock(false, true, false);
    private final Condition doneCond = lock.newCondition();
    private final Condition interruptDoneCond = lock.newCondition();
    private volatile int state = NEW;
    private Thread runner = null;
    private Thread interruptTarget = null;
    private V value;
    private Throwable error;
    private final RewindScheduler.SessionHb doneHb = new RewindScheduler.SessionHb();

    public RewindFutureTask(Callable<V> callable) {
        this.callable = Objects.requireNonNull(callable);
    }

    public RewindFutureTask(final Runnable runnable, final V result) {
        Objects.requireNonNull(runnable);
        this.callable = new Callable<V>() {
            @Override
            public V call() {
                runnable.run();
                return result;
            }
        };
    }

    protected void done() {
    }

    void mergeCompletionHb() {
        int s = state;
        if (s == NORMAL || s == EXCEPTIONAL) {
            doneHb.mergeIntoCurrent();
        }
    }

    private void clearRunnerIfCurrent(Thread self) {
        lock.lock();
        try {
            if (runner == self) {
                runner = null;
            }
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
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
        if (clearInterrupt) {
            RewindExecutor.clearCurrentThreadInterruptWithoutHb();
        }
    }

    @Override
    public void run() {
        Thread self = Thread.currentThread();
        lock.lock();
        try {
            if (state != NEW || runner != null) {
                return;
            }
            runner = self;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
        boolean aborted = false;
        boolean transitioned = false;
        try {
            if (isCancelled()) {
                return;
            }
            V res = callable.call();
            lock.lock();
            try {
                if (runner == self) {
                    runner = null;
                }
                if (state == NEW) {
                    value = res;
                    // Z-JVM-06: publish completion HB immediately when task body finishes,
                    // before marking done and before done()/afterExecute() execute.
                    doneHb.replace();
                    state = NORMAL;
                    doneCond.signalAll();
                    transitioned = true;
                }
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
                    transitioned = true;
                }
            } finally {
                if (lock.isHeldByCurrentThread()) {
                    lock.unlock();
                }
            }
        } finally {
            if (!aborted) {
                handlePossibleCancellationInterrupt(self);
                if (transitioned) {
                    done();
                }
            } else {
                clearRunnerIfCurrent(self);
            }
        }
    }

    @Override
    public boolean cancel(boolean mayInterruptIfRunning) {
        Thread toInterrupt = null;
        lock.lock();
        try {
            if (state != NEW) {
                return false;
            }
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
                    interruptDoneCond.signalAll();
                } finally {
                    if (lock.isHeldByCurrentThread()) {
                        lock.unlock();
                    }
                }
            }
        }
        done();
        return true;
    }

    @Override
    public boolean isCancelled() {
        return state >= CANCELLED;
    }

    @Override
    public boolean isDone() {
        return state != NEW;
    }

    @Override
    public V get() throws InterruptedException, ExecutionException {
        if (state == NEW && RewindHooks.threadInterrupted()) {
            throw new InterruptedException();
        }
        lock.lock();
        try {
            while (state == NEW) {
                doneCond.await();
            }
            if (state >= CANCELLED) {
                throw new CancellationException();
            }
            doneHb.mergeIntoCurrent();
            if (error != null) {
                throw new ExecutionException(error);
            }
            return value;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public V get(long timeout, TimeUnit unit)
            throws InterruptedException, ExecutionException, TimeoutException {
        if (unit == null) {
            throw new NullPointerException();
        }
        long nanos = unit.toNanos(timeout);
        if (state == NEW && RewindHooks.threadInterrupted()) {
            throw new InterruptedException();
        }
        lock.lock();
        try {
            while (state == NEW) {
                if (nanos <= 0L) {
                    throw new TimeoutException();
                }
                nanos = doneCond.awaitNanos(nanos);
            }
            if (state >= CANCELLED) {
                throw new CancellationException();
            }
            doneHb.mergeIntoCurrent();
            if (error != null) {
                throw new ExecutionException(error);
            }
            return value;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }
}
