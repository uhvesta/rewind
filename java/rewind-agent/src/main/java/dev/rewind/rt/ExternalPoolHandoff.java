package dev.rewind.rt;

import java.util.concurrent.BlockingQueue;
import java.util.concurrent.Delayed;
import java.util.concurrent.Future;
import java.util.concurrent.ScheduledThreadPoolExecutor;
import java.util.concurrent.ThreadPoolExecutor;

/**
 * A2:CON-10 / F-NET-07: an adopted worker of an EXTERNAL {@link ThreadPoolExecutor} (built by uninstrumented code) that
 * finishes a tracked task while no managed thread is runnable used to make the next scheduling decision itself, before
 * returning to its pool. The pending arrival the scheduler then waits for (or races a virtual deadline against) is the
 * next queued task, which only this very worker can take: the wait expired and the scheduler either jumped the virtual
 * clock to a timed waiter's deadline (fabricated timeout) or declared a deadlock that cannot happen on a real JVM.
 *
 * <p>{@link #workerTakesNextQueuedTask} recognises that situation so the worker keeps the turn and goes back to its pool;
 * the next task's {@code enterAsyncTask} continues in the same turn (deterministic: no other thread can take it).
 * Conservative: any doubt (sibling idle workers that could race for the task, delayed or finished queue heads, untracked
 * heads, Rewind-managed pools) answers false and the previous behaviour applies.
 */
final class ExternalPoolHandoff {
    private ExternalPoolHandoff() {
    }

    /**
     * @param executor the executor of the task the calling worker just finished (the token's executor)
     * @return true when the calling worker is the only thread that can dequeue the head of the pool's queue, and that
     *         head is a live tracked submission that will arrive through {@code enterAsyncTask}
     */
    static boolean workerTakesNextQueuedTask(Object executor) {
        if (!(executor instanceof ThreadPoolExecutor)
                || executor instanceof ScheduledThreadPoolExecutor
                || RewindAsyncBoundary.isRewindManagedExecutor(executor)) {
            return false;
        }
        ThreadPoolExecutor tpe = (ThreadPoolExecutor) executor;
        BlockingQueue<Runnable> queue = tpe.getQueue();
        Runnable head = queue.peek();
        if (!isLiveTrackedSubmission(head)) {
            return false;
        }
        // The calling worker is still inside its task (counted active). Any worker not active is idle in getTask() and
        // would race this one for the head in real time.
        return tpe.getPoolSize() - tpe.getActiveCount() <= 0;
    }

    static boolean isLiveTrackedSubmission(Runnable head) {
        if (head == null || head instanceof Delayed) {
            return false;
        }
        RewindAsyncBoundary.AsyncTaskToken token = RewindAsyncBoundary.submittedToken(head);
        if (token != null) {
            return !token.entered.get();
        }
        // submit(): the pool wrapped the tracked task in its own FutureTask (newTaskFor); a cancelled/finished one never
        // reaches enterAsyncTask.
        return head instanceof Future<?> && !((Future<?>) head).isDone();
    }
}
