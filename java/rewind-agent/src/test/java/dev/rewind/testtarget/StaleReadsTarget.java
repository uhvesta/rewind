package dev.rewind.testtarget;

import java.lang.ref.Reference;
import java.lang.ref.ReferenceQueue;
import java.lang.ref.WeakReference;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.locks.LockSupport;
import java.util.concurrent.locks.ReentrantLock;

/**
 * Target class instrumented by RewindClassTransformer for stale-read detection,
 * happens-before false-positive checks, and ReferenceQueue daemon cleaner replay.
 */
public class StaleReadsTarget {

    public int intVal = 0;
    public long longVal = 0L;
    public boolean boolVal = false;
    public double doubleVal = 0.0;
    public String strVal = "init";
    public static int staticVal = 0;

    public volatile int volFlag = 0;
    public final Object monitor = new Object();
    public final ReentrantLock lock = new ReentrantLock();
    public final AtomicBoolean atomFlag = new AtomicBoolean(false);
    public final AtomicInteger atomCas = new AtomicInteger(0);

    public boolean syncReady = false;
    public boolean lockReady = false;

    public static String runRacyWritesAndReads() throws InterruptedException {
        staticVal = 0;
        final StaleReadsTarget target = new StaleReadsTarget();

        Thread writer = new Thread(() -> {
            target.intVal = 42;
            target.longVal = 99L;
            target.boolVal = true;
            target.doubleVal = 3.5;
            target.strVal = "updated";
            staticVal = 77;
        }, "stale-writer");

        final StringBuilder trace = new StringBuilder();
        Thread reader = new Thread(() -> {
            try {
                Thread.sleep(10);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                return;
            }
            for (int i = 0; i < 12; i++) {
                if (i > 0) {
                    trace.append('|');
                }
                trace.append(target.intVal)
                        .append(',').append(target.longVal)
                        .append(',').append(target.boolVal)
                        .append(',').append(target.doubleVal)
                        .append(',').append(target.strVal)
                        .append(',').append(staticVal);
            }
        }, "stale-reader");

        writer.start();
        reader.start();
        writer.join();
        reader.join();
        return trace.toString();
    }

    public static void runProperlySynchronizedSuite() throws InterruptedException {
        // 1. volatile publish/observe
        final StaleReadsTarget tVol = new StaleReadsTarget();
        Thread wVol = new Thread(() -> {
            tVol.intVal = 11;
            tVol.longVal = 111L;
            tVol.volFlag = 1;
        });
        Thread rVol = new Thread(() -> {
            while (tVol.volFlag == 0) {
                Thread.yield();
            }
            assertEq(11, tVol.intVal, "volatile int");
            assertEq(111L, tVol.longVal, "volatile long");
        });
        wVol.start();
        rVol.start();
        wVol.join();
        rVol.join();

        // 2. synchronized monitor
        final StaleReadsTarget tSync = new StaleReadsTarget();
        Thread wSync = new Thread(() -> {
            synchronized (tSync.monitor) {
                tSync.boolVal = true;
                tSync.doubleVal = 2.5;
                tSync.syncReady = true;
                tSync.monitor.notifyAll();
            }
        });
        Thread rSync = new Thread(() -> {
            synchronized (tSync.monitor) {
                while (!tSync.syncReady) {
                    try {
                        tSync.monitor.wait();
                    } catch (InterruptedException e) {
                        Thread.currentThread().interrupt();
                        return;
                    }
                }
                assertEq(true, tSync.boolVal, "synchronized boolean");
                assertEq(2.5, tSync.doubleVal, "synchronized double");
            }
        });
        wSync.start();
        rSync.start();
        wSync.join();
        rSync.join();

        // 3. ReentrantLock
        final StaleReadsTarget tLock = new StaleReadsTarget();
        Thread wLock = new Thread(() -> {
            tLock.lock.lock();
            try {
                tLock.strVal = "locked";
                tLock.lockReady = true;
            } finally {
                tLock.lock.unlock();
            }
        });
        Thread rLock = new Thread(() -> {
            while (true) {
                tLock.lock.lock();
                try {
                    if (tLock.lockReady) {
                        assertEq("locked", tLock.strVal, "ReentrantLock String");
                        return;
                    }
                } finally {
                    tLock.lock.unlock();
                }
                Thread.yield();
            }
        });
        wLock.start();
        rLock.start();
        wLock.join();
        rLock.join();

        // 4. AtomicBoolean.set / get
        final StaleReadsTarget tAtomBool = new StaleReadsTarget();
        Thread wAtomBool = new Thread(() -> {
            tAtomBool.intVal = 44;
            tAtomBool.atomFlag.set(true);
        });
        Thread rAtomBool = new Thread(() -> {
            while (!tAtomBool.atomFlag.get()) {
                Thread.yield();
            }
            assertEq(44, tAtomBool.intVal, "AtomicBoolean int");
        });
        wAtomBool.start();
        rAtomBool.start();
        wAtomBool.join();
        rAtomBool.join();

        // 5. AtomicInteger.compareAndSet / get
        final StaleReadsTarget tAtomCas = new StaleReadsTarget();
        Thread wAtomCas = new Thread(() -> {
            tAtomCas.longVal = 555L;
            if (!tAtomCas.atomCas.compareAndSet(0, 1)) {
                throw new AssertionError("Expected CAS 0->1 to succeed");
            }
        });
        Thread rAtomCas = new Thread(() -> {
            while (tAtomCas.atomCas.get() == 0) {
                Thread.yield();
            }
            assertEq(555L, tAtomCas.longVal, "AtomicInteger CAS long");
        });
        wAtomCas.start();
        rAtomCas.start();
        wAtomCas.join();
        rAtomCas.join();

        // 6. Thread.start / join
        final StaleReadsTarget tJoin = new StaleReadsTarget();
        tJoin.intVal = 66;
        staticVal = 666;
        Thread child = new Thread(() -> {
            assertEq(66, tJoin.intVal, "Thread.start int");
            assertEq(666, staticVal, "Thread.start static");
            tJoin.intVal = 67;
            staticVal = 677;
        });
        child.start();
        child.join();
        assertEq(67, tJoin.intVal, "Thread.join int");
        assertEq(677, staticVal, "Thread.join static");

        // 7. LockSupport.unpark / park
        final StaleReadsTarget tPark = new StaleReadsTarget();
        Thread rPark = new Thread(() -> {
            LockSupport.park();
            assertEq(9.5, tPark.doubleVal, "LockSupport double");
            assertEq("unparked", tPark.strVal, "LockSupport String");
        });
        rPark.start();
        Thread wPark = new Thread(() -> {
            tPark.doubleVal = 9.5;
            tPark.strVal = "unparked";
            LockSupport.unpark(rPark);
        });
        wPark.start();
        wPark.join();
        rPark.join();
    }

    public static boolean runLazyCleaner() throws InterruptedException {
        ReferenceQueue<Object> queue = new ReferenceQueue<>();
        Object referent = new Object();
        WeakReference<Object> weakRef = new WeakReference<>(referent, queue);
        boolean[] cleaned = {false};
        boolean[] isRewindThread = {false};
        Thread cleaner = new Thread(() -> {
            isRewindThread[0] = "dev.rewind.rt.RewindThread".equals(Thread.currentThread().getClass().getName());
            while (true) {
                try {
                    Reference<?> r = queue.remove(50);
                    if (r != null) {
                        cleaned[0] = (r == weakRef);
                        return;
                    }
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                    return;
                }
            }
        }, "lazy-cleaner");
        cleaner.setDaemon(true);
        cleaner.start();

        Thread.sleep(20);
        if (!weakRef.enqueue()) {
            throw new AssertionError("Expected WeakReference.enqueue() to succeed");
        }
        cleaner.join();
        if (!isRewindThread[0]) {
            throw new AssertionError("Daemon cleaner did not run on RewindThread");
        }
        return cleaned[0];
    }

    private static void assertEq(Object expected, Object actual, String label) {
        if (expected == null ? actual != null : !expected.equals(actual)) {
            throw new AssertionError(label + ": expected=" + expected + " actual=" + actual);
        }
    }
}
