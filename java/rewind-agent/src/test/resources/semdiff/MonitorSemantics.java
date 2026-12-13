// F-JVMSEM-03: `synchronized` semantics that must be identical with the scheduler inactive (real JVM monitors)
// and active (virtual monitor model). Output does not depend on the interleaving.
// semdiff-modes: inactive,active

import java.util.ArrayList;
import java.util.List;

public class MonitorSemantics {
    interface Counter {
        void inc();

        int get();
    }

    static final class StaticCounter implements Counter {
        static int value;

        static synchronized void bump() {
            value++;
        }

        public void inc() {
            bump();
        }

        public int get() {
            synchronized (StaticCounter.class) {
                return value;
            }
        }
    }

    static final class InstanceCounter implements Counter {
        private int value;

        public synchronized void inc() {
            value++;
        }

        public synchronized int get() {
            return value;
        }
    }

    static final class BlockCounter implements Counter {
        private final Object lock = new Object();
        private int value;

        public void inc() {
            synchronized (lock) {
                int v = value;
                Thread.yield();
                value = v + 1;
            }
        }

        public int get() {
            synchronized (lock) {
                return value;
            }
        }
    }

    static final class BoundedBuffer {
        private final int[] items = new int[2];
        private int head;
        private int count;

        synchronized void put(int x) throws InterruptedException {
            while (count == items.length) {
                wait();
            }
            items[(head + count) % items.length] = x;
            count++;
            notifyAll();
        }

        synchronized int take() throws InterruptedException {
            while (count == 0) {
                wait();
            }
            int x = items[head];
            head = (head + 1) % items.length;
            count--;
            notifyAll();
            return x;
        }
    }

    static int hammer(final Counter c, int threads, final int perThread) throws InterruptedException {
        List<Thread> ts = new ArrayList<Thread>();
        for (int t = 0; t < threads; t++) {
            Thread th = new Thread(new Runnable() {
                public void run() {
                    for (int i = 0; i < perThread; i++) {
                        c.inc();
                    }
                }
            });
            ts.add(th);
            th.start();
        }
        for (Thread th : ts) {
            th.join();
        }
        return c.get();
    }

    synchronized void throwInside() {
        throw new IllegalStateException("boom");
    }

    String nestedReentrant(Object a, Object b) {
        synchronized (a) {
            synchronized (b) {
                synchronized (a) {
                    return Thread.holdsLock(a) + "/" + Thread.holdsLock(b);
                }
            }
        }
    }

    public static void main(String[] args) throws Exception {
        System.out.println("SEMDIFF static " + hammer(new StaticCounter(), 3, 20));
        System.out.println("SEMDIFF instance " + hammer(new InstanceCounter(), 3, 20));
        System.out.println("SEMDIFF block " + hammer(new BlockCounter(), 3, 20));

        final BoundedBuffer buf = new BoundedBuffer();
        final int[] sum = new int[1];
        Thread producer = new Thread(new Runnable() {
            public void run() {
                try {
                    for (int i = 1; i <= 10; i++) {
                        buf.put(i);
                    }
                } catch (InterruptedException e) {
                    throw new RuntimeException(e);
                }
            }
        });
        Thread consumer = new Thread(new Runnable() {
            public void run() {
                try {
                    for (int i = 0; i < 10; i++) {
                        sum[0] += buf.take();
                    }
                } catch (InterruptedException e) {
                    throw new RuntimeException(e);
                }
            }
        });
        producer.start();
        consumer.start();
        producer.join();
        consumer.join();
        System.out.println("SEMDIFF buffer sum " + sum[0]);

        final MonitorSemantics m = new MonitorSemantics();
        try {
            m.throwInside();
        } catch (IllegalStateException e) {
            System.out.println("SEMDIFF threw " + e.getMessage() + " held=" + Thread.holdsLock(m));
        }
        final String[] other = new String[1];
        Thread second = new Thread(new Runnable() {
            public void run() {
                synchronized (m) {
                    other[0] = "entered held=" + Thread.holdsLock(m);
                }
            }
        });
        second.start();
        second.join();
        System.out.println("SEMDIFF second " + other[0]);

        Object a = new Object();
        Object b = new Object();
        System.out.println("SEMDIFF nested " + m.nestedReentrant(a, b) + " after=" + Thread.holdsLock(a) + "/" + Thread.holdsLock(b));
        synchronized (MonitorSemantics.class) {
            System.out.println("SEMDIFF classLock " + Thread.holdsLock(MonitorSemantics.class));
        }
        synchronized (m) {
            System.out.println("SEMDIFF thisLock " + Thread.holdsLock(m) + " other=" + Thread.holdsLock(a));
        }
        System.out.println("SEMDIFF outside " + Thread.holdsLock(m) + "/" + Thread.holdsLock(MonitorSemantics.class));
    }
}
