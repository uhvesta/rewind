package dev.rewind.rt;

import java.util.ArrayList;
import java.util.List;
import java.util.Objects;
import java.util.concurrent.CancellationException;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.CompletionStage;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Executor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import java.util.concurrent.locks.Condition;
import java.util.function.BiConsumer;
import java.util.function.BiFunction;
import java.util.function.Consumer;
import java.util.function.Function;

/**
 * Cooperative CompletableFuture subclass whose blocking get/join methods wait
 * on RewindReentrantLock/Condition instead of OS-level LockSupport.park(), and
 * whose sibling completion callbacks and combinators execute deterministically
 * under RewindScheduler.
 */
public class RewindCompletableFuture<T> extends CompletableFuture<T> {
    private final RewindReentrantLock lock = new RewindReentrantLock(false, true);
    private final Condition doneCond = lock.newCondition();
    private final AtomicBoolean signalAttached = new AtomicBoolean(false);
    private boolean attaching = false;
    private List<Runnable> pendingCallbacks;
    private volatile boolean hasPendingCallbacks;
    private volatile Throwable recordedEx;

    public RewindCompletableFuture() {
        if (getClass() == RewindCompletableFuture.class) {
            signalAttached.set(true);
            attaching = true;
            try {
                super.whenComplete((v, ex) -> {
                    this.recordedEx = ex;
                    signalDone();
                });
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
                super.whenComplete((v, ex) -> {
                    this.recordedEx = ex;
                    signalDone();
                });
            } catch (Throwable ignored) {
                // Subclass may forbid newIncompleteFuture(); explicit completion overrides still call signalDone().
            }
        }
    }

    private void signalDone() {
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && sched.isAborted()) {
            return;
        }
        boolean active = sched != null && RewindScheduler.isActive();
        if (!active && !hasPendingCallbacks) {
            return;
        }
        List<Runnable> toRun = null;
        lock.lock();
        try {
            if (active) {
                doneCond.signalAll();
            }
            if (pendingCallbacks != null && !pendingCallbacks.isEmpty()) {
                toRun = pendingCallbacks;
                pendingCallbacks = null;
                hasPendingCallbacks = false;
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
        if (toRun != null) {
            if (toRun.size() > 1 && active) {
                sched.shuffleCompletionCallbacks(toRun);
            }
            for (int i = 0; i < toRun.size(); i++) {
                toRun.get(i).run();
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
            this.recordedEx = ex;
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
        this.recordedEx = null;
        super.obtrudeValue(value);
        signalDone();
    }

    @Override
    public void obtrudeException(Throwable ex) {
        this.recordedEx = ex;
        super.obtrudeException(ex);
        signalDone();
    }

    private boolean shouldInterceptStage() {
        return !attaching && RewindScheduler.isActive() && !isDone();
    }

    private <U> CompletableFuture<U> enqueueCallback(Function<CompletableFuture<U>, Runnable> actionFactory) {
        CompletableFuture<U> child = newIncompleteFuture();
        Runnable action = actionFactory.apply(child);
        lock.lock();
        try {
            if (isDone()) {
                return null;
            }
            if (pendingCallbacks == null) {
                pendingCallbacks = new ArrayList<>();
            }
            pendingCallbacks.add(action);
            hasPendingCallbacks = true;
            return child;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    private static Throwable wrapCompletionException(Throwable t) {
        return (t instanceof CompletionException) ? t : new CompletionException(t);
    }

    private Throwable readExceptionOutcome() {
        Throwable ex = this.recordedEx;
        if (ex != null) {
            return ex;
        }
        try {
            this.join();
            return null;
        } catch (CancellationException ce) {
            return ce;
        } catch (CompletionException ce) {
            return ce.getCause() != null ? ce.getCause() : ce;
        }
    }

    private static void runWithExecutor(CompletableFuture<?> child, Executor executor, Runnable task) {
        if (executor == null) {
            task.run();
            return;
        }
        try {
            executor.execute(task);
        } catch (RewindAbortError err) {
            child.completeExceptionally(err);
            throw err;
        } catch (Throwable t) {
            child.completeExceptionally(wrapCompletionException(t));
        }
    }

    private <U> void completeApply(
            CompletableFuture<U> child, Function<? super T, ? extends U> fn, Executor executor) {
        if (isCompletedExceptionally()) {
            child.completeExceptionally(wrapCompletionException(readExceptionOutcome()));
            return;
        }
        final T val = getNow(null);
        runWithExecutor(child, executor, () -> {
            try {
                child.complete(fn.apply(val));
            } catch (RewindAbortError err) {
                child.completeExceptionally(err);
                throw err;
            } catch (Throwable t) {
                child.completeExceptionally(wrapCompletionException(t));
            }
        });
    }

    private void completeAccept(
            CompletableFuture<Void> child, Consumer<? super T> action, Executor executor) {
        if (isCompletedExceptionally()) {
            child.completeExceptionally(wrapCompletionException(readExceptionOutcome()));
            return;
        }
        final T val = getNow(null);
        runWithExecutor(child, executor, () -> {
            try {
                action.accept(val);
                child.complete(null);
            } catch (RewindAbortError err) {
                child.completeExceptionally(err);
                throw err;
            } catch (Throwable t) {
                child.completeExceptionally(wrapCompletionException(t));
            }
        });
    }

    private void completeRun(CompletableFuture<Void> child, Runnable action, Executor executor) {
        if (isCompletedExceptionally()) {
            child.completeExceptionally(wrapCompletionException(readExceptionOutcome()));
            return;
        }
        runWithExecutor(child, executor, () -> {
            try {
                action.run();
                child.complete(null);
            } catch (RewindAbortError err) {
                child.completeExceptionally(err);
                throw err;
            } catch (Throwable t) {
                child.completeExceptionally(wrapCompletionException(t));
            }
        });
    }

    private void completeWhenComplete(
            CompletableFuture<T> child, BiConsumer<? super T, ? super Throwable> action, Executor executor) {
        final boolean failed = isCompletedExceptionally();
        final Throwable rawEx = failed ? readExceptionOutcome() : null;
        final T val = failed ? null : getNow(null);
        runWithExecutor(child, executor, () -> {
            try {
                action.accept(val, rawEx);
                if (failed) {
                    child.completeExceptionally(wrapCompletionException(rawEx));
                } else {
                    child.complete(val);
                }
            } catch (RewindAbortError err) {
                child.completeExceptionally(err);
                throw err;
            } catch (Throwable t) {
                child.completeExceptionally(wrapCompletionException(failed ? rawEx : t));
            }
        });
    }

    private <U> void completeHandle(
            CompletableFuture<U> child, BiFunction<? super T, Throwable, ? extends U> fn, Executor executor) {
        final boolean failed = isCompletedExceptionally();
        final Throwable rawEx = failed ? readExceptionOutcome() : null;
        final T val = failed ? null : getNow(null);
        runWithExecutor(child, executor, () -> {
            try {
                child.complete(fn.apply(val, rawEx));
            } catch (RewindAbortError err) {
                child.completeExceptionally(err);
                throw err;
            } catch (Throwable t) {
                child.completeExceptionally(wrapCompletionException(t));
            }
        });
    }

    private <U> void completeCompose(
            CompletableFuture<U> child,
            Function<? super T, ? extends CompletionStage<U>> fn,
            Executor executor) {
        if (isCompletedExceptionally()) {
            child.completeExceptionally(wrapCompletionException(readExceptionOutcome()));
            return;
        }
        final T val = getNow(null);
        runWithExecutor(child, executor, () -> {
            try {
                CompletionStage<U> stage = fn.apply(val);
                if (stage == null) {
                    child.completeExceptionally(new CompletionException(new NullPointerException()));
                    return;
                }
                CompletableFuture<U> dep = stage.toCompletableFuture();
                dep.whenComplete((u, ex) -> {
                    if (ex != null) {
                        child.completeExceptionally(wrapCompletionException(ex));
                    } else {
                        child.complete(u);
                    }
                });
            } catch (RewindAbortError err) {
                child.completeExceptionally(err);
                throw err;
            } catch (Throwable t) {
                child.completeExceptionally(wrapCompletionException(t));
            }
        });
    }

    @Override
    public <U> CompletableFuture<U> thenApply(Function<? super T, ? extends U> fn) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(fn);
            CompletableFuture<U> child = enqueueCallback(c -> () -> completeApply(c, fn, null));
            if (child != null) {
                return child;
            }
        }
        return super.thenApply(fn);
    }

    @Override
    public <U> CompletableFuture<U> thenApplyAsync(Function<? super T, ? extends U> fn) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(fn);
            return thenApplyAsync(fn, defaultExecutor());
        }
        return super.thenApplyAsync(fn);
    }

    @Override
    public <U> CompletableFuture<U> thenApplyAsync(Function<? super T, ? extends U> fn, Executor executor) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(fn);
            Objects.requireNonNull(executor);
            CompletableFuture<U> child = enqueueCallback(c -> () -> completeApply(c, fn, executor));
            if (child != null) {
                return child;
            }
        }
        return super.thenApplyAsync(fn, executor);
    }

    @Override
    public CompletableFuture<Void> thenAccept(Consumer<? super T> action) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(action);
            CompletableFuture<Void> child = enqueueCallback(c -> () -> completeAccept(c, action, null));
            if (child != null) {
                return child;
            }
        }
        return super.thenAccept(action);
    }

    @Override
    public CompletableFuture<Void> thenAcceptAsync(Consumer<? super T> action) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(action);
            return thenAcceptAsync(action, defaultExecutor());
        }
        return super.thenAcceptAsync(action);
    }

    @Override
    public CompletableFuture<Void> thenAcceptAsync(Consumer<? super T> action, Executor executor) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(action);
            Objects.requireNonNull(executor);
            CompletableFuture<Void> child = enqueueCallback(c -> () -> completeAccept(c, action, executor));
            if (child != null) {
                return child;
            }
        }
        return super.thenAcceptAsync(action, executor);
    }

    @Override
    public CompletableFuture<Void> thenRun(Runnable action) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(action);
            CompletableFuture<Void> child = enqueueCallback(c -> () -> completeRun(c, action, null));
            if (child != null) {
                return child;
            }
        }
        return super.thenRun(action);
    }

    @Override
    public CompletableFuture<Void> thenRunAsync(Runnable action) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(action);
            return thenRunAsync(action, defaultExecutor());
        }
        return super.thenRunAsync(action);
    }

    @Override
    public CompletableFuture<Void> thenRunAsync(Runnable action, Executor executor) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(action);
            Objects.requireNonNull(executor);
            CompletableFuture<Void> child = enqueueCallback(c -> () -> completeRun(c, action, executor));
            if (child != null) {
                return child;
            }
        }
        return super.thenRunAsync(action, executor);
    }

    @Override
    public CompletableFuture<T> whenComplete(BiConsumer<? super T, ? super Throwable> action) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(action);
            CompletableFuture<T> child = enqueueCallback(c -> () -> completeWhenComplete(c, action, null));
            if (child != null) {
                return child;
            }
        }
        return super.whenComplete(action);
    }

    @Override
    public CompletableFuture<T> whenCompleteAsync(BiConsumer<? super T, ? super Throwable> action) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(action);
            return whenCompleteAsync(action, defaultExecutor());
        }
        return super.whenCompleteAsync(action);
    }

    @Override
    public CompletableFuture<T> whenCompleteAsync(
            BiConsumer<? super T, ? super Throwable> action, Executor executor) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(action);
            Objects.requireNonNull(executor);
            CompletableFuture<T> child = enqueueCallback(c -> () -> completeWhenComplete(c, action, executor));
            if (child != null) {
                return child;
            }
        }
        return super.whenCompleteAsync(action, executor);
    }

    @Override
    public <U> CompletableFuture<U> handle(BiFunction<? super T, Throwable, ? extends U> fn) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(fn);
            CompletableFuture<U> child = enqueueCallback(c -> () -> completeHandle(c, fn, null));
            if (child != null) {
                return child;
            }
        }
        return super.handle(fn);
    }

    @Override
    public <U> CompletableFuture<U> handleAsync(BiFunction<? super T, Throwable, ? extends U> fn) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(fn);
            return handleAsync(fn, defaultExecutor());
        }
        return super.handleAsync(fn);
    }

    @Override
    public <U> CompletableFuture<U> handleAsync(
            BiFunction<? super T, Throwable, ? extends U> fn, Executor executor) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(fn);
            Objects.requireNonNull(executor);
            CompletableFuture<U> child = enqueueCallback(c -> () -> completeHandle(c, fn, executor));
            if (child != null) {
                return child;
            }
        }
        return super.handleAsync(fn, executor);
    }

    @Override
    public <U> CompletableFuture<U> thenCompose(Function<? super T, ? extends CompletionStage<U>> fn) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(fn);
            CompletableFuture<U> child = enqueueCallback(c -> () -> completeCompose(c, fn, null));
            if (child != null) {
                return child;
            }
        }
        return super.thenCompose(fn);
    }

    @Override
    public <U> CompletableFuture<U> thenComposeAsync(Function<? super T, ? extends CompletionStage<U>> fn) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(fn);
            return thenComposeAsync(fn, defaultExecutor());
        }
        return super.thenComposeAsync(fn);
    }

    @Override
    public <U> CompletableFuture<U> thenComposeAsync(
            Function<? super T, ? extends CompletionStage<U>> fn, Executor executor) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(fn);
            Objects.requireNonNull(executor);
            CompletableFuture<U> child = enqueueCallback(c -> () -> completeCompose(c, fn, executor));
            if (child != null) {
                return child;
            }
        }
        return super.thenComposeAsync(fn, executor);
    }

    /**
     * Deterministic replacement for {@link CompletableFuture#anyOf(CompletableFuture[])}.
     * When multiple input futures are already complete, picks a winner deterministically
     * using {@link RewindScheduler#nextCompletionIntBound(int)}; otherwise registers
     * listeners in a deterministically shuffled order.
     */
    public static CompletableFuture<Object> anyOfDeterministic(CompletableFuture<?>... cfs) {
        if (cfs == null) {
            throw new NullPointerException();
        }
        for (CompletableFuture<?> cf : cfs) {
            if (cf == null) {
                throw new NullPointerException();
            }
        }
        if (cfs.length == 0) {
            return new RewindCompletableFuture<>();
        }
        RewindCompletableFuture<Object> result = new RewindCompletableFuture<>();
        RewindScheduler sched = RewindScheduler.current();
        boolean active = sched != null && RewindScheduler.isActive();

        List<Integer> doneIndices = null;
        for (int i = 0; i < cfs.length; i++) {
            if (cfs[i].isDone()) {
                if (doneIndices == null) {
                    doneIndices = new ArrayList<>();
                }
                doneIndices.add(i);
            }
        }
        if (doneIndices != null) {
            int chosenPos = 0;
            if (doneIndices.size() > 1 && active) {
                chosenPos = sched.nextCompletionIntBound(doneIndices.size());
            }
            completeFromFuture(result, cfs[doneIndices.get(chosenPos)]);
            return result;
        }

        List<Runnable> registrations = new ArrayList<>(cfs.length);
        for (int i = 0; i < cfs.length; i++) {
            final CompletableFuture<?> cf = cfs[i];
            registrations.add(() -> cf.whenComplete((v, ex) -> {
                if (ex != null) {
                    if (!result.isDone()) {
                        result.completeExceptionally(wrapCompletionException(ex));
                    }
                } else {
                    result.complete(v);
                }
            }));
        }
        if (registrations.size() > 1 && active) {
            sched.shuffleCompletionCallbacks(registrations);
        }
        for (int i = 0; i < registrations.size(); i++) {
            registrations.get(i).run();
        }
        return result;
    }

    private static void completeFromFuture(
            RewindCompletableFuture<Object> result, CompletableFuture<?> src) {
        if (src.isCompletedExceptionally()) {
            try {
                src.join();
            } catch (Throwable t) {
                result.completeExceptionally(wrapCompletionException(t));
            }
        } else {
            result.complete(src.getNow(null));
        }
    }

    /**
     * Cooperative replacement for {@link CompletableFuture#allOf(CompletableFuture[])}
     * returning a {@link RewindCompletableFuture}.
     */
    public static CompletableFuture<Void> allOfDeterministic(CompletableFuture<?>... cfs) {
        if (cfs == null) {
            throw new NullPointerException();
        }
        for (CompletableFuture<?> cf : cfs) {
            if (cf == null) {
                throw new NullPointerException();
            }
        }
        if (cfs.length == 0) {
            return CompletableFuture.completedFuture(null);
        }
        RewindCompletableFuture<Void> result = new RewindCompletableFuture<>();
        final AtomicInteger remaining = new AtomicInteger(cfs.length);
        final AtomicReference<Throwable> firstError = new AtomicReference<>();
        for (int i = 0; i < cfs.length; i++) {
            cfs[i].whenComplete((v, ex) -> {
                if (ex != null) {
                    firstError.compareAndSet(null, wrapCompletionException(ex));
                }
                if (remaining.decrementAndGet() == 0) {
                    Throwable err = firstError.get();
                    if (err != null) {
                        result.completeExceptionally(err);
                    } else {
                        result.complete(null);
                    }
                }
            });
        }
        return result;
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
