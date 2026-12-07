package dev.rewind.examples;

public class CounterExample {
    private int count;
    private final Object lock = new Object();

    public void counterBuggy() throws InterruptedException {
        count = 0;
        Runnable inc = () -> {
            for (int i = 0; i < 10; i++) {
                int tmp = count;
                count = tmp + 1;
            }
        };
        Thread t1 = new Thread(inc);
        Thread t2 = new Thread(inc);
        t1.start();
        t2.start();
        t1.join();
        t2.join();
        if (count != 20) {
            throw new AssertionError("Lost update in unsynchronized counter: expected 20, got " + count);
        }
    }

    public void counterFixed() throws InterruptedException {
        count = 0;
        Runnable inc = () -> {
            for (int i = 0; i < 10; i++) {
                synchronized (lock) {
                    int tmp = count;
                    count = tmp + 1;
                }
            }
        };
        Thread t1 = new Thread(inc);
        Thread t2 = new Thread(inc);
        t1.start();
        t2.start();
        t1.join();
        t2.join();
        if (count != 20) {
            throw new AssertionError("Expected 20, got " + count);
        }
    }

    public static void main(String[] args) throws InterruptedException {
        new CounterExample().counterFixed();
    }
}
