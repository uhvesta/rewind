// Seed fixture for SemanticsDifferentialTest: basic thread and j.u.c. primitives whose printed results do not
// depend on the interleaving. Deliberately no `synchronized` (tracked separately).
// semdiff-modes: inactive,active,active-stale,active-race

import java.util.ArrayList;
import java.util.List;
import java.util.TreeMap;
import java.util.concurrent.Callable;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.locks.ReentrantLock;

public class BasicThreadsAndLocks {
    static final ReentrantLock LOCK = new ReentrantLock();
    static long guarded;

    public static void main(String[] args) throws Exception {
        // Threads started and joined, mutating state under a ReentrantLock and an AtomicInteger.
        final AtomicInteger atomic = new AtomicInteger();
        final CountDownLatch done = new CountDownLatch(4);
        final ConcurrentHashMap<String, Integer> chm = new ConcurrentHashMap<String, Integer>();
        List<Thread> threads = new ArrayList<Thread>();
        for (int t = 0; t < 4; t++) {
            final int id = t;
            Thread th = new Thread(new Runnable() {
                @Override
                public void run() {
                    for (int i = 1; i <= 25; i++) {
                        LOCK.lock();
                        try {
                            guarded += i;
                        } finally {
                            LOCK.unlock();
                        }
                        atomic.incrementAndGet();
                        chm.merge("k" + (i % 5), 1, Integer::sum);
                    }
                    chm.put("thread-" + id, id * 10);
                    done.countDown();
                }
            }, "semdiff-worker-" + t);
            threads.add(th);
            th.start();
        }
        boolean latched = done.await(30, TimeUnit.SECONDS);
        for (Thread th : threads) {
            th.join();
        }
        System.out.println("SEMDIFF latch " + latched + " count " + done.getCount());
        System.out.println("SEMDIFF guarded " + guarded);
        System.out.println("SEMDIFF atomic " + atomic.get());
        System.out.println("SEMDIFF chm " + new TreeMap<String, Integer>(chm));
        System.out.println("SEMDIFF lock held " + LOCK.isLocked() + " queued " + LOCK.hasQueuedThreads());

        // tryLock on an uncontended lock, reentrancy count.
        LOCK.lock();
        LOCK.lock();
        System.out.println("SEMDIFF hold count " + LOCK.getHoldCount() + " tryLock " + LOCK.tryLock());
        LOCK.unlock();
        LOCK.unlock();
        LOCK.unlock();
        System.out.println("SEMDIFF hold count after " + LOCK.getHoldCount());

        // ExecutorService with a few tasks; results collected in submission order.
        ExecutorService pool = Executors.newFixedThreadPool(3);
        final AtomicLong sideEffects = new AtomicLong();
        List<Future<Integer>> futures = new ArrayList<Future<Integer>>();
        for (int i = 1; i <= 6; i++) {
            final int n = i;
            futures.add(pool.submit(new Callable<Integer>() {
                @Override
                public Integer call() {
                    sideEffects.addAndGet(n);
                    return n * n;
                }
            }));
        }
        StringBuilder results = new StringBuilder();
        int sum = 0;
        for (Future<Integer> f : futures) {
            int v = f.get();
            sum += v;
            results.append(v).append(' ');
        }
        pool.shutdown();
        boolean terminated = pool.awaitTermination(30, TimeUnit.SECONDS);
        System.out.println("SEMDIFF executor results " + results.toString().trim() + " sum " + sum);
        System.out.println("SEMDIFF executor side effects " + sideEffects.get() + " terminated " + terminated
                + " isShutdown " + pool.isShutdown());

        // A task that throws surfaces as ExecutionException with the original cause.
        ExecutorService single = Executors.newSingleThreadExecutor();
        Future<Object> boom = single.submit(new Callable<Object>() {
            @Override
            public Object call() {
                throw new IllegalStateException("boom");
            }
        });
        try {
            boom.get();
            System.out.println("SEMDIFF executor exception none");
        } catch (java.util.concurrent.ExecutionException e) {
            System.out.println("SEMDIFF executor exception " + e.getCause().getClass().getName() + " "
                    + e.getCause().getMessage());
        }
        single.shutdown();
        single.awaitTermination(30, TimeUnit.SECONDS);

        // Thread identity and lifecycle observations that are schedule independent.
        Thread t = new Thread(new Runnable() {
            @Override
            public void run() {
            }
        }, "semdiff-named");
        System.out.println("SEMDIFF thread state before " + t.getState() + " name " + t.getName()
                + " daemon " + t.isDaemon());
        t.start();
        t.join();
        System.out.println("SEMDIFF thread state after " + t.getState() + " alive " + t.isAlive());
    }
}
