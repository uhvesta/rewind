package dev.rewind.examples;

import org.junit.jupiter.api.Tag;
import org.junit.jupiter.api.Test;

import java.util.HashMap;
import java.util.Map;

import static org.junit.jupiter.api.Assertions.assertEquals;

public class CacheTest {
    private Map<String, String> cache;
    private int loads;

    @Test
    @Tag("buggy")
    public void cacheBuggy() throws InterruptedException {
        cache = new HashMap<>();
        loads = 0;
        Runnable getOrLoad = () -> {
            if (!cache.containsKey("item")) {
                loads++;
                cache.put("item", "value");
            }
        };
        Thread t1 = new Thread(getOrLoad);
        Thread t2 = new Thread(getOrLoad);
        t1.start();
        t2.start();
        t1.join();
        t2.join();
        assertEquals(1, loads, "cache check-then-act loaded item multiple times");
        assertEquals("value", cache.get("item"));
    }

    @Test
    public void cacheFixed() throws InterruptedException {
        cache = new HashMap<>();
        loads = 0;
        Runnable getOrLoad = () -> {
            synchronized (cache) {
                if (!cache.containsKey("item")) {
                    loads++;
                    cache.put("item", "value");
                }
            }
        };
        Thread t1 = new Thread(getOrLoad);
        Thread t2 = new Thread(getOrLoad);
        t1.start();
        t2.start();
        t1.join();
        t2.join();
        assertEquals(1, loads);
        assertEquals("value", cache.get("item"));
    }
}
