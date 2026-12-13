// Seed fixture for the `profile` mode: the tier2 sync-sketch agent (attached the way RewindProfilePlugin does) must
// only observe. Exercises monitors, wait/notify, j.u.c locks, atomics and executors; results are schedule independent.
// semdiff-modes: inactive,profile

import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.locks.Condition;
import java.util.concurrent.locks.ReentrantLock;
import java.util.concurrent.locks.ReentrantReadWriteLock;

public class ProfileObservationOnly {
    static final Object MONITOR = new Object();
    static int monitorCounter;
    static boolean ready;

    static synchronized int syncStatic(int v) {
        return v + 1;
    }

    public static void main(String[] args) throws Exception {
        // synchronized blocks and methods, contended by several threads.
        List<Thread> threads = new ArrayList<Thread>();
        for (int t = 0; t < 4; t++) {
            Thread th = new Thread(new Runnable() {
                @Override
                public void run() {
                    for (int i = 0; i < 50; i++) {
                        synchronized (MONITOR) {
                            monitorCounter++;
                        }
                    }
                }
            });
            threads.add(th);
            th.start();
        }
        for (Thread th : threads) {
            th.join();
        }
        System.out.println("SEMDIFF monitor counter " + monitorCounter + " holdsLock " + Thread.holdsLock(MONITOR)
                + " syncStatic " + syncStatic(41));

        // wait/notify handshake.
        Thread waiter = new Thread(new Runnable() {
            @Override
            public void run() {
                synchronized (MONITOR) {
                    ready = true;
                    MONITOR.notifyAll();
                }
            }
        });
        synchronized (MONITOR) {
            waiter.start();
            while (!ready) {
                MONITOR.wait();
            }
        }
        waiter.join();
        System.out.println("SEMDIFF wait/notify ready " + ready);

        // ReentrantLock + Condition, ReadWriteLock, atomics, latch, CHM, executor.
        final ReentrantLock lock = new ReentrantLock();
        final Condition cond = lock.newCondition();
        final AtomicInteger signals = new AtomicInteger();
        Thread signaller = new Thread(new Runnable() {
            @Override
            public void run() {
                lock.lock();
                try {
                    signals.incrementAndGet();
                    cond.signalAll();
                } finally {
                    lock.unlock();
                }
            }
        });
        lock.lock();
        try {
            signaller.start();
            while (signals.get() == 0) {
                cond.await(10, TimeUnit.SECONDS);
            }
        } finally {
            lock.unlock();
        }
        signaller.join();
        ReentrantReadWriteLock rw = new ReentrantReadWriteLock();
        rw.readLock().lock();
        int readHolds = rw.getReadHoldCount();
        rw.readLock().unlock();
        System.out.println("SEMDIFF condition signals " + signals.get() + " readHolds " + readHolds
                + " writeLocked " + rw.isWriteLocked());

        final CountDownLatch latch = new CountDownLatch(3);
        final ConcurrentHashMap<Integer, Integer> squares = new ConcurrentHashMap<Integer, Integer>();
        ExecutorService pool = Executors.newFixedThreadPool(3);
        List<Future<Integer>> futures = new ArrayList<Future<Integer>>();
        for (int i = 1; i <= 3; i++) {
            final int n = i;
            futures.add(pool.submit(() -> {
                squares.put(n, n * n);
                latch.countDown();
                return n * 10;
            }));
        }
        int sum = 0;
        for (Future<Integer> f : futures) {
            sum += f.get();
        }
        latch.await(10, TimeUnit.SECONDS);
        pool.shutdown();
        System.out.println("SEMDIFF executor sum " + sum + " squares " + new java.util.TreeMap<Integer, Integer>(squares)
                + " latch " + latch.getCount() + " terminated " + pool.awaitTermination(10, TimeUnit.SECONDS));
    }
}
