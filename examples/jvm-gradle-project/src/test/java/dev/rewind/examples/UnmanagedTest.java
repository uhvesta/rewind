package dev.rewind.examples;

import org.junit.jupiter.api.Tag;
import org.junit.jupiter.api.Test;

import java.util.concurrent.CompletableFuture;
import java.util.concurrent.LinkedBlockingQueue;

import static org.junit.jupiter.api.Assertions.assertEquals;

public class UnmanagedTest {
    private int shared = 0;

    @Test
    @Tag("buggy")
    public void unmanagedBlocking() throws InterruptedException {
        LinkedBlockingQueue<String> queue = new LinkedBlockingQueue<>();
        // Blocks on uninstrumented java.util.concurrent queue until watchdog triggers
        queue.take();
    }

    @Test
    @Tag("buggy")
    public void unmanagedThread() throws Exception {
        // CompletableFuture.runAsync uses ForkJoinPool.commonPool worker (unmanaged thread)
        CompletableFuture.runAsync(() -> shared++).get();
    }

    @Test
    public void managedThreadPasses() throws InterruptedException {
        shared = 0;
        Thread t = new Thread(() -> shared = 42);
        t.start();
        t.join();
        assertEquals(42, shared);
    }
}
