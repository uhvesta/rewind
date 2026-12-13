package dev.rewind.agent;

import org.junit.jupiter.api.Test;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotSame;
import static org.junit.jupiter.api.Assertions.assertSame;

/** A1:CL-04: loader caches are keyed by identity, never by a loader's own equals/hashCode. */
public class WeakLoaderIdentityMapTest {
    static final class EqualLoader extends ClassLoader {
        EqualLoader() {
            super(null);
        }

        @Override
        public boolean equals(Object o) {
            return o instanceof EqualLoader;
        }

        @Override
        public int hashCode() {
            return 42;
        }
    }

    @Test
    void equalButDistinctLoadersGetSeparateValues() {
        WeakLoaderIdentityMap<StringBuilder> map = new WeakLoaderIdentityMap<>();
        EqualLoader l1 = new EqualLoader();
        EqualLoader l2 = new EqualLoader();
        assertEquals(l1, l2);
        StringBuilder v1 = map.computeIfAbsent(l1, StringBuilder::new);
        StringBuilder v2 = map.computeIfAbsent(l2, StringBuilder::new);
        assertNotSame(v1, v2);
        assertSame(v1, map.computeIfAbsent(l1, StringBuilder::new), "same loader, same value");
        assertEquals(2, map.size());
    }
}
