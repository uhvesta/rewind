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

    // A2:JMM-11: no HB through the bookkeeping lock; schedule -> run travels through RewindExecutor's queue.
    private final RewindReentrantLock lock = new RewindReentrantLock(false, true, false);
    private final List<TimerEntry> entries = new ArrayList<>();
    private final RewindExecutor executor;
    private volatile boolean cancelled = false;

    public RewindTimer() {
        this("Timer-" + NEXT_SERIAL.getAndIncrement(), false);
    }

    public RewindTimer(boolean isDaemon) {
        this("Timer-" + NEXT_SERIAL.getAndIncrement(), isDaemon);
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
        long delayMs = Math.max(0L, targetMs - RewindHooks.currentTimeMillis());
        scheduleInternal(task, delayMs, targetMs, period);
    }

    private void scheduleInternal(TimerTask task, long delayMs, long firstExecTimeMs, long periodMs) {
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
                if (cancelled || !entry.onStartRun()) {
                    ScheduledFuture<?> f = entry.getFuture();
                    if (f != null) {
                        f.cancel(false);
                    }
                    return;
                }
                try {
                    task.run();
                } finally {
                    if (periodMs == 0L) {
                        removeEntry(entry);
                    }
                }
            };
            ScheduledFuture<?> future;
            if (periodMs == 0L) {
                future = executor.schedule(runner, delayMs, TimeUnit.MILLISECONDS);
            } else if (periodMs > 0L) {
                future = executor.scheduleAtFixedRate(runner, delayMs, periodMs, TimeUnit.MILLISECONDS);
            } else {
                future = executor.scheduleWithFixedDelay(runner, delayMs, -periodMs, TimeUnit.MILLISECONDS);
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

    @Override
    public void cancel() {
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

        synchronized void setFuture(ScheduledFuture<?> future) {
            this.future = future;
            if (state == STATE_CANCELLED && future != null) {
                future.cancel(false);
            }
        }

        synchronized ScheduledFuture<?> getFuture() {
            return future;
        }

        synchronized boolean onStartRun() {
            if (state != STATE_SCHEDULED) {
                return false;
            }
            lastScheduledExecTimeMs = nextExecTimeMs;
            if (periodMs == 0L) {
                state = STATE_EXECUTED;
            } else if (periodMs > 0L) {
                nextExecTimeMs = RewindScheduler.satAdd(nextExecTimeMs, periodMs);
            } else {
                nextExecTimeMs = RewindScheduler.satAdd(RewindHooks.currentTimeMillis(), -periodMs);
            }
            return true;
        }

        synchronized boolean cancelFromTask() {
            boolean wasScheduled = (state == STATE_SCHEDULED);
            state = STATE_CANCELLED;
            if (future != null) {
                future.cancel(false);
            }
            return wasScheduled;
        }

        synchronized void cancelFromTimer() {
            if (state == STATE_SCHEDULED) {
                state = STATE_CANCELLED;
            }
            if (future != null) {
                future.cancel(false);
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
