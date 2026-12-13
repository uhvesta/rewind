// F-JVMSEM-03: an instrumented `synchronized` must hold the REAL JVM monitor of the object, as seen by code that
// is not rewritten (reflection, uninstrumented callers). Only `inactive` is checked: inside an active session a
// managed thread holds a private token while the scheduler's virtual monitor models the lock, so reflective
// Thread.holdsLock is false there. That remaining gap is documented in
// ledger/F-JVMSEM-03-synchronized-loses-real-jvm-monitor.md.
// semdiff-modes: inactive

import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;

public class MonitorOwnership {
    static final Object A = new Object();
    static final Object B = new Object();
    static final Method HOLDS;
    static final Method NOTIFY_ALL;
    static final Method NOTIFY;

    static {
        try {
            HOLDS = Thread.class.getMethod("holdsLock", Object.class);
            NOTIFY_ALL = Object.class.getMethod("notifyAll");
            NOTIFY = Object.class.getMethod("notify");
        } catch (NoSuchMethodException e) {
            throw new ExceptionInInitializerError(e);
        }
    }

    static boolean reflectHolds(Object o) throws Exception {
        return ((Boolean) HOLDS.invoke(null, o)).booleanValue();
    }

    static String both(Object o) throws Exception {
        return reflectHolds(o) + "/" + Thread.holdsLock(o);
    }

    static synchronized String staticSync() throws Exception {
        return both(MonitorOwnership.class);
    }

    synchronized String instSync() throws Exception {
        return both(this);
    }

    String block() throws Exception {
        synchronized (this) {
            return both(this);
        }
    }

    String nested() throws Exception {
        synchronized (A) {
            synchronized (B) {
                return both(A) + " " + both(B);
            }
        }
    }

    synchronized String reentrant() throws Exception {
        synchronized (this) {
            synchronized (this) {
                return both(this);
            }
        }
    }

    synchronized void throwInside() {
        throw new IllegalStateException("boom");
    }

    void throwInsideBlock() {
        synchronized (A) {
            throw new IllegalStateException("boom");
        }
    }

    static String reflectNotify(Object o) {
        try {
            NOTIFY_ALL.invoke(o);
            return "ok";
        } catch (InvocationTargetException e) {
            return "THREW " + e.getCause().getClass().getSimpleName();
        } catch (Exception e) {
            return "ERR " + e;
        }
    }

    public static void main(String[] args) throws Exception {
        MonitorOwnership m = new MonitorOwnership();
        System.out.println("SEMDIFF static " + staticSync());
        System.out.println("SEMDIFF inst " + m.instSync());
        System.out.println("SEMDIFF block " + m.block());
        System.out.println("SEMDIFF nested " + m.nested());
        System.out.println("SEMDIFF reentrant " + m.reentrant());
        System.out.println("SEMDIFF after " + both(m) + " " + both(A) + " " + both(B) + " " + both(MonitorOwnership.class));
        try {
            m.throwInside();
        } catch (IllegalStateException e) {
            System.out.println("SEMDIFF afterThrowMethod " + both(m));
        }
        try {
            m.throwInsideBlock();
        } catch (IllegalStateException e) {
            System.out.println("SEMDIFF afterThrowBlock " + both(A));
        }
        String held;
        synchronized (m) {
            held = reflectNotify(m);
        }
        System.out.println("SEMDIFF reflectNotifyHeld " + held);
        System.out.println("SEMDIFF reflectNotifyFree " + reflectNotify(m));

        // wait(1)/notifyAll handshake: the notifier reaches the monitor only through reflection.
        final Object lock = new Object();
        final boolean[] state = new boolean[2]; // [0] waiterReady, [1] go
        Thread waiter = new Thread(new Runnable() {
            public void run() {
                synchronized (lock) {
                    state[0] = true;
                    while (!state[1]) {
                        try {
                            lock.wait(1);
                        } catch (InterruptedException e) {
                            return;
                        }
                    }
                }
            }
        });
        waiter.start();
        boolean ready = false;
        while (!ready) {
            synchronized (lock) {
                ready = state[0];
            }
            Thread.yield();
        }
        synchronized (lock) {
            state[1] = true;
            NOTIFY.invoke(lock);
            NOTIFY_ALL.invoke(lock);
        }
        waiter.join();
        System.out.println("SEMDIFF handshake done " + state[1]);
    }
}
