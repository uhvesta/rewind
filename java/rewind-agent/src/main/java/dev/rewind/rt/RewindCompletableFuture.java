package dev.rewind.rt;

import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Deque;
import java.util.List;
import java.util.Objects;
import java.util.concurrent.CancellationException;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.CompletionStage;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Executor;
import java.util.concurrent.ScheduledFuture;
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
    // Bookkeeping lock only (A2:JMM-11): it must not order threads. The JDK's edges are explicit below:
    // completionHb (completion -> readers and dependents), the registration clock captured in
    // onCompleteInternal (registrant -> dependent action), and per-input clocks in fan-in stages.
    private final RewindReentrantLock lock = new RewindReentrantLock(false, true, false);
    private final Condition doneCond = lock.newCondition();
    private final Object callbackLock = new Object();
    private final AtomicBoolean signalAttached = new AtomicBoolean(false);
    private boolean attaching = false;
    private CallbackEntry pendingCallbacksHead;
    private CallbackEntry pendingCallbacksTail;
    private int pendingCallbacksCount;
    private volatile boolean hasPendingCallbacks;
    private volatile Runnable internalCleanup;
    private List<ScheduledFuture<?>> timeoutFutures;
    private volatile boolean hasTimeoutFutures;
    private volatile Throwable recordedEx;
    private volatile String chainId;
    private volatile String completeTid;
    private final AtomicBoolean completeEmitted = new AtomicBoolean(false);

    private static final ThreadLocal<TrampolineFrame> TRAMPOLINE = new ThreadLocal<TrampolineFrame>();

    private static final class TrampolineFrame {
        final Deque<Runnable> queue = new ArrayDeque<Runnable>();
        boolean draining = false;
        int userDepth = 0;
    }

    private static TrampolineFrame enterUserCallback() {
        TrampolineFrame frame = TRAMPOLINE.get();
        if (frame != null) {
            frame.userDepth++;
        }
        return frame;
    }

    private static void exitUserCallback(TrampolineFrame frame) {
        if (frame != null && frame.userDepth > 0) {
            frame.userDepth--;
        }
    }

    private static void dispatchCallbacks(List<Runnable> toRun) {
        TrampolineFrame current = TRAMPOLINE.get();
        if (current != null && current.draining && current.userDepth == 0) {
            for (int i = toRun.size() - 1; i >= 0; i--) {
                current.queue.addFirst(toRun.get(i));
            }
            return;
        }
        TrampolineFrame frame = new TrampolineFrame();
        frame.draining = true;
        for (int i = toRun.size() - 1; i >= 0; i--) {
            frame.queue.addFirst(toRun.get(i));
        }
        TRAMPOLINE.set(frame);
        try {
            while (!frame.queue.isEmpty()) {
                Runnable cb = frame.queue.pollFirst();
                cb.run();
            }
        } finally {
            frame.draining = false;
            frame.queue.clear();
            if (current != null) {
                TRAMPOLINE.set(current);
            } else {
                TRAMPOLINE.remove();
            }
        }
    }

    private static final class CallbackMeta {
        final String chainId;
        final String regLoc;
        final String regTid;
        final RewindCompletableFuture<?> source;

        CallbackMeta(String chainId, String regLoc, String regTid, RewindCompletableFuture<?> source) {
            this.chainId = chainId != null ? chainId : "";
            this.regLoc = regLoc != null ? regLoc : "";
            this.regTid = regTid != null ? regTid : "";
            this.source = source;
        }
    }

    @FunctionalInterface
    private interface ThrowingRunnable {
        void run() throws Throwable;
    }

    @FunctionalInterface
    private interface BothRunner<A, B, V> {
        void run(CompletableFuture<V> child, A a, B b) throws Throwable;
    }

    @FunctionalInterface
    private interface EitherRunner<A, V> {
        void run(CompletableFuture<V> child, A val) throws Throwable;
    }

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

    private String getOrAssignChainId(RewindScheduler sched) {
        String existing = this.chainId;
        if (existing != null) {
            return existing;
        }
        if (sched == null) {
            return "";
        }
        lock.lock();
        try {
            if (this.chainId == null) {
                this.chainId = sched.nextCfChainId();
            }
            return this.chainId;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    private CallbackMeta registerStage(String stageOp) {
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || !RewindScheduler.isActive()) {
            return new CallbackMeta("", "", "", this);
        }
        String cId = getOrAssignChainId(sched);
        String regLoc = RewindHooks.captureUserCallerLoc();
        String regTid = sched.getCurrentTid();
        String detail = "reg_tid=" + regTid + (stageOp != null && !stageOp.isEmpty() ? " op=" + stageOp : "");
        sched.emitCfEvent("CF_REGISTER", cId, regLoc, detail, false);
        return new CallbackMeta(cId, regLoc, regTid, this);
    }

    private static void emitCallbackStart(CallbackMeta meta) {
        if (meta == null || meta.chainId.isEmpty() || !RewindScheduler.isActive()) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return;
        }
        String cTid = meta.source != null ? meta.source.completeTid : null;
        if (cTid == null || cTid.isEmpty()) {
            cTid = sched.getCurrentTid();
        }
        String execTid = sched.getCurrentTid();
        String detail = "reg_tid=" + meta.regTid
                + " complete_tid=" + cTid
                + " exec_tid=" + execTid;
        sched.emitCfEvent("CF_CALLBACK_START", meta.chainId, meta.regLoc, detail, true);
    }

    private static void emitCallbackEnd(CallbackMeta meta) {
        if (meta == null || meta.chainId.isEmpty() || !RewindScheduler.isActive()) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return;
        }
        String execTid = sched.getCurrentTid();
        sched.emitCfEvent("CF_CALLBACK_END", meta.chainId, meta.regLoc, "exec_tid=" + execTid, true);
    }

    private final Object hbLock = new Object();
    private long obtrudeGeneration = 0L;
    private final AtomicBoolean completionClaimed = new AtomicBoolean(false);
    private final AtomicBoolean doneSignaled = new AtomicBoolean(false);
    private volatile RewindScheduler.ScopedHb completionHb;

    long[] getCompletionHb() {
        return RewindScheduler.unwrapScopedHbForCurrentSession(completionHb);
    }

    private void captureCompletionHb() {
        RewindScheduler.ScopedHb curHb = completionHb;
        if (curHb == null || curHb.sessionEpoch != RewindScheduler.currentSessionEpoch()) {
            RewindScheduler.ScopedHb snap = RewindScheduler.snapshotScopedHb();
            if (snap != null) {
                synchronized (hbLock) {
                    RewindScheduler.ScopedHb cur = completionHb;
                    if ((cur == null || cur.sessionEpoch != snap.sessionEpoch) && obtrudeGeneration == 0L) {
                        completionHb = snap;
                    }
                }
            }
        }
    }

    private void signalDone() {
        completionClaimed.set(true);
        captureCompletionHb();
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && sched.isAborted()) {
            return;
        }
        boolean active = sched != null && RewindScheduler.isActive();
        if (active && completeEmitted.compareAndSet(false, true)) {
            String cTid = sched.getCurrentTid();
            this.completeTid = cTid;
            String cId = getOrAssignChainId(sched);
            sched.emitCfEvent("CF_COMPLETE", cId, "", "complete_tid=" + cTid, false);
        }
        if (!active && !hasPendingCallbacks && !hasTimeoutFutures && internalCleanup == null) {
            return;
        }
        List<Runnable> toRun = null;
        List<ScheduledFuture<?>> toCancel = null;
        Runnable cleanup = null;
        synchronized (callbackLock) {
            if (pendingCallbacksHead != null) {
                toRun = new ArrayList<>(pendingCallbacksCount);
                CallbackEntry cur = pendingCallbacksHead;
                while (cur != null) {
                    CallbackEntry next = cur.next;
                    cur.prev = null;
                    cur.next = null;
                    if (!cur.cancelled) {
                        toRun.add(cur);
                    }
                    cur = next;
                }
                pendingCallbacksHead = null;
                pendingCallbacksTail = null;
                pendingCallbacksCount = 0;
                hasPendingCallbacks = false;
            }
            if (internalCleanup != null) {
                cleanup = internalCleanup;
                internalCleanup = null;
            }
        }
        if (active || hasTimeoutFutures) {
            boolean shouldSignalDone = active && doneSignaled.compareAndSet(false, true);
            if (shouldSignalDone || hasTimeoutFutures) {
                lock.lock();
                try {
                    if (shouldSignalDone) {
                        doneCond.signalAll();
                    }
                    if (timeoutFutures != null && !timeoutFutures.isEmpty()) {
                        toCancel = timeoutFutures;
                        timeoutFutures = null;
                        hasTimeoutFutures = false;
                    }
                } finally {
                    if (lock.isHeldByCurrentThread()) {
                        lock.unlock();
                    }
                }
            }
        }
        if (cleanup != null) {
            cleanup.run();
        }
        if (toCancel != null) {
            for (int i = 0; i < toCancel.size(); i++) {
                toCancel.get(i).cancel(false);
            }
        }
        if (toRun != null && !toRun.isEmpty()) {
            if (toRun.size() > 1 && active) {
                sched.shuffleCompletionCallbacks(toRun);
            }
            dispatchCallbacks(toRun);
        }
    }

    @SuppressWarnings("unchecked")
    public <U> CompletableFuture<U> newIncompleteFuture() {
        if (attaching) {
            return (CompletableFuture<U>) new RewindCompletableFuture<Object>(false);
        }
        return new RewindCompletableFuture<>();
    }

    public Executor defaultExecutor() {
        RewindExecutor pool = RewindHooks.commonPool();
        return pool != null ? pool : RewindJava9Support.cfDefaultExecutor();
    }

    @Override
    public boolean complete(T value) {
        return finishCompletion(false, value, null);
    }

    @Override
    public boolean completeExceptionally(Throwable ex) {
        Objects.requireNonNull(ex);
        return finishCompletion(true, null, ex);
    }

    private boolean finishCompletion(boolean isException, T value, Throwable ex) {
        if (isDone()) {
            return false;
        }
        RewindScheduler.ScopedHb snap = RewindScheduler.snapshotScopedHb();
        long gen;
        boolean claimed;
        RewindScheduler.ScopedHb prev;
        synchronized (hbLock) {
            gen = obtrudeGeneration;
            claimed = completionClaimed.compareAndSet(false, true);
            prev = completionHb;
            if (claimed && snap != null) {
                completionHb = snap;
            }
        }
        boolean changed = isException ? super.completeExceptionally(ex) : super.complete(value);
        boolean superseded = false;
        synchronized (hbLock) {
            if (obtrudeGeneration != gen) {
                // Reentrant or concurrent obtrude* replaced completionHb during super.complete*; do not clobber it.
                superseded = true;
            } else if (changed) {
                completionClaimed.set(true);
                if (snap != null) {
                    completionHb = snap;
                }
                if (isException) {
                    this.recordedEx = ex;
                }
            } else if (claimed && snap != null && completionHb == snap) {
                completionHb = prev;
            }
        }
        if (changed && !superseded) {
            signalDone();
        }
        return changed;
    }

    @Override
    public boolean cancel(boolean mayInterruptIfRunning) {
        // Completes with CancellationException only once; repeated cancel() on an already-done
        // future still returns true in JDK if cancelled, so it must never re-run signalDone() or
        // overwrite completionHb with a later session's HB clock (X-JVM-04).
        if (isDone() || !completionClaimed.compareAndSet(false, true)) {
            return super.cancel(mayInterruptIfRunning);
        }
        RewindScheduler.ScopedHb snap = RewindScheduler.snapshotScopedHb();
        long gen;
        RewindScheduler.ScopedHb prev;
        synchronized (hbLock) {
            gen = obtrudeGeneration;
            prev = completionHb;
            if (snap != null) {
                completionHb = snap;
            }
        }
        boolean changed = super.cancel(mayInterruptIfRunning);
        boolean superseded = false;
        synchronized (hbLock) {
            if (obtrudeGeneration != gen) {
                superseded = true;
            } else if (!changed && snap != null && completionHb == snap) {
                completionHb = prev;
            }
        }
        if (changed && !superseded) {
            signalDone();
        }
        return changed;
    }

    @Override
    public void obtrudeValue(T value) {
        finishObtrusion(false, value, null);
    }

    @Override
    public void obtrudeException(Throwable ex) {
        Objects.requireNonNull(ex);
        finishObtrusion(true, null, ex);
    }

    /** obtrude*: the obtrusion replaces the completion, so readers order after the obtruder (A2:JMM-15). */
    private void finishObtrusion(boolean isException, T value, Throwable ex) {
        RewindScheduler.ScopedHb snap = RewindScheduler.snapshotScopedHb();
        long gen;
        synchronized (hbLock) {
            gen = ++obtrudeGeneration;
            this.recordedEx = isException ? ex : null;
            this.completeTid = null;
            completeEmitted.set(false);
            completionClaimed.set(true);
            doneSignaled.set(false);
            completionHb = snap;
        }
        if (isException) {
            super.obtrudeException(ex);
        } else {
            super.obtrudeValue(value);
        }
        boolean superseded;
        synchronized (hbLock) {
            superseded = (obtrudeGeneration != gen);
        }
        if (!superseded) {
            signalDone();
        }
    }

    private boolean shouldInterceptStage() {
        return !attaching && RewindScheduler.isActive();
    }

    private static final class CallbackEntry implements Runnable {
        private RewindCompletableFuture<?> owner;
        private Runnable action;
        private RewindScheduler.ScopedHb regHb;
        private CallbackEntry prev;
        private CallbackEntry next;
        private volatile boolean cancelled;

        CallbackEntry(RewindCompletableFuture<?> owner, Runnable action, RewindScheduler.ScopedHb regHb) {
            this.owner = owner;
            this.action = action;
            this.regHb = regHb;
        }

        @Override
        public void run() {
            if (cancelled) {
                return;
            }
            Runnable act = this.action;
            RewindScheduler.ScopedHb hb = this.regHb;
            this.action = null;
            this.regHb = null;
            this.owner = null;
            if (act == null || cancelled) {
                return;
            }
            if (hb != null) {
                RewindScheduler.mergeScopedHb(hb);
            }
            act.run();
        }

        void detach() {
            if (cancelled) {
                return;
            }
            cancelled = true;
            RewindCompletableFuture<?> target = this.owner;
            this.action = null;
            this.regHb = null;
            this.owner = null;
            if (target != null) {
                target.removePendingCallback(this);
            }
        }
    }

    private void addPendingCallbackLocked(CallbackEntry entry) {
        entry.prev = pendingCallbacksTail;
        entry.next = null;
        if (pendingCallbacksTail != null) {
            pendingCallbacksTail.next = entry;
        } else {
            pendingCallbacksHead = entry;
        }
        pendingCallbacksTail = entry;
        pendingCallbacksCount++;
        hasPendingCallbacks = true;
    }

    private void unlinkPendingCallbackLocked(CallbackEntry entry) {
        CallbackEntry p = entry.prev;
        CallbackEntry n = entry.next;
        if (p == null && n == null && pendingCallbacksHead != entry) {
            return;
        }
        if (p != null) {
            p.next = n;
        } else {
            pendingCallbacksHead = n;
        }
        if (n != null) {
            n.prev = p;
        } else {
            pendingCallbacksTail = p;
        }
        entry.prev = null;
        entry.next = null;
        if (pendingCallbacksCount > 0) {
            pendingCallbacksCount--;
        }
        hasPendingCallbacks = (pendingCallbacksHead != null);
    }

    private void removePendingCallback(CallbackEntry entry) {
        synchronized (callbackLock) {
            unlinkPendingCallbackLocked(entry);
        }
    }

    private void setInternalCleanup(Runnable cleanup) {
        if (cleanup == null) {
            return;
        }
        boolean runNow = false;
        synchronized (callbackLock) {
            if (isDone()) {
                runNow = true;
            } else {
                this.internalCleanup = cleanup;
            }
        }
        if (runNow) {
            cleanup.run();
        }
    }

    private void onCompleteInternal(Runnable action) {
        onCompleteInternalRemovable(action);
    }

    private CallbackEntry onCompleteInternalRemovable(Runnable action) {
        boolean runNow = false;
        CallbackEntry entry = null;
        synchronized (callbackLock) {
            if (isDone()) {
                runNow = true;
            } else {
                // Registering a dependent happens-before its action, which runs on the completer.
                RewindScheduler.ScopedHb regHb = RewindScheduler.snapshotScopedHb();
                entry = new CallbackEntry(this, action, regHb);
                addPendingCallbackLocked(entry);
            }
        }
        if (runNow) {
            action.run();
            return null;
        }
        return entry;
    }

    private <U> CompletableFuture<U> enqueueOrRunStage(
            String stageOp,
            BiFunction<CompletableFuture<U>, CallbackMeta, Runnable> actionFactory) {
        CallbackMeta meta = registerStage(stageOp);
        CompletableFuture<U> child = newIncompleteFuture();
        Runnable action = actionFactory.apply(child, meta);
        onCompleteInternal(() -> {
            if (child.isDone()) {
                return;
            }
            action.run();
        });
        return child;
    }

    @SuppressWarnings("unchecked")
    private static <X> void attachCompletionConsumer(
            CompletionStage<X> stage, BiConsumer<? super X, ? super Throwable> consumer) {
        if (stage instanceof RewindCompletableFuture<?>) {
            RewindCompletableFuture<X> rcf = (RewindCompletableFuture<X>) stage;
            rcf.onCompleteInternal(() -> {
                if (rcf.isCompletedExceptionally()) {
                    Throwable ex = rcf.readExceptionOutcome();
                    consumer.accept(null, ex != null ? ex : new CompletionException(new IllegalStateException()));
                } else {
                    consumer.accept(rcf.getNow(null), null);
                }
            });
            return;
        }
        stage.whenComplete(consumer);
    }

    private static <X> void attachStageToChild(CompletionStage<X> stage, CompletableFuture<X> child) {
        attachCompletionConsumer(stage, (u, ex) -> {
            if (child.isDone()) {
                return;
            }
            if (ex != null) {
                child.completeExceptionally(wrapCompletionException(ex));
            } else {
                child.complete(u);
            }
        });
    }

    private static Throwable wrapCompletionException(Throwable t) {
        return (t instanceof CompletionException) ? t : new CompletionException(t);
    }

    private Throwable readExceptionOutcome() {
        RewindScheduler.mergeScopedHb(completionHb);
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
        runWithExecutor(child, executor, "", task);
    }

    private static void runWithExecutor(
            CompletableFuture<?> child, Executor executor, String loc, Runnable task) {
        if (child.isDone()) {
            return;
        }
        if (executor == null) {
            task.run();
            return;
        }
        Runnable wrapped = RewindAsyncBoundary.wrapInternalAsyncTask(executor, () -> {
            if (child.isDone()) {
                return;
            }
            task.run();
        }, "cf.callback", loc);
        try {
            executor.execute(wrapped);
        } catch (RewindAbortError err) {
            child.completeExceptionally(err);
            throw err;
        } catch (Throwable t) {
            child.completeExceptionally(wrapCompletionException(t));
        }
    }

    private static void runStageAction(CompletableFuture<?> child, CallbackMeta meta, ThrowingRunnable action) {
        if (child.isDone()) {
            return;
        }
        boolean started = false;
        try {
            emitCallbackStart(meta);
            if (child.isDone()) {
                return;
            }
            started = true;
            action.run();
        } catch (RewindAbortError err) {
            child.completeExceptionally(err);
            throw err;
        } catch (Throwable t) {
            child.completeExceptionally(wrapCompletionException(t));
        } finally {
            if (started) {
                emitCallbackEnd(meta);
            }
        }
    }

    private <U> void completeApply(
            CompletableFuture<U> child, Function<? super T, ? extends U> fn, Executor executor, CallbackMeta meta) {
        if (child.isDone()) {
            return;
        }
        if (isCompletedExceptionally()) {
            child.completeExceptionally(wrapCompletionException(readExceptionOutcome()));
            return;
        }
        final T val = getNow(null);
        runWithExecutor(child, executor, meta.regLoc,
                () -> runStageAction(child, meta, () -> {
                    if (child.isDone()) {
                        return;
                    }
                    final U res;
                    TrampolineFrame frame = enterUserCallback();
                    try {
                        res = fn.apply(val);
                    } finally {
                        exitUserCallback(frame);
                    }
                    child.complete(res);
                }));
    }

    private void completeAccept(
            CompletableFuture<Void> child, Consumer<? super T> action, Executor executor, CallbackMeta meta) {
        if (child.isDone()) {
            return;
        }
        if (isCompletedExceptionally()) {
            child.completeExceptionally(wrapCompletionException(readExceptionOutcome()));
            return;
        }
        final T val = getNow(null);
        runWithExecutor(child, executor, meta.regLoc, () -> runStageAction(child, meta, () -> {
            if (child.isDone()) {
                return;
            }
            TrampolineFrame frame = enterUserCallback();
            try {
                action.accept(val);
            } finally {
                exitUserCallback(frame);
            }
            child.complete(null);
        }));
    }

    private void completeRun(
            CompletableFuture<Void> child, Runnable action, Executor executor, CallbackMeta meta) {
        if (child.isDone()) {
            return;
        }
        RewindScheduler.mergeScopedHb(completionHb);
        if (isCompletedExceptionally()) {
            child.completeExceptionally(wrapCompletionException(readExceptionOutcome()));
            return;
        }
        runWithExecutor(child, executor, meta.regLoc, () -> runStageAction(child, meta, () -> {
            if (child.isDone()) {
                return;
            }
            TrampolineFrame frame = enterUserCallback();
            try {
                action.run();
            } finally {
                exitUserCallback(frame);
            }
            child.complete(null);
        }));
    }

    private void completeWhenComplete(
            CompletableFuture<T> child,
            BiConsumer<? super T, ? super Throwable> action,
            Executor executor,
            CallbackMeta meta) {
        if (child.isDone()) {
            return;
        }
        final boolean failed = isCompletedExceptionally();
        final Throwable rawEx = failed ? readExceptionOutcome() : null;
        final T val = failed ? null : getNow(null);
        runWithExecutor(child, executor, meta.regLoc, () -> {
            if (child.isDone()) {
                return;
            }
            boolean started = false;
            try {
                emitCallbackStart(meta);
                if (child.isDone()) {
                    return;
                }
                started = true;
                TrampolineFrame frame = enterUserCallback();
                try {
                    action.accept(val, rawEx);
                } finally {
                    exitUserCallback(frame);
                }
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
            } finally {
                if (started) {
                    emitCallbackEnd(meta);
                }
            }
        });
    }

    private <U> void completeHandle(
            CompletableFuture<U> child,
            BiFunction<? super T, Throwable, ? extends U> fn,
            Executor executor,
            CallbackMeta meta) {
        if (child.isDone()) {
            return;
        }
        final boolean failed = isCompletedExceptionally();
        final Throwable rawEx = failed ? readExceptionOutcome() : null;
        final T val = failed ? null : getNow(null);
        runWithExecutor(child, executor, meta.regLoc,
                () -> runStageAction(child, meta, () -> {
                    if (child.isDone()) {
                        return;
                    }
                    final U res;
                    TrampolineFrame frame = enterUserCallback();
                    try {
                        res = fn.apply(val, rawEx);
                    } finally {
                        exitUserCallback(frame);
                    }
                    child.complete(res);
                }));
    }

    private <U> void completeCompose(
            CompletableFuture<U> child,
            Function<? super T, ? extends CompletionStage<U>> fn,
            Executor executor,
            CallbackMeta meta) {
        if (child.isDone()) {
            return;
        }
        if (isCompletedExceptionally()) {
            child.completeExceptionally(wrapCompletionException(readExceptionOutcome()));
            return;
        }
        final T val = getNow(null);
        runWithExecutor(child, executor, meta.regLoc, () -> {
            if (child.isDone()) {
                return;
            }
            CompletionStage<U> stage;
            boolean started = false;
            try {
                emitCallbackStart(meta);
                if (child.isDone()) {
                    return;
                }
                started = true;
                TrampolineFrame frame = enterUserCallback();
                try {
                    stage = fn.apply(val);
                } finally {
                    exitUserCallback(frame);
                }
            } catch (RewindAbortError err) {
                child.completeExceptionally(err);
                throw err;
            } catch (Throwable t) {
                child.completeExceptionally(wrapCompletionException(t));
                return;
            } finally {
                if (started) {
                    emitCallbackEnd(meta);
                }
            }
            if (child.isDone()) {
                return;
            }
            if (stage == null) {
                child.completeExceptionally(new CompletionException(new NullPointerException()));
                return;
            }
            attachStageToChild(stage, child);
        });
    }

    private void completeExceptionallyStage(
            CompletableFuture<T> child,
            Function<Throwable, ? extends T> fn,
            Executor executor,
            CallbackMeta meta) {
        if (child.isDone()) {
            return;
        }
        if (!isCompletedExceptionally()) {
            child.complete(getNow(null));
            return;
        }
        final Throwable rawEx = readExceptionOutcome();
        runWithExecutor(child, executor, meta.regLoc,
                () -> runStageAction(child, meta, () -> {
                    if (child.isDone()) {
                        return;
                    }
                    final T res;
                    TrampolineFrame frame = enterUserCallback();
                    try {
                        res = fn.apply(rawEx);
                    } finally {
                        exitUserCallback(frame);
                    }
                    child.complete(res);
                }));
    }

    private void completeExceptionallyComposeStage(
            CompletableFuture<T> child,
            Function<Throwable, ? extends CompletionStage<T>> fn,
            Executor executor,
            CallbackMeta meta) {
        if (child.isDone()) {
            return;
        }
        if (!isCompletedExceptionally()) {
            child.complete(getNow(null));
            return;
        }
        final Throwable rawEx = readExceptionOutcome();
        runWithExecutor(child, executor, meta.regLoc, () -> {
            if (child.isDone()) {
                return;
            }
            CompletionStage<T> stage;
            boolean started = false;
            try {
                emitCallbackStart(meta);
                if (child.isDone()) {
                    return;
                }
                started = true;
                TrampolineFrame frame = enterUserCallback();
                try {
                    stage = fn.apply(rawEx);
                } finally {
                    exitUserCallback(frame);
                }
            } catch (RewindAbortError err) {
                child.completeExceptionally(err);
                throw err;
            } catch (Throwable t) {
                child.completeExceptionally(wrapCompletionException(t));
                return;
            } finally {
                if (started) {
                    emitCallbackEnd(meta);
                }
            }
            if (child.isDone()) {
                return;
            }
            if (stage == null) {
                child.completeExceptionally(new CompletionException(new NullPointerException()));
                return;
            }
            attachStageToChild(stage, child);
        });
    }

    private <U, V> CompletableFuture<V> registerBothStage(
            String stageOp,
            CompletionStage<? extends U> other,
            Executor executor,
            BothRunner<T, U, V> runner) {
        CallbackMeta meta = registerStage(stageOp);
        CompletableFuture<V> child = newIncompleteFuture();
        final AtomicInteger remaining = new AtomicInteger(2);
        final AtomicReference<T> valA = new AtomicReference<>();
        final AtomicReference<Throwable> errA = new AtomicReference<>();
        final AtomicReference<U> valB = new AtomicReference<>();
        final AtomicReference<Throwable> errB = new AtomicReference<>();
        // Each input's callback snapshots its thread (which merged that input's completion clock); the
        // last one merges both, so the action is ordered after BOTH completions (A2:JMM-16). The internal
        // atomics above are not instrumented and create no edge.
        final AtomicReference<RewindScheduler.ScopedHb> hbA = new AtomicReference<>();
        final AtomicReference<RewindScheduler.ScopedHb> hbB = new AtomicReference<>();

        Runnable onOneDone = () -> {
            if (remaining.decrementAndGet() == 0) {
                if (child.isDone()) {
                    return;
                }
                RewindScheduler.mergeScopedHb(hbA.get());
                RewindScheduler.mergeScopedHb(hbB.get());
                Throwable exA = errA.get();
                if (exA != null) {
                    child.completeExceptionally(wrapCompletionException(exA));
                    return;
                }
                Throwable exB = errB.get();
                if (exB != null) {
                    child.completeExceptionally(wrapCompletionException(exB));
                    return;
                }
                final T a = valA.get();
                final U b = valB.get();
                runWithExecutor(child, executor, meta.regLoc,
                        () -> runStageAction(child, meta, () -> {
                            if (child.isDone()) {
                                return;
                            }
                            runner.run(child, a, b);
                        }));
            }
        };

        onCompleteInternal(() -> {
            if (child.isDone()) {
                return;
            }
            if (isCompletedExceptionally()) {
                Throwable ex = readExceptionOutcome();
                errA.set(ex != null ? ex : new CompletionException(new IllegalStateException()));
            } else {
                valA.set(getNow(null));
            }
            hbA.set(RewindScheduler.snapshotScopedHb());
            onOneDone.run();
        });

        attachCompletionConsumer(other, (u, ex) -> {
            if (child.isDone()) {
                return;
            }
            if (ex != null) {
                errB.set(ex);
            } else {
                valB.set(u);
            }
            hbB.set(RewindScheduler.snapshotScopedHb());
            onOneDone.run();
        });

        return child;
    }

    @SuppressWarnings("unchecked")
    private <U, V> CompletableFuture<V> registerEitherStage(
            String stageOp,
            CompletionStage<U> other,
            Executor executor,
            EitherRunner<Object, V> runner) {
        CallbackMeta meta = registerStage(stageOp);
        CompletableFuture<V> child = newIncompleteFuture();

        // Only the winning input's completion clock is merged, and losing inputs are detached as soon as
        // the winner claims the child or the child completes/cancels.
        final WinnerCoordinator<CompletableFuture<V>> coordinator = new WinnerCoordinator<>(
                child,
                (claimedChild, val, ex) -> {
                    if (claimedChild.isDone()) {
                        return;
                    }
                    if (ex != null) {
                        claimedChild.completeExceptionally(wrapCompletionException(ex));
                        return;
                    }
                    runWithExecutor(claimedChild, executor, meta.regLoc,
                            () -> runStageAction(claimedChild, meta, () -> {
                                if (claimedChild.isDone()) {
                                    return;
                                }
                                runner.run(claimedChild, val);
                            }));
                },
                2);
        if (child instanceof RewindCompletableFuture<?>) {
            ((RewindCompletableFuture<?>) child).setInternalCleanup(coordinator::detachAll);
        }

        List<Runnable> registrations = new ArrayList<>(2);
        registrations.add(() -> attachWinnerStage(this, coordinator));
        registrations.add(() -> attachWinnerStage(other, coordinator));

        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive()) {
            sched.shuffleCompletionCallbacks(registrations);
        }
        for (int i = 0; i < registrations.size(); i++) {
            if (coordinator.isSettled()) {
                break;
            }
            registrations.get(i).run();
        }
        return child;
    }

    @Override
    public <U> CompletableFuture<U> thenApply(Function<? super T, ? extends U> fn) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(fn);
            return enqueueOrRunStage("thenApply", (c, meta) -> () -> completeApply(c, fn, null, meta));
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
            return enqueueOrRunStage("thenApplyAsync", (c, meta) -> () -> completeApply(c, fn, executor, meta));
        }
        return super.thenApplyAsync(fn, executor);
    }

    @Override
    public CompletableFuture<Void> thenAccept(Consumer<? super T> action) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(action);
            return enqueueOrRunStage("thenAccept", (c, meta) -> () -> completeAccept(c, action, null, meta));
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
            return enqueueOrRunStage("thenAcceptAsync", (c, meta) -> () -> completeAccept(c, action, executor, meta));
        }
        return super.thenAcceptAsync(action, executor);
    }

    @Override
    public CompletableFuture<Void> thenRun(Runnable action) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(action);
            return enqueueOrRunStage("thenRun", (c, meta) -> () -> completeRun(c, action, null, meta));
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
            return enqueueOrRunStage("thenRunAsync", (c, meta) -> () -> completeRun(c, action, executor, meta));
        }
        return super.thenRunAsync(action, executor);
    }

    @Override
    public CompletableFuture<T> whenComplete(BiConsumer<? super T, ? super Throwable> action) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(action);
            return enqueueOrRunStage("whenComplete", (c, meta) -> () -> completeWhenComplete(c, action, null, meta));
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
            return enqueueOrRunStage(
                    "whenCompleteAsync", (c, meta) -> () -> completeWhenComplete(c, action, executor, meta));
        }
        return super.whenCompleteAsync(action, executor);
    }

    @Override
    public <U> CompletableFuture<U> handle(BiFunction<? super T, Throwable, ? extends U> fn) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(fn);
            return enqueueOrRunStage("handle", (c, meta) -> () -> completeHandle(c, fn, null, meta));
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
            return enqueueOrRunStage("handleAsync", (c, meta) -> () -> completeHandle(c, fn, executor, meta));
        }
        return super.handleAsync(fn, executor);
    }

    @Override
    public <U> CompletableFuture<U> thenCompose(Function<? super T, ? extends CompletionStage<U>> fn) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(fn);
            return enqueueOrRunStage("thenCompose", (c, meta) -> () -> completeCompose(c, fn, null, meta));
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
            return enqueueOrRunStage("thenComposeAsync", (c, meta) -> () -> completeCompose(c, fn, executor, meta));
        }
        return super.thenComposeAsync(fn, executor);
    }

    @Override
    public CompletableFuture<T> exceptionally(Function<Throwable, ? extends T> fn) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(fn);
            return enqueueOrRunStage(
                    "exceptionally", (c, meta) -> () -> completeExceptionallyStage(c, fn, null, meta));
        }
        return super.exceptionally(fn);
    }

    public CompletableFuture<T> exceptionallyAsync(Function<Throwable, ? extends T> fn) {
        Objects.requireNonNull(fn);
        if (shouldInterceptStage()) {
            return exceptionallyAsync(fn, defaultExecutor());
        }
        return super.handleAsync((v, ex) -> ex != null ? fn.apply(ex) : v);
    }

    public CompletableFuture<T> exceptionallyAsync(
            Function<Throwable, ? extends T> fn, Executor executor) {
        Objects.requireNonNull(fn);
        Objects.requireNonNull(executor);
        if (shouldInterceptStage()) {
            return enqueueOrRunStage(
                    "exceptionallyAsync", (c, meta) -> () -> completeExceptionallyStage(c, fn, executor, meta));
        }
        return super.handleAsync((v, ex) -> ex != null ? fn.apply(ex) : v, executor);
    }

    public CompletableFuture<T> exceptionallyCompose(
            Function<Throwable, ? extends CompletionStage<T>> fn) {
        Objects.requireNonNull(fn);
        if (shouldInterceptStage()) {
            return enqueueOrRunStage(
                    "exceptionallyCompose",
                    (c, meta) -> () -> completeExceptionallyComposeStage(c, fn, null, meta));
        }
        return super.handle((v, ex) -> ex != null ? fn.apply(ex) : CompletableFuture.completedFuture(v))
                .thenCompose(Function.identity());
    }

    public CompletableFuture<T> exceptionallyComposeAsync(
            Function<Throwable, ? extends CompletionStage<T>> fn) {
        Objects.requireNonNull(fn);
        if (shouldInterceptStage()) {
            return exceptionallyComposeAsync(fn, defaultExecutor());
        }
        return super.handleAsync((v, ex) -> ex != null ? fn.apply(ex) : CompletableFuture.completedFuture(v))
                .thenCompose(Function.identity());
    }

    public CompletableFuture<T> exceptionallyComposeAsync(
            Function<Throwable, ? extends CompletionStage<T>> fn, Executor executor) {
        Objects.requireNonNull(fn);
        Objects.requireNonNull(executor);
        if (shouldInterceptStage()) {
            return enqueueOrRunStage(
                    "exceptionallyComposeAsync",
                    (c, meta) -> () -> completeExceptionallyComposeStage(c, fn, executor, meta));
        }
        return super.handleAsync(
                        (v, ex) -> ex != null ? fn.apply(ex) : CompletableFuture.completedFuture(v), executor)
                .thenCompose(Function.identity());
    }

    @Override
    public <U, V> CompletableFuture<V> thenCombine(
            CompletionStage<? extends U> other, BiFunction<? super T, ? super U, ? extends V> fn) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(other);
            Objects.requireNonNull(fn);
            return registerBothStage("thenCombine", other, null, (c, a, b) -> {
                final V res;
                TrampolineFrame frame = enterUserCallback();
                try {
                    res = fn.apply(a, b);
                } finally {
                    exitUserCallback(frame);
                }
                c.complete(res);
            });
        }
        return super.thenCombine(other, fn);
    }

    @Override
    public <U, V> CompletableFuture<V> thenCombineAsync(
            CompletionStage<? extends U> other, BiFunction<? super T, ? super U, ? extends V> fn) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(other);
            Objects.requireNonNull(fn);
            return thenCombineAsync(other, fn, defaultExecutor());
        }
        return super.thenCombineAsync(other, fn);
    }

    @Override
    public <U, V> CompletableFuture<V> thenCombineAsync(
            CompletionStage<? extends U> other,
            BiFunction<? super T, ? super U, ? extends V> fn,
            Executor executor) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(other);
            Objects.requireNonNull(fn);
            Objects.requireNonNull(executor);
            return registerBothStage(
                    "thenCombineAsync", other, executor, (c, a, b) -> {
                        final V res;
                        TrampolineFrame frame = enterUserCallback();
                        try {
                            res = fn.apply(a, b);
                        } finally {
                            exitUserCallback(frame);
                        }
                        c.complete(res);
                    });
        }
        return super.thenCombineAsync(other, fn, executor);
    }

    @Override
    public <U> CompletableFuture<Void> thenAcceptBoth(
            CompletionStage<? extends U> other, BiConsumer<? super T, ? super U> action) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(other);
            Objects.requireNonNull(action);
            return registerBothStage("thenAcceptBoth", other, null, (c, a, b) -> {
                TrampolineFrame frame = enterUserCallback();
                try {
                    action.accept(a, b);
                } finally {
                    exitUserCallback(frame);
                }
                c.complete(null);
            });
        }
        return super.thenAcceptBoth(other, action);
    }

    @Override
    public <U> CompletableFuture<Void> thenAcceptBothAsync(
            CompletionStage<? extends U> other, BiConsumer<? super T, ? super U> action) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(other);
            Objects.requireNonNull(action);
            return thenAcceptBothAsync(other, action, defaultExecutor());
        }
        return super.thenAcceptBothAsync(other, action);
    }

    @Override
    public <U> CompletableFuture<Void> thenAcceptBothAsync(
            CompletionStage<? extends U> other,
            BiConsumer<? super T, ? super U> action,
            Executor executor) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(other);
            Objects.requireNonNull(action);
            Objects.requireNonNull(executor);
            return registerBothStage("thenAcceptBothAsync", other, executor, (c, a, b) -> {
                TrampolineFrame frame = enterUserCallback();
                try {
                    action.accept(a, b);
                } finally {
                    exitUserCallback(frame);
                }
                c.complete(null);
            });
        }
        return super.thenAcceptBothAsync(other, action, executor);
    }

    @Override
    public CompletableFuture<Void> runAfterBoth(CompletionStage<?> other, Runnable action) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(other);
            Objects.requireNonNull(action);
            return registerBothStage("runAfterBoth", other, null, (c, a, b) -> {
                TrampolineFrame frame = enterUserCallback();
                try {
                    action.run();
                } finally {
                    exitUserCallback(frame);
                }
                c.complete(null);
            });
        }
        return super.runAfterBoth(other, action);
    }

    @Override
    public CompletableFuture<Void> runAfterBothAsync(CompletionStage<?> other, Runnable action) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(other);
            Objects.requireNonNull(action);
            return runAfterBothAsync(other, action, defaultExecutor());
        }
        return super.runAfterBothAsync(other, action);
    }

    @Override
    public CompletableFuture<Void> runAfterBothAsync(
            CompletionStage<?> other, Runnable action, Executor executor) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(other);
            Objects.requireNonNull(action);
            Objects.requireNonNull(executor);
            return registerBothStage("runAfterBothAsync", other, executor, (c, a, b) -> {
                TrampolineFrame frame = enterUserCallback();
                try {
                    action.run();
                } finally {
                    exitUserCallback(frame);
                }
                c.complete(null);
            });
        }
        return super.runAfterBothAsync(other, action, executor);
    }

    @Override
    @SuppressWarnings("unchecked")
    public <U> CompletableFuture<U> applyToEither(
            CompletionStage<? extends T> other, Function<? super T, U> fn) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(other);
            Objects.requireNonNull(fn);
            return registerEitherStage("applyToEither", other, null, (c, v) -> {
                final U res;
                TrampolineFrame frame = enterUserCallback();
                try {
                    res = fn.apply((T) v);
                } finally {
                    exitUserCallback(frame);
                }
                c.complete(res);
            });
        }
        return super.applyToEither(other, fn);
    }

    @Override
    public <U> CompletableFuture<U> applyToEitherAsync(
            CompletionStage<? extends T> other, Function<? super T, U> fn) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(other);
            Objects.requireNonNull(fn);
            return applyToEitherAsync(other, fn, defaultExecutor());
        }
        return super.applyToEitherAsync(other, fn);
    }

    @Override
    @SuppressWarnings("unchecked")
    public <U> CompletableFuture<U> applyToEitherAsync(
            CompletionStage<? extends T> other, Function<? super T, U> fn, Executor executor) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(other);
            Objects.requireNonNull(fn);
            Objects.requireNonNull(executor);
            return registerEitherStage(
                    "applyToEitherAsync", other, executor, (c, v) -> {
                        final U res;
                        TrampolineFrame frame = enterUserCallback();
                        try {
                            res = fn.apply((T) v);
                        } finally {
                            exitUserCallback(frame);
                        }
                        c.complete(res);
                    });
        }
        return super.applyToEitherAsync(other, fn, executor);
    }

    @Override
    @SuppressWarnings("unchecked")
    public CompletableFuture<Void> acceptEither(
            CompletionStage<? extends T> other, Consumer<? super T> action) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(other);
            Objects.requireNonNull(action);
            return registerEitherStage("acceptEither", other, null, (c, v) -> {
                TrampolineFrame frame = enterUserCallback();
                try {
                    action.accept((T) v);
                } finally {
                    exitUserCallback(frame);
                }
                c.complete(null);
            });
        }
        return super.acceptEither(other, action);
    }

    @Override
    public CompletableFuture<Void> acceptEitherAsync(
            CompletionStage<? extends T> other, Consumer<? super T> action) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(other);
            Objects.requireNonNull(action);
            return acceptEitherAsync(other, action, defaultExecutor());
        }
        return super.acceptEitherAsync(other, action);
    }

    @Override
    @SuppressWarnings("unchecked")
    public CompletableFuture<Void> acceptEitherAsync(
            CompletionStage<? extends T> other, Consumer<? super T> action, Executor executor) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(other);
            Objects.requireNonNull(action);
            Objects.requireNonNull(executor);
            return registerEitherStage("acceptEitherAsync", other, executor, (c, v) -> {
                TrampolineFrame frame = enterUserCallback();
                try {
                    action.accept((T) v);
                } finally {
                    exitUserCallback(frame);
                }
                c.complete(null);
            });
        }
        return super.acceptEitherAsync(other, action, executor);
    }

    @Override
    public CompletableFuture<Void> runAfterEither(CompletionStage<?> other, Runnable action) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(other);
            Objects.requireNonNull(action);
            return registerEitherStage("runAfterEither", other, null, (c, v) -> {
                TrampolineFrame frame = enterUserCallback();
                try {
                    action.run();
                } finally {
                    exitUserCallback(frame);
                }
                c.complete(null);
            });
        }
        return super.runAfterEither(other, action);
    }

    @Override
    public CompletableFuture<Void> runAfterEitherAsync(CompletionStage<?> other, Runnable action) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(other);
            Objects.requireNonNull(action);
            return runAfterEitherAsync(other, action, defaultExecutor());
        }
        return super.runAfterEitherAsync(other, action);
    }

    @Override
    public CompletableFuture<Void> runAfterEitherAsync(
            CompletionStage<?> other, Runnable action, Executor executor) {
        if (shouldInterceptStage()) {
            Objects.requireNonNull(other);
            Objects.requireNonNull(action);
            Objects.requireNonNull(executor);
            return registerEitherStage("runAfterEitherAsync", other, executor, (c, v) -> {
                TrampolineFrame frame = enterUserCallback();
                try {
                    action.run();
                } finally {
                    exitUserCallback(frame);
                }
                c.complete(null);
            });
        }
        return super.runAfterEitherAsync(other, action, executor);
    }

    public CompletableFuture<T> orTimeout(long timeout, TimeUnit unit) {
        Objects.requireNonNull(unit);
        if (isDone()) {
            return this;
        }
        return scheduleTimeoutAction("orTimeout", timeout, unit,
                () -> completeExceptionally(new TimeoutException()));
    }

    public CompletableFuture<T> completeOnTimeout(T value, long timeout, TimeUnit unit) {
        Objects.requireNonNull(unit);
        if (isDone()) {
            return this;
        }
        return scheduleTimeoutAction("completeOnTimeout", timeout, unit,
                () -> complete(value));
    }

    private CompletableFuture<T> scheduleTimeoutAction(
            String stageOp, long timeout, TimeUnit unit, Runnable onExpire) {
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null || !RewindScheduler.isActive()) {
            Executor delayed = RewindJava9Support.delayedExecutor(Math.max(0L, timeout), unit);
            delayed.execute(() -> {
                if (!isDone()) {
                    onExpire.run();
                }
            });
            return this;
        }
        registerStage(stageOp);
        long delayNs = Math.max(0L, unit.toNanos(timeout));
        ScheduledFuture<?> sf = sched.getOrCreateDelayPool().schedule(() -> {
            if (!isDone()) {
                onExpire.run();
            }
        }, delayNs, TimeUnit.NANOSECONDS);
        boolean cancelNow = false;
        lock.lock();
        try {
            if (isDone()) {
                cancelNow = true;
            } else {
                if (timeoutFutures == null) {
                    timeoutFutures = new ArrayList<>(2);
                }
                timeoutFutures.add(sf);
                hasTimeoutFutures = true;
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
        if (cancelNow) {
            sf.cancel(false);
        }
        return this;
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
            boolean done;
            try {
                done = cfs[i].isDone();
            } catch (UnsupportedOperationException ignored) {
                done = false;
            }
            if (done) {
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

        final WinnerCoordinator<RewindCompletableFuture<Object>> coordinator = new WinnerCoordinator<>(
                result,
                (agg, val, ex) -> {
                    if (ex != null) {
                        agg.completeExceptionally(wrapCompletionException(ex));
                    } else {
                        agg.complete(val);
                    }
                },
                cfs.length);
        result.setInternalCleanup(coordinator::detachAll);

        List<Runnable> registrations = new ArrayList<>(cfs.length);
        for (int i = 0; i < cfs.length; i++) {
            final CompletableFuture<?> cf = cfs[i];
            registrations.add(() -> attachWinnerStage(cf, coordinator));
        }
        if (registrations.size() > 1 && active) {
            sched.shuffleCompletionCallbacks(registrations);
        }
        for (int i = 0; i < registrations.size(); i++) {
            if (coordinator.isSettled()) {
                break;
            }
            registrations.get(i).run();
        }
        return result;
    }

    @FunctionalInterface
    private interface WinnerHandler<F extends CompletableFuture<?>> {
        void onWin(F target, Object val, Throwable ex);
    }

    @SuppressWarnings("unchecked")
    private static <X, F extends CompletableFuture<?>> void attachWinnerStage(
            CompletionStage<X> stage,
            WinnerCoordinator<F> coordinator) {
        if (coordinator.isSettled()) {
            return;
        }
        if (stage instanceof RewindCompletableFuture<?>) {
            final RewindCompletableFuture<X> rcf = (RewindCompletableFuture<X>) stage;
            CallbackEntry entry = rcf.onCompleteInternalRemovable(() -> {
                F claimed = coordinator.tryClaimResult();
                if (claimed == null) {
                    return;
                }
                WinnerHandler<F> handler = coordinator.takeHandler();
                Object val = null;
                Throwable ex = null;
                if (rcf.isCompletedExceptionally()) {
                    RewindScheduler.mergeHbClock(rcf.getCompletionHb());
                    Throwable raw = rcf.readExceptionOutcome();
                    ex = raw != null ? raw : new CompletionException(new IllegalStateException());
                } else {
                    val = rcf.getNow(null);
                }
                coordinator.detachAll();
                if (handler != null) {
                    handler.onWin(claimed, val, ex);
                }
            });
            if (entry != null) {
                coordinator.addDetachAction(entry::detach);
            }
            return;
        }
        final CompletionStage<X> dep = stage.whenComplete((v, ex) -> {
            F claimed = coordinator.tryClaimResult();
            if (claimed == null) {
                return;
            }
            WinnerHandler<F> handler = coordinator.takeHandler();
            if (stage instanceof CompletableFuture<?>) {
                RewindHooks.mergeFutureCompletionHb(stage);
            }
            coordinator.detachAll();
            if (handler != null) {
                handler.onWin(claimed, v, ex);
            }
        });
        if (dep instanceof CompletableFuture<?>) {
            final CompletableFuture<?> depCf = (CompletableFuture<?>) dep;
            boolean alreadyDone;
            try {
                alreadyDone = depCf.isDone();
            } catch (UnsupportedOperationException ignored) {
                return;
            }
            if (!alreadyDone) {
                coordinator.addDetachAction(() -> {
                    try {
                        if (!depCf.isDone()) {
                            depCf.complete(null);
                        }
                    } catch (RewindAbortError err) {
                        throw err;
                    } catch (Throwable ignored) {
                    }
                });
            }
        }
    }

    private static final class WinnerCoordinator<F extends CompletableFuture<?>> {
        private final AtomicReference<F> resultRef;
        private final AtomicReference<WinnerHandler<F>> handlerRef;
        private List<Runnable> detachActions;
        private boolean settled;
        private boolean detached;

        WinnerCoordinator(F result, WinnerHandler<F> handler, int capacity) {
            this.resultRef = new AtomicReference<>(result);
            this.handlerRef = new AtomicReference<>(handler);
            this.detachActions = new ArrayList<>(capacity);
        }

        boolean isSettled() {
            return resultRef.get() == null || settled;
        }

        F tryClaimResult() {
            return resultRef.getAndSet(null);
        }

        WinnerHandler<F> takeHandler() {
            return handlerRef.getAndSet(null);
        }

        void addDetachAction(Runnable detachAction) {
            if (detachAction == null) {
                return;
            }
            boolean runNow = false;
            synchronized (this) {
                if (detached || settled) {
                    runNow = true;
                } else {
                    if (detachActions == null) {
                        detachActions = new ArrayList<>();
                    }
                    detachActions.add(detachAction);
                }
            }
            if (runNow) {
                runBestEffortDetach(detachAction);
            }
        }

        void detachAll() {
            resultRef.set(null);
            handlerRef.set(null);
            List<Runnable> actions;
            synchronized (this) {
                settled = true;
                if (detached) {
                    return;
                }
                detached = true;
                actions = detachActions;
                detachActions = null;
            }
            if (actions != null) {
                for (int i = 0; i < actions.size(); i++) {
                    runBestEffortDetach(actions.get(i));
                }
            }
        }

        private static void runBestEffortDetach(Runnable detachAction) {
            try {
                detachAction.run();
            } catch (RewindAbortError err) {
                throw err;
            } catch (Throwable ignored) {
            }
        }
    }

    private static void completeFromFuture(
            RewindCompletableFuture<Object> result, CompletableFuture<?> src) {
        if (src.isCompletedExceptionally()) {
            try {
                src.join();
            } catch (Throwable t) {
                RewindHooks.mergeFutureCompletionHb(src);
                result.completeExceptionally(wrapCompletionException(t));
            }
        } else {
            RewindHooks.mergeFutureCompletionHb(src);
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
            return RewindHooks.cfCompletedFuture(null);
        }
        RewindCompletableFuture<Void> result = new RewindCompletableFuture<>();
        final AtomicInteger remaining = new AtomicInteger(cfs.length);
        final AtomicReference<Throwable> firstError = new AtomicReference<>();
        // Per-input clocks: the last input's callback merges every input's completion (A2:JMM-16).
        final RewindScheduler.ScopedHb[] inputHb = new RewindScheduler.ScopedHb[cfs.length];
        for (int i = 0; i < cfs.length; i++) {
            final int idx = i;
            cfs[i].whenComplete((v, ex) -> {
                if (ex != null) {
                    firstError.compareAndSet(null, wrapCompletionException(ex));
                }
                inputHb[idx] = RewindScheduler.snapshotScopedHb();
                if (remaining.decrementAndGet() == 0) {
                    for (RewindScheduler.ScopedHb hb : inputHb) {
                        RewindScheduler.mergeScopedHb(hb);
                    }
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
        if (!isDone()) {
            if (RewindHooks.threadInterrupted()) {
                throw new InterruptedException();
            }
            if (RewindScheduler.isActive()) {
                ensureSignalAttached();
                RewindExecutor compensated = RewindForkJoinPoolSupport.beginCompensatedBlock();
                try {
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
                } finally {
                    RewindForkJoinPoolSupport.endCompensatedBlock(compensated);
                }
            }
        }
        try {
            return super.get();
        } finally {
            if (isDone()) RewindScheduler.mergeScopedHb(completionHb);
        }
    }

    @Override
    public T get(long timeout, TimeUnit unit)
            throws InterruptedException, ExecutionException, TimeoutException {
        long nanos = Math.max(0L, unit.toNanos(timeout));
        if (!isDone()) {
            if (RewindHooks.threadInterrupted()) {
                throw new InterruptedException();
            }
            if (RewindScheduler.isActive()) {
                ensureSignalAttached();
                RewindScheduler sched = RewindScheduler.current();
                if (!isDone() && nanos > 0L && sched != null && sched.isTimeoutChaosEnabled()
                        && sched.shouldInjectTimeoutChaos("cf.await", "cf", "")) {
                    throw new TimeoutException();
                }
                boolean timedOut = false;
                RewindExecutor compensated = RewindForkJoinPoolSupport.beginCompensatedBlock();
                try {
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
                } finally {
                    RewindForkJoinPoolSupport.endCompensatedBlock(compensated);
                }
                if (timedOut && !isDone()) {
                    throw new TimeoutException();
                }
            }
        }
        try {
            return super.get(timeout, unit);
        } finally {
            if (isDone()) RewindScheduler.mergeScopedHb(completionHb);
        }
    }

    @Override
    public T join() {
        if (!isDone() && RewindScheduler.isActive()) {
            ensureSignalAttached();
            boolean interrupted = false;
            // JDK: a ForkJoin worker blocking in join() is compensated via managedBlock (A2:CON-01).
            RewindExecutor compensated = RewindForkJoinPoolSupport.beginCompensatedBlock();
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
                RewindForkJoinPoolSupport.endCompensatedBlock(compensated);
                if (interrupted) {
                    Thread.currentThread().interrupt();
                }
            }
        }
        try {
            return super.join();
        } finally {
            if (isDone()) RewindScheduler.mergeScopedHb(completionHb);
        }
    }

    @Override
    public T getNow(T valueIfAbsent) {
        try {
            return super.getNow(valueIfAbsent);
        } finally {
            if (isDone()) RewindScheduler.mergeScopedHb(completionHb);
        }
    }
}
