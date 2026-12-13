// F-JVMSEM-09 (A1:BC-09): hand-written AbstractQueuedSynchronizer / AbstractQueuedLongSynchronizer subclasses.
// Their final acquire*/release* used to park inside JDK code, invisible to the scheduler (unmanaged blocking abort),
// and the subclasses themselves were never instrumented. Every printed line is schedule-independent.
// semdiff-modes: inactive,active,active-race
import java.util.concurrent.locks.AbstractQueuedLongSynchronizer;
import java.util.concurrent.locks.AbstractQueuedSynchronizer;

public class AqsMutex {

    /** The mutex from the AbstractQueuedSynchronizer javadoc. */
    static final class Mutex extends AbstractQueuedSynchronizer {
        protected boolean tryAcquire(int acquires) {
            if (compareAndSetState(0, 1)) {
                setExclusiveOwnerThread(Thread.currentThread());
                return true;
            }
            return false;
        }

        protected boolean tryRelease(int releases) {
            if (getState() == 0) {
                throw new IllegalMonitorStateException();
            }
            setExclusiveOwnerThread(null);
            setState(0);
            return true;
        }

        protected boolean isHeldExclusively() {
            return getState() == 1 && getExclusiveOwnerThread() == Thread.currentThread();
        }

        void lock() {
            acquire(1);
        }

        void unlock() {
            release(1);
        }

        boolean tryLockMillis(long ms) throws InterruptedException {
            return tryAcquireNanos(1, ms * 1000000L);
        }
    }

    /** The boolean latch from the javadoc, generalized to a count. */
    static final class Latch extends AbstractQueuedSynchronizer {
        Latch(int count) {
            setState(count);
        }

        protected int tryAcquireShared(int ignored) {
            return getState() == 0 ? 1 : -1;
        }

        protected boolean tryReleaseShared(int ignored) {
            for (;;) {
                int c = getState();
                if (c == 0) {
                    return false;
                }
                if (compareAndSetState(c, c - 1)) {
                    return c == 1;
                }
            }
        }
    }

    static final class LongMutex extends AbstractQueuedLongSynchronizer {
        protected boolean tryAcquire(long acquires) {
            return compareAndSetState(0L, acquires);
        }

        protected boolean tryRelease(long releases) {
            setState(0L);
            return true;
        }
    }

    static int counter;
    static long longCounter;

    public static void main(String[] args) throws Exception {
        final Mutex m = new Mutex();
        final Latch start = new Latch(1);
        final Latch done = new Latch(3);
        final LongMutex lm = new LongMutex();
        Thread[] workers = new Thread[3];
        for (int i = 0; i < workers.length; i++) {
            workers[i] = new Thread(new Runnable() {
                public void run() {
                    try {
                        start.acquireSharedInterruptibly(1);
                    } catch (InterruptedException e) {
                        throw new AssertionError(e);
                    }
                    for (int k = 0; k < 20; k++) {
                        m.lock();
                        try {
                            int c = counter;
                            Thread.yield();
                            counter = c + 1;
                        } finally {
                            m.unlock();
                        }
                        lm.acquire(1L);
                        try {
                            long c = longCounter;
                            Thread.yield();
                            longCounter = c + 1;
                        } finally {
                            lm.release(1L);
                        }
                    }
                    done.releaseShared(1);
                }
            }, "aqs-worker-" + i);
            workers[i].start();
        }
        start.releaseShared(1);
        done.acquireShared(1);
        System.out.println("SEMDIFF mutex counter=" + counter + " long=" + longCounter
                + " queued=" + m.hasQueuedThreads() + " qlen=" + m.getQueueLength());
        for (Thread w : workers) {
            w.join();
        }

        // Timed acquire: fails while main holds the mutex for the waiter's whole life, succeeds after release.
        m.lock();
        final boolean[] timed = new boolean[2];
        Thread t1 = new Thread(new Runnable() {
            public void run() {
                try {
                    timed[0] = m.tryLockMillis(10);
                } catch (InterruptedException e) {
                    throw new AssertionError(e);
                }
            }
        });
        t1.start();
        t1.join();
        m.unlock();
        Thread t2 = new Thread(new Runnable() {
            public void run() {
                try {
                    timed[1] = m.tryLockMillis(10);
                    if (timed[1]) {
                        m.unlock();
                    }
                } catch (InterruptedException e) {
                    throw new AssertionError(e);
                }
            }
        });
        t2.start();
        t2.join();
        System.out.println("SEMDIFF timed held=" + timed[0] + " free=" + timed[1]);

        // acquireInterruptibly while main holds the mutex: an interrupt ends the wait with InterruptedException.
        m.lock();
        final String[] intr = new String[2];
        Thread t3 = new Thread(new Runnable() {
            public void run() {
                try {
                    m.acquireInterruptibly(1);
                    intr[0] = "acquired";
                    m.unlock();
                } catch (InterruptedException e) {
                    intr[0] = "InterruptedException flag=" + Thread.currentThread().isInterrupted();
                }
            }
        });
        t3.start();
        t3.interrupt();
        t3.join();
        // acquire (uninterruptible): the interrupt does not end the wait and is re-asserted once it holds.
        Thread t4 = new Thread(new Runnable() {
            public void run() {
                m.lock();
                intr[1] = "acquired flag=" + Thread.interrupted();
                m.unlock();
            }
        });
        t4.start();
        t4.interrupt();
        m.unlock();
        t4.join();
        System.out.println("SEMDIFF interruptible=" + intr[0] + " uninterruptible=" + intr[1]);

        try {
            m.unlock();
            System.out.println("SEMDIFF unheld release returned");
        } catch (IllegalMonitorStateException e) {
            System.out.println("SEMDIFF unheld release IllegalMonitorStateException");
        }
        System.out.println("SEMDIFF end queued=" + m.hasQueuedThreads() + " predecessors=" + m.hasQueuedPredecessors());
    }
}
