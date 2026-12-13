// F-JVMSEM-30 (A1:SK-01..05): the tier2 sync-sketch rewrites must stay observation only. Covers what the rewrite
// touches: acquire hooks after MONITORENTER / lock() / lockInterruptibly() (incl. throwing and interrupted calls),
// tryLock() and timed tryLock with category-2 neighbours (argument spill above max_locals), complete() results,
// synchronized / task methods left by callee and local exceptions (rethrowing catch-all), and executor calls whose
// task is not the last argument (schedule(task, delay, unit), scheduleAtFixedRate, submit(task, result)).
// semdiff-modes: inactive,profile

import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.Callable;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.locks.Lock;
import java.util.concurrent.locks.ReentrantLock;

public class SyncSketchRewrites {
    static final Object MON = new Object();
    static final AtomicInteger COUNTER = new AtomicInteger();
    static int bumped;

    static final class RefusingLock extends ReentrantLock {
        @Override
        public void lock() {
            throw new IllegalStateException("refused");
        }
    }

    static final class Task implements Callable<Integer> {
        final int v;

        Task(int v) {
            this.v = v;
        }

        public Integer call() {
            if (v == 3) {
                throw new IllegalStateException("three");
            }
            return v * v;
        }
    }

    static final class Worker implements Runnable {
        final boolean fail;

        Worker(boolean fail) {
            this.fail = fail;
        }

        public void run() {
            if (fail) {
                throw new IllegalArgumentException("worker");
            }
            COUNTER.incrementAndGet();
        }
    }

    static synchronized int bump(int n) {
        if (n < 0) {
            throw new IllegalArgumentException("neg");
        }
        return bumped += n;
    }

    synchronized String callee() {
        return thrower();
    }

    synchronized String caughtLocally() {
        String r;
        try {
            throw new IllegalStateException("local");
        } catch (IllegalStateException e) {
            r = e.getMessage();
        }
        synchronized (MON) {
            return r + ":" + Thread.holdsLock(this) + Thread.holdsLock(MON);
        }
    }

    static String thrower() {
        throw new UnsupportedOperationException("callee");
    }

    static long wide(long a, double b, Lock l, long c) throws InterruptedException {
        if (l.tryLock(5L, TimeUnit.SECONDS)) {
            try {
                return a + (long) b + c;
            } finally {
                l.unlock();
            }
        }
        return -1L;
    }

    public static void main(String[] args) throws Exception {
        final ReentrantLock lock = new ReentrantLock();
        Thread[] ts = new Thread[3];
        for (int i = 0; i < ts.length; i++) {
            ts[i] = new Thread(new Runnable() {
                public void run() {
                    for (int k = 0; k < 100; k++) {
                        synchronized (MON) {
                            lock.lock();
                            try {
                                COUNTER.incrementAndGet();
                            } finally {
                                lock.unlock();
                            }
                        }
                        if (lock.tryLock()) {
                            try {
                                COUNTER.incrementAndGet();
                            } finally {
                                lock.unlock();
                            }
                        } else {
                            COUNTER.incrementAndGet();
                        }
                        try {
                            bump(-1);
                        } catch (IllegalArgumentException e) {
                            bump(1);
                        }
                    }
                }
            });
            ts[i].start();
        }
        for (Thread t : ts) {
            t.join();
        }
        System.out.println("SEMDIFF counter=" + COUNTER.getAndSet(0) + " bumped=" + bumped);

        System.out.println("SEMDIFF wide=" + wide(40L, 2.5d, lock, 7L) + " held=" + lock.isHeldByCurrentThread());
        Lock refusing = new RefusingLock();
        try {
            refusing.lock();
            System.out.println("SEMDIFF refusing locked");
        } catch (IllegalStateException e) {
            System.out.println("SEMDIFF refusing " + e.getMessage());
        }
        Thread.currentThread().interrupt();
        try {
            lock.lockInterruptibly();
            System.out.println("SEMDIFF interruptible acquired");
            lock.unlock();
        } catch (InterruptedException e) {
            System.out.println("SEMDIFF interruptible interrupted held=" + lock.isHeldByCurrentThread());
        }

        CompletableFuture<Integer> f = new CompletableFuture<Integer>();
        System.out.println("SEMDIFF complete=" + f.complete(1) + "," + f.complete(2) + ","
                + f.completeExceptionally(new RuntimeException()) + "," + f.join());

        SyncSketchRewrites s = new SyncSketchRewrites();
        try {
            s.callee();
        } catch (UnsupportedOperationException e) {
            System.out.println("SEMDIFF callee " + e.getMessage() + " holds=" + Thread.holdsLock(s));
        }
        System.out.println("SEMDIFF caught " + s.caughtLocally() + " after=" + Thread.holdsLock(s));

        ScheduledExecutorService ses = Executors.newScheduledThreadPool(2);
        List<ScheduledFuture<Integer>> fs = new ArrayList<ScheduledFuture<Integer>>();
        for (int i = 0; i < 5; i++) {
            fs.add(ses.schedule(new Task(i), 0L, TimeUnit.MILLISECONDS));
        }
        StringBuilder sb = new StringBuilder();
        for (ScheduledFuture<Integer> sf : fs) {
            try {
                sb.append(sf.get()).append(' ');
            } catch (ExecutionException e) {
                sb.append(e.getCause().getMessage()).append(' ');
            }
        }
        System.out.println("SEMDIFF scheduled=" + sb.toString().trim());
        final CountDownLatch once = new CountDownLatch(1);
        ScheduledFuture<?> rep = ses.scheduleAtFixedRate(new Runnable() {
            public void run() {
                once.countDown();
            }
        }, 0L, 1L, TimeUnit.MILLISECONDS);
        once.await();
        rep.cancel(false);
        System.out.println("SEMDIFF fixedRate cancelled=" + rep.isCancelled());

        ExecutorService ex = Executors.newFixedThreadPool(2);
        Future<String> ok = ex.submit(new Worker(false), "done");
        Future<String> bad = ex.submit(new Worker(true), "never");
        System.out.println("SEMDIFF submit ok=" + ok.get());
        try {
            bad.get();
        } catch (ExecutionException e) {
            System.out.println("SEMDIFF submit bad=" + e.getCause().getMessage());
        }
        System.out.println("SEMDIFF workers=" + COUNTER.get());
        ex.shutdown();
        ses.shutdown();
        System.out.println("SEMDIFF terminated=" + ex.awaitTermination(30, TimeUnit.SECONDS)
                + "," + ses.awaitTermination(30, TimeUnit.SECONDS));
    }
}
