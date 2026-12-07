package dev.rewind.examples;

import org.junit.jupiter.api.Tag;
import org.junit.jupiter.api.Test;

import static org.junit.jupiter.api.Assertions.assertEquals;

public class CounterTest {
    private int count;
    private final Object lock = new Object();

    @Test
    @Tag("buggy")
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
        assertEquals(20, count, "lost update in unsynchronized counter");
    }

    @Test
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
        assertEquals(20, count);
    }
}
