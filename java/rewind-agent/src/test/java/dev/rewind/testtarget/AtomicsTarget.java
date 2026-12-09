package dev.rewind.testtarget;

import java.lang.reflect.Method;
import java.security.SecureRandom;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Objects;
import java.util.UUID;
import java.util.concurrent.Callable;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.TimeUnit;

/**
 * Real javac-compiled target class instrumented by RewindClassTransformer in AtomicsAgentTest.
 */
public final class AtomicsTarget {
    private AtomicsTarget() {}

    public static final class DataBox {
        public int value;
        public volatile int volValue;
    }

    public static void raceOnField() throws Exception {
        DataBox box = new DataBox();
        Thread t1 = new Thread(() -> box.value = 1);
        Thread t2 = new Thread(() -> {
            int r = box.value;
            box.value = r + 2;
        });
        t1.start();
        t2.start();
        t1.join();
        t2.join();
    }

    public static void noRaceCases() throws Exception {
        // 1. Distinct objects
        DataBox b1 = new DataBox();
        DataBox b2 = new DataBox();
        Thread d1 = new Thread(() -> b1.value = 10);
        Thread d2 = new Thread(() -> b2.value = 20);
        d1.start();
        d2.start();
        d1.join();
        d2.join();

        // 2. Volatile field
        DataBox volBox = new DataBox();
        Thread v1 = new Thread(() -> volBox.volValue = 42);
        Thread v2 = new Thread(() -> {
            int ignored = volBox.volValue;
        });
        v1.start();
        v2.start();
        v1.join();
        v2.join();

        // 3. Synchronized accesses
        DataBox syncBox = new DataBox();
        Object lock = new Object();
        Thread s1 = new Thread(() -> {
            synchronized (lock) {
                syncBox.value = 99;
            }
        });
        Thread s2 = new Thread(() -> {
            synchronized (lock) {
                int ignored = syncBox.value;
            }
        });
        s1.start();
        s2.start();
        s1.join();
        s2.join();
    }

    public static void lockCycleMonitors() throws Exception {
        Object l1 = new Object();
        Object l2 = new Object();
        Thread t1 = new Thread(() -> {
            synchronized (l1) {
                synchronized (l2) {
                    l2.hashCode();
                }
            }
        });
        t1.start();
        t1.join();

        Thread t2 = new Thread(() -> {
            synchronized (l2) {
                synchronized (l1) {
                    l1.hashCode();
                }
            }
        });
        t2.start();
        t2.join();
    }

    public static void gateProtectedMonitors() throws Exception {
        Object gate = new Object();
        Object l1 = new Object();
        Object l2 = new Object();
        Thread t1 = new Thread(() -> {
            synchronized (gate) {
                synchronized (l1) {
                    synchronized (l2) {
                        l2.hashCode();
                    }
                }
            }
        });
        t1.start();
        t1.join();

        Thread t2 = new Thread(() -> {
            synchronized (gate) {
                synchronized (l2) {
                    synchronized (l1) {
                        l1.hashCode();
                    }
                }
            }
        });
        t2.start();
        t2.join();
    }

    public static List<String> reflectiveExecutorsAndInterleaving() throws Exception {
        List<String> poolClasses = new ArrayList<>();

        Method fixedM = Executors.class.getMethod("newFixedThreadPool", int.class);
        ExecutorService fixed = (ExecutorService) fixedM.invoke(null, 2);
        poolClasses.add(fixed.getClass().getName());

        Method cachedM = Executors.class.getMethod("newCachedThreadPool");
        ExecutorService cached = (ExecutorService) cachedM.invoke(null);
        poolClasses.add(cached.getClass().getName());

        Method singleM = Executors.class.getMethod("newSingleThreadExecutor");
        ExecutorService single = (ExecutorService) singleM.invoke(null);
        poolClasses.add(single.getClass().getName());

        Method schedM = Executors.class.getMethod("newScheduledThreadPool", int.class);
        ScheduledExecutorService sched = (ScheduledExecutorService) schedM.invoke(null, 1);
        poolClasses.add(sched.getClass().getName());

        Method singleSchedM = Executors.class.getMethod("newSingleThreadScheduledExecutor");
        ScheduledExecutorService singleSched = (ScheduledExecutorService) singleSchedM.invoke(null);
        poolClasses.add(singleSched.getClass().getName());

        List<String> order = new ArrayList<>();
        Object orderLock = new Object();
        Future<Integer> f1 = fixed.submit((Callable<Integer>) () -> {
            synchronized (orderLock) {
                order.add("A");
            }
            return 1;
        });
        Future<Integer> f2 = fixed.submit((Callable<Integer>) () -> {
            synchronized (orderLock) {
                order.add("B");
            }
            return 2;
        });
        f1.get();
        f2.get();

        Future<Integer> c1 = cached.submit(() -> 10);
        Future<Integer> s1 = single.submit(() -> 20);
        Future<Integer> sc1 = sched.schedule(() -> 30, 1, TimeUnit.MILLISECONDS);
        Future<Integer> ssc1 = singleSched.schedule(() -> 40, 1, TimeUnit.MILLISECONDS);
        c1.get();
        s1.get();
        sc1.get();
        ssc1.get();

        fixed.shutdown();
        cached.shutdown();
        single.shutdown();
        sched.shutdown();
        singleSched.shutdown();
        fixed.awaitTermination(5, TimeUnit.SECONDS);
        cached.awaitTermination(5, TimeUnit.SECONDS);
        single.awaitTermination(5, TimeUnit.SECONDS);
        sched.awaitTermination(5, TimeUnit.SECONDS);
        singleSched.awaitTermination(5, TimeUnit.SECONDS);

        poolClasses.add(String.join("", order));
        return poolClasses;
    }

    public static void reflectiveInvokeWrongArgType() throws Exception {
        Method fixedM = Executors.class.getMethod("newFixedThreadPool", int.class);
        fixedM.invoke(null, "not-an-int");
    }

    public static void reflectiveInvokeInvalidThreadCount() throws Exception {
        Method fixedM = Executors.class.getMethod("newFixedThreadPool", int.class);
        fixedM.invoke(null, 0);
    }

    public static List<Integer> segmentLockHashReplay() {
        Object[] segments = new Object[16];
        for (int i = 0; i < segments.length; i++) {
            segments[i] = new Object();
        }
        Object k1 = new Object();
        Object k2 = new Object();
        Object k3 = new Object();

        int h1 = k1.hashCode();
        int h2 = Objects.hashCode(k2);
        int h3 = Objects.hash(k1, k2, k3);
        int h4 = Arrays.hashCode(new Object[]{k1, k2, k3});

        int seg1 = ((h1 ^ (h1 >>> 16)) & 15);
        int seg2 = ((h2 ^ (h2 >>> 16)) & 15);
        synchronized (segments[seg1]) {
            synchronized (segments[seg2]) {
                return List.of(h1, h2, h3, h4, seg1, seg2);
            }
        }
    }

    public static void workerThreadLocalAccess(boolean cleanRemove) throws Exception {
        ThreadLocal<String> tl = new ThreadLocal<>();
        ExecutorService exec = Executors.newSingleThreadExecutor();
        try {
            Future<?> f = exec.submit(() -> {
                if (cleanRemove) {
                    try {
                        tl.set("clean-val");
                    } finally {
                        tl.remove();
                    }
                } else {
                    tl.set("leaked-val");
                }
            });
            f.get();
        } finally {
            exec.shutdown();
            exec.awaitTermination(5, TimeUnit.SECONDS);
        }
    }

    public static List<String> seededEntropyCalls() {
        SecureRandom sr = new SecureRandom();
        UUID u1 = UUID.randomUUID();
        UUID u2 = UUID.randomUUID();
        byte[] buf = new byte[8];
        sr.nextBytes(buf);
        int i1 = sr.nextInt();
        int i2 = sr.nextInt(500);
        long l1 = sr.nextLong();
        return List.of(
                u1.toString(),
                u2.toString(),
                Arrays.toString(buf),
                Integer.toString(i1),
                Integer.toString(i2),
                Long.toString(l1)
        );
    }
}
