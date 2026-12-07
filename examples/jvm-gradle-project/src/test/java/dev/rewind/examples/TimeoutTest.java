package dev.rewind.examples;

import org.junit.jupiter.api.Tag;
import org.junit.jupiter.api.Test;

import static org.junit.jupiter.api.Assertions.assertTrue;

public class TimeoutTest {
    private boolean done;

    @Test
    @Tag("buggy")
    public void timeoutBuggy() throws InterruptedException {
        done = false;
        Thread worker = new Thread(() -> {
            try {
                Thread.sleep(90);
                done = true;
            } catch (InterruptedException ignored) {
            }
        });
        worker.start();
        Thread.sleep(100);
        assertTrue(done, "worker did not finish within 100ms sleep");
    }

    @Test
    public void timeoutFixed() throws InterruptedException {
        done = false;
        Thread worker = new Thread(() -> {
            try {
                Thread.sleep(90);
                done = true;
            } catch (InterruptedException ignored) {
            }
        });
        worker.start();
        worker.join();
        assertTrue(done);
    }
}
