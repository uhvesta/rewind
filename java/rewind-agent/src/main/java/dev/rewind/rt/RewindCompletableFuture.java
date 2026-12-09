package dev.rewind.rt;

import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Executor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.locks.Condition;

/**
 * Cooperative CompletableFuture subclass whose blocking get/join methods wait
 * on RewindReentrantLock/Condition instead of OS-level LockSupport.park().
 */
public class RewindCompletableFuture<T> extends CompletableFuture<T> {
    private final RewindReentrantLock lock = new RewindReentrantLock(false, true);
    private final Condition doneCond = lock.newCondition();
    private final AtomicBoolean signalAttached = new AtomicBoolean(false);
    private boolean attaching = false;

    public RewindCompletableFuture() {
        if (getClass() == RewindCompletableFuture.class) {
            signalAttached.set(true);
            attaching = true;
            try {
                super.whenComplete((v, ex) -> signalDone());
            } finally {
                attaching = false;
            }
        }
    }

    private RewindCompletableFuture(boolean ignored) {
        signalAttached.set(true);
    }

    private void ensureSignalAttached() {
        if (signalAttached.compareAndSet(false, true)) {
            try {
                super.whenComplete((v, ex) -> signalDone());
            } catch (Throwable ignored) {
                // Subclass may forbid newIncompleteFuture(); explicit completion overrides still call signalDone().
            }
        }
    }

    private void signalDone() {
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || !RewindScheduler.isActive() || sched.isAborted()) {
            return;
        }
        lock.lock();
        try {
            doneCond.signalAll();
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    @SuppressWarnings("unchecked")
    public <U> CompletableFuture<U> newIncompleteFuture() {
        if (attaching) {
            return (CompletableFuture<U>) new RewindCompletableFuture<Object>(false);
        }
        return new RewindCompletableFuture<>();
    }

    @Override
    public Executor defaultExecutor() {
        RewindExecutor pool = RewindHooks.commonPool();
        return pool != null ? pool : super.defaultExecutor();
    }

    @Override
    public boolean complete(T value) {
        boolean changed = super.complete(value);
        if (changed) {
            signalDone();
        }
        return changed;
    }

    @Override
    public boolean completeExceptionally(Throwable ex) {
        boolean changed = super.completeExceptionally(ex);
        if (changed) {
            signalDone();
        }
        return changed;
    }

    @Override
    public boolean cancel(boolean mayInterruptIfRunning) {
        boolean changed = super.cancel(mayInterruptIfRunning);
        if (changed) {
            signalDone();
        }
        return changed;
    }

    @Override
    public void obtrudeValue(T value) {
        super.obtrudeValue(value);
        signalDone();
    }

    @Override
    public void obtrudeException(Throwable ex) {
        super.obtrudeException(ex);
        signalDone();
    }

    @Override
    public T get() throws InterruptedException, ExecutionException {
        if (Thread.interrupted()) {
            throw new InterruptedException();
        }
        if (!isDone() && RewindScheduler.isActive()) {
            ensureSignalAttached();
            lock.lockInterruptibly();
            try {
                while (!isDone() && RewindScheduler.isActive()) {
                    doneCond.await();
                }
            } finally {
                if (lock.isHeldByCurrentThread()) {
                    lock.unlock();
                }
            }
        }
        return super.get();
    }

    @Override
    public T get(long timeout, TimeUnit unit)
            throws InterruptedException, ExecutionException, TimeoutException {
        if (Thread.interrupted()) {
            throw new InterruptedException();
        }
        if (!isDone() && RewindScheduler.isActive()) {
            ensureSignalAttached();
            long nanos = Math.max(0L, unit.toNanos(timeout));
            RewindScheduler sched = RewindScheduler.current();
            if (!isDone() && nanos > 0L && sched != null && sched.isTimeoutChaosEnabled()
                    && sched.shouldInjectTimeoutChaos("cf.await", "cf", "")) {
                throw new TimeoutException();
            }
            boolean timedOut = false;
            lock.lockInterruptibly();
            try {
                while (!isDone() && RewindScheduler.isActive()) {
                    if (nanos <= 0L) {
                        timedOut = true;
                        break;
                    }
                    nanos = doneCond.awaitNanos(nanos);
                }
            } finally {
                if (lock.isHeldByCurrentThread()) {
                    lock.unlock();
                }
            }
            if (timedOut && !isDone()) {
                throw new TimeoutException();
            }
        }
        return super.get(timeout, unit);
    }

    @Override
    public T join() {
        if (!isDone() && RewindScheduler.isActive()) {
            ensureSignalAttached();
            boolean interrupted = false;
            lock.lock();
            try {
                while (!isDone() && RewindScheduler.isActive()) {
                    try {
                        doneCond.await();
                    } catch (InterruptedException e) {
                        interrupted = true;
                    }
                }
            } finally {
                if (lock.isHeldByCurrentThread()) {
                    lock.unlock();
                }
                if (interrupted) {
                    Thread.currentThread().interrupt();
                }
            }
        }
        return super.join();
    }
}
