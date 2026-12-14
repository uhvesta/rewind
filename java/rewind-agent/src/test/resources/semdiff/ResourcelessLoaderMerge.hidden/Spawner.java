import java.util.concurrent.locks.ReentrantLock;

// Needs the B/C merge too, so when defined before them it stays uninstrumented while it starts threads and locks.
public class Spawner implements Runnable {
    private static final ReentrantLock LOCK = new ReentrantLock();
    private static final Object MONITOR = new Object();
    private static int lockTotal;
    private static int monitorTotal;
    private final boolean choose;

    private Spawner(boolean choose) {
        this.choose = choose;
    }

    @Override
    public void run() {
        Base b = choose ? new B() : new C();
        LOCK.lock();
        try {
            lockTotal += b.n();
        } finally {
            LOCK.unlock();
        }
        synchronized (MONITOR) {
            Base c = choose ? new C() : new B();
            monitorTotal += c.n() * 100;
        }
    }

    public static int go() throws InterruptedException {
        Thread t1 = new Thread(new Spawner(true));
        Thread t2 = new Thread(new Spawner(false));
        t1.start();
        t2.start();
        t1.join();
        t2.join();
        LOCK.lock();
        try {
            synchronized (MONITOR) {
                return lockTotal + monitorTotal;
            }
        } finally {
            LOCK.unlock();
        }
    }
}
