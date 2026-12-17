package dev.rewind.rt;

import java.util.ArrayList;
import java.util.Date;
import java.util.Iterator;
import java.util.List;
import java.util.Objects;
import java.util.Timer;
import java.util.TimerTask;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;

/**
 * Cooperative java.util.Timer subclass backed by RewindExecutor so scheduled TimerTasks
 * run deterministically on managed RewindThreads without spawning an unmanaged JDK TimerThread.
 */
public class RewindTimer extends Timer {
    private static final AtomicInteger NEXT_SERIAL = new AtomicInteger(0);

    static final int STATE_SCHEDULED = 1;
    static final int STATE_EXECUTED = 2;
    static final int STATE_CANCELLED = 3;
    private static final TimerEntry CANCELLED_MARKER = createCancelledMarker();

    private static TimerEntry createCancelledMarker() {
        TimerEntry entry = new TimerEntry(0L, 0L);
        entry.state = STATE_CANCELLED;
        return entry;
    }

    static TimerEntry cancelledMarkerEntry() {
        return CANCELLED_MARKER;
    }

    private static String nextDefaultTimerName() {
        RewindScheduler sched = RewindScheduler.isActive() ? RewindScheduler.current() : null;
        int serial = sched != null ? sched.nextDefaultTimerSerial() : NEXT_SERIAL.getAndIncrement();
        return "Timer-" + serial;
    }

    // A2:JMM-11: no HB through the bookkeeping lock; schedule -> run travels through RewindExecutor's queue.
    private final RewindReentrantLock lock = new RewindReentrantLock(false, true, false);
    private final List<TimerEntry> entries = new ArrayList<>();
    private final RewindExecutor executor;
    private volatile boolean cancelled = false;

    public RewindTimer() {
        this(nextDefaultTimerName(), false);
    }

    public RewindTimer(boolean isDaemon) {
        this(nextDefaultTimerName(), isDaemon);
    }

    public RewindTimer(String name) {
        this(name, false);
    }

    public RewindTimer(String name, boolean isDaemon) {
        super("rewind-timer-noop", true);
        super.cancel();
        if (name == null) {
            throw new NullPointerException("Timer name cannot be null");
        }
        String workerName = name;
        this.executor = new RewindExecutor(1, r -> {
            RewindThread t = new RewindThread(r, workerName);
            t.setDaemon(isDaemon);
            return t;
        });
    }

    @Override
    public void schedule(TimerTask task, long delay) {
        if (delay < 0L) {
            throw new IllegalArgumentException("Negative delay.");
        }
        long execTime = RewindScheduler.satAdd(RewindHooks.currentTimeMillis(), delay);
        scheduleInternal(task, delay, execTime, 0L);
    }

    @Override
    public void schedule(TimerTask task, Date time) {
        long targetMs = time.getTime();
        if (targetMs < 0L) {
            throw new IllegalArgumentException("Illegal execution time.");
        }
        long delayMs = Math.max(0L, targetMs - RewindHooks.currentTimeMillis());
        scheduleInternal(task, delayMs, targetMs, 0L);
    }

    @Override
    public void schedule(TimerTask task, long delay, long period) {
        if (delay < 0L) {
            throw new IllegalArgumentException("Negative delay.");
        }
        if (period <= 0L) {
            throw new IllegalArgumentException("Non-positive period.");
        }
        long execTime = RewindScheduler.satAdd(RewindHooks.currentTimeMillis(), delay);
        scheduleInternal(task, delay, execTime, -period);
    }

    @Override
    public void schedule(TimerTask task, Date firstTime, long period) {
        long targetMs = firstTime.getTime();
        if (targetMs < 0L) {
            throw new IllegalArgumentException("Illegal execution time.");
        }
        if (period <= 0L) {
            throw new IllegalArgumentException("Non-positive period.");
        }
        long delayMs = Math.max(0L, targetMs - RewindHooks.currentTimeMillis());
        scheduleInternal(task, delayMs, targetMs, -period);
    }

    @Override
    public void scheduleAtFixedRate(TimerTask task, long delay, long period) {
        if (delay < 0L) {
            throw new IllegalArgumentException("Negative delay.");
        }
        if (period <= 0L) {
            throw new IllegalArgumentException("Non-positive period.");
        }
        long execTime = RewindScheduler.satAdd(RewindHooks.currentTimeMillis(), delay);
        scheduleInternal(task, delay, execTime, period);
    }

    @Override
    public void scheduleAtFixedRate(TimerTask task, Date firstTime, long period) {
        long targetMs = firstTime.getTime();
        if (targetMs < 0L) {
            throw new IllegalArgumentException("Illegal execution time.");
        }
        if (period <= 0L) {
            throw new IllegalArgumentException("Non-positive period.");
        }
        long signedDelayMs = RewindScheduler.satAdd(targetMs, -RewindHooks.currentTimeMillis());
        scheduleInternal(task, signedDelayMs, targetMs, period);
    }

    private void scheduleInternal(TimerTask task, long signedDelayMs, long firstExecTimeMs, long periodMs) {
        Objects.requireNonNull(task);
        lock.lock();
        try {
            if (cancelled) {
                throw new IllegalStateException("Timer already cancelled.");
            }
            TimerEntry entry = new TimerEntry(firstExecTimeMs, periodMs);
            if (!RewindHooks.registerTimerTask(task, entry)) {
                throw new IllegalStateException("Task already scheduled or cancelled");
            }
            entries.add(entry);
            Runnable runner = () -> {
                long fireMs = periodMs < 0L ? RewindHooks.currentTimeMillis() : 0L;
                if (cancelled || !entry.onStartRun(fireMs)) {
                    ScheduledFuture<?> f = entry.detachFuture();
                    if (f != null) {
                        f.cancel(false);
                    }
                    return;
                }
                try {
                    task.run();
                } catch (Throwable t) {
                    if (t instanceof RewindAbortError) {
                        throw (RewindAbortError) t;
                    }
                    cancelAllAndShutdown();
                    throw t;
                } finally {
                    if (periodMs == 0L) {
                        entry.detachFuture();
                        removeEntry(entry);
                    }
                }
            };
            ScheduledFuture<?> future;
            try {
                future = executor.scheduleTimerTask(runner, signedDelayMs, periodMs);
            } catch (Throwable t) {
                entries.remove(entry);
                entry.cancelFromTimer();
                throw t;
            }
            entry.setFuture(future);
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    private void removeEntry(TimerEntry entry) {
        lock.lock();
        try {
            entries.remove(entry);
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    private void cancelAllAndShutdown() {
        List<TimerEntry> snapshot;
        lock.lock();
        try {
            cancelled = true;
            snapshot = new ArrayList<>(entries);
            entries.clear();
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
        for (TimerEntry entry : snapshot) {
            entry.cancelFromTimer();
        }
        executor.clearQueue();
        executor.shutdown();
    }

    @Override
    public void cancel() {
        cancelAllAndShutdown();
    }

    @Override
    public int purge() {
        int removed = 0;
        lock.lock();
        try {
            Iterator<TimerEntry> it = entries.iterator();
            while (it.hasNext()) {
                TimerEntry entry = it.next();
                if (entry.isCancelled()) {
                    it.remove();
                    removed++;
                } else if (entry.isExecuted()) {
                    it.remove();
                }
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
        executor.purgeCancelledTasks();
        return removed;
    }

    static final class TimerEntry {
        private final long periodMs;
        private int state = STATE_SCHEDULED;
        private long nextExecTimeMs;
        private long lastScheduledExecTimeMs;
        private ScheduledFuture<?> future;

        TimerEntry(long firstExecTimeMs, long periodMs) {
            this.periodMs = periodMs;
            this.nextExecTimeMs = firstExecTimeMs;
            this.lastScheduledExecTimeMs = firstExecTimeMs;
        }

        void setFuture(ScheduledFuture<?> future) {
            boolean cancelNow = false;
            synchronized (this) {
                if (state == STATE_SCHEDULED) {
                    this.future = future;
                } else {
                    cancelNow = (state == STATE_CANCELLED && future != null);
                    this.future = null;
                }
            }
            if (cancelNow) {
                future.cancel(false);
            }
        }

        synchronized ScheduledFuture<?> detachFuture() {
            ScheduledFuture<?> f = this.future;
            this.future = null;
            return f;
        }

        synchronized boolean onStartRun(long nowMs) {
            if (state != STATE_SCHEDULED) {
                return false;
            }
            if (periodMs == 0L) {
                lastScheduledExecTimeMs = nextExecTimeMs;
                state = STATE_EXECUTED;
            } else if (periodMs > 0L) {
                lastScheduledExecTimeMs = nextExecTimeMs;
                nextExecTimeMs = RewindScheduler.satAdd(nextExecTimeMs, periodMs);
            } else {
                lastScheduledExecTimeMs = nowMs;
                nextExecTimeMs = RewindScheduler.satAdd(nowMs, -periodMs);
            }
            return true;
        }

        boolean cancelFromTask() {
            boolean wasScheduled;
            ScheduledFuture<?> f;
            synchronized (this) {
                wasScheduled = (state == STATE_SCHEDULED);
                state = STATE_CANCELLED;
                f = this.future;
                this.future = null;
            }
            if (f != null) {
                f.cancel(false);
            }
            return wasScheduled;
        }

        void cancelFromTimer() {
            ScheduledFuture<?> f;
            synchronized (this) {
                if (state == STATE_SCHEDULED) {
                    state = STATE_CANCELLED;
                }
                f = this.future;
                this.future = null;
            }
            if (f != null) {
                f.cancel(false);
            }
        }

        synchronized boolean isCancelled() {
            return state == STATE_CANCELLED;
        }

        synchronized boolean isExecuted() {
            return state == STATE_EXECUTED;
        }

        synchronized long scheduledExecutionTime() {
            return lastScheduledExecTimeMs;
        }
    }
}
