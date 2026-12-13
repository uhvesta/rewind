// semdiff-modes: inactive,active
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;

// Thread subclass bodies under the scheduler (F-JVMSEM-10 / A1:BC-10). All output is schedule-independent.
public class ThreadSuperRun {
    static final String P = "SEMDIFF ";

    static volatile boolean published;
    static int plain;

    static class Worker extends Thread {
        Worker(Runnable r) { super(r); }
        @Override public void run() {
            super.run();
            Thread.yield();
            plain++;
            Thread.yield();
            published = true;
        }
    }

    static volatile String caught2 = "none";
    static volatile boolean after2;

    static class Catcher extends Thread {
        Catcher(Runnable r) { super(r); }
        @Override public void run() {
            try {
                super.run();
                after2 = true;
            } catch (IllegalStateException e) {
                caught2 = e.getMessage();
            }
        }
    }

    static int direct3;

    static class Direct extends Thread {
        Direct(Runnable r) { super(r); }
        @Override public void run() {
            super.run();
            direct3 += 10;
        }
    }

    static final List<String> order4 = Collections.synchronizedList(new ArrayList<String>());

    static class A extends Thread {
        A(Runnable r) { super(r); }
        @Override public void run() {
            order4.add("A-before");
            super.run();
            Thread.yield();
            order4.add("A-after");
        }
    }

    static class B extends A {
        B(Runnable r) { super(r); }
        @Override public void run() {
            order4.add("B-before");
            super.run();
            Thread.yield();
            order4.add("B-after");
        }
    }

    static volatile String seen5 = "none";
    static volatile boolean handlerDone5;

    static class Thrower extends Thread {
        Thrower(String name) { super(name); }
        @Override public void run() {
            Thread.yield();
            throw new IllegalArgumentException("boom5");
        }
    }

    static volatile String seen6 = "none";
    static volatile boolean after6;

    static class Passer extends Thread {
        Passer(String name, Runnable r) { super(r, name); }
        @Override public void run() {
            super.run();
            after6 = true;
        }
    }

    static volatile int inner7;
    static volatile boolean outerDone7;

    public static void main(String[] args) throws Exception {
        // (1) override continues after super.run(); join() must wait for the whole override.
        Worker w = new Worker(new Runnable() { public void run() { Thread.yield(); } });
        w.start();
        w.join();
        System.out.println(P + "case1 publishedAfterJoin=" + published + " plain=" + plain + " alive=" + w.isAlive());

        // (2) override catches what the Runnable threw through super.run().
        Catcher c = new Catcher(new Runnable() { public void run() { Thread.yield(); throw new IllegalStateException("boom2"); } });
        c.start();
        c.join();
        System.out.println(P + "case2 caught=" + caught2 + " codeAfterSuperRan=" + after2);

        // (3) direct synchronous run() calls from main on unstarted Thread objects.
        final int[] ran = new int[1];
        Direct d = new Direct(new Runnable() { public void run() { ran[0]++; } });
        d.run();
        Thread plainThread = new Thread(new Runnable() { public void run() { ran[0] += 100; } });
        plainThread.run();
        String caught3 = "none";
        try {
            new Thread(new Runnable() { public void run() { throw new UnsupportedOperationException("boom3"); } }).run();
        } catch (UnsupportedOperationException e) {
            caught3 = e.getMessage();
        }
        Thread.yield();
        final int[] later = new int[1];
        Thread t3 = new Thread(new Runnable() { public void run() { Thread.yield(); later[0] = 7; } });
        t3.start();
        Thread.yield();
        t3.join();
        System.out.println(P + "case3 ran=" + ran[0] + " direct=" + direct3 + " caught=" + caught3 + " later=" + later[0]
                + " dState=" + d.getState() + " t3Alive=" + t3.isAlive());

        // (4) two-level hierarchy, each level calling super.run().
        B b = new B(new Runnable() { public void run() { Thread.yield(); order4.add("target"); } });
        b.start();
        b.join();
        System.out.println(P + "case4 order=" + order4);

        // (5) override throws; the uncaught-exception handler runs before join() returns.
        Thrower th = new Thrower("thrower5");
        th.setUncaughtExceptionHandler(new Thread.UncaughtExceptionHandler() {
            public void uncaughtException(Thread t, Throwable e) {
                seen5 = t.getName() + ":" + e.getClass().getSimpleName() + ":" + e.getMessage();
                handlerDone5 = true;
            }
        });
        th.start();
        th.join();
        System.out.println(P + "case5 seen=" + seen5 + " handlerDoneBeforeJoinReturned=" + handlerDone5);

        // (6) Runnable throws through super.run() and the override does not catch: handler sees it, override tail skipped.
        Passer ps = new Passer("passer6", new Runnable() { public void run() { throw new IllegalStateException("boom6"); } });
        ps.setUncaughtExceptionHandler(new Thread.UncaughtExceptionHandler() {
            public void uncaughtException(Thread t, Throwable e) {
                seen6 = t.getName() + ":" + e.getMessage();
            }
        });
        ps.start();
        ps.join();
        System.out.println(P + "case6 seen=" + seen6 + " codeAfterSuperRan=" + after6);

        // (7) a Thread subclass instance used as the Runnable of another thread.
        final Worker innerWorker = new Worker(new Runnable() { public void run() { inner7++; } }) {
            @Override public void run() {
                super.run();
                Thread.yield();
                inner7 += 10;
            }
        };
        Thread outer = new Thread(innerWorker) {
            @Override public void run() {
                super.run();
                Thread.yield();
                outerDone7 = true;
            }
        };
        outer.start();
        outer.join();
        System.out.println(P + "case7 inner=" + inner7 + " outerDone=" + outerDone7 + " innerState=" + innerWorker.getState());

        // (8) override throws, no handler of its own: the default handler sees it before join() returns.
        final AtomicInteger defaultCalls = new AtomicInteger();
        final AtomicReference<String> defaultSeen = new AtomicReference<String>("none");
        Thread.UncaughtExceptionHandler previous = Thread.getDefaultUncaughtExceptionHandler();
        Thread.setDefaultUncaughtExceptionHandler(new Thread.UncaughtExceptionHandler() {
            public void uncaughtException(Thread t, Throwable e) {
                defaultSeen.set(t.getName() + ":" + e.getMessage());
                defaultCalls.incrementAndGet();
            }
        });
        try {
            Thrower viaDefault = new Thrower("default8");
            viaDefault.start();
            viaDefault.join();
            System.out.println(P + "case8 seen=" + defaultSeen.get() + " calls=" + defaultCalls.get());

            // (9) the thread's handler itself throws: called once, its exception ignored (default handler not called).
            final AtomicInteger handlerCalls = new AtomicInteger();
            Thrower viaThrowing = new Thrower("throwing9");
            viaThrowing.setUncaughtExceptionHandler(new Thread.UncaughtExceptionHandler() {
                public void uncaughtException(Thread t, Throwable e) {
                    handlerCalls.incrementAndGet();
                    throw new RuntimeException("handler failed");
                }
            });
            viaThrowing.start();
            viaThrowing.join();
            System.out.println(P + "case9 handlerCalls=" + handlerCalls.get() + " defaultCalls=" + defaultCalls.get());
        } finally {
            Thread.setDefaultUncaughtExceptionHandler(previous);
        }
    }
}
