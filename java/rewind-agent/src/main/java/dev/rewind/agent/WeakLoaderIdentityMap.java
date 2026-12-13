package dev.rewind.agent;

import java.lang.ref.Reference;
import java.lang.ref.ReferenceQueue;
import java.lang.ref.WeakReference;
import java.util.concurrent.ConcurrentHashMap;

/**
 * Per-class-loader cache keyed by loader identity and held weakly.
 *
 * <p>{@link java.util.WeakHashMap} keys by {@code equals}/{@code hashCode}, which a custom loader may
 * override; two distinct loaders that compare equal would then share type metadata from different class
 * universes. Values must not reference the loader strongly.
 */
final class WeakLoaderIdentityMap<V> {
    interface Factory<V> {
        V create();
    }

    private static final class Key extends WeakReference<ClassLoader> {
        private final int hash;

        Key(ClassLoader loader, ReferenceQueue<ClassLoader> queue) {
            super(loader, queue);
            this.hash = System.identityHashCode(loader);
        }

        @Override
        public int hashCode() {
            return hash;
        }

        @Override
        public boolean equals(Object o) {
            if (this == o) {
                return true;
            }
            if (!(o instanceof Key)) {
                return false;
            }
            ClassLoader mine = get();
            return mine != null && mine == ((Key) o).get();
        }
    }

    private final ConcurrentHashMap<Key, V> map = new ConcurrentHashMap<Key, V>();
    private final ReferenceQueue<ClassLoader> queue = new ReferenceQueue<ClassLoader>();

    V computeIfAbsent(ClassLoader loader, Factory<V> factory) {
        expungeStale();
        Key lookup = new Key(loader, null);
        V existing = map.get(lookup);
        if (existing != null) {
            return existing;
        }
        V created = factory.create();
        V raced = map.putIfAbsent(new Key(loader, queue), created);
        return raced != null ? raced : created;
    }

    int size() {
        expungeStale();
        return map.size();
    }

    private void expungeStale() {
        Reference<? extends ClassLoader> ref;
        while ((ref = queue.poll()) != null) {
            map.remove(ref);
        }
    }
}
