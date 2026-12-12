package dev.rewind.rt;

import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Comparator;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.TreeMap;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.atomic.AtomicLong;

/**
 * Opt-in Java/JNI boundary observer.
 * Records native library loads, declared {@code native} methods, and calls across
 * JNI / native-backed JDK boundaries ({@code Unsafe}, {@code FileDescriptor},
 * {@code ProcessBuilder}, {@code Socket}/{@code SocketChannel}, and user-declared natives)
 * without replacing {@code @CallerSensitive} library-loading frames.
 *
 * <p>Zero external dependencies outside {@code java.base}; Java 8 compatible.
 */
public final class RewindJniObserver {

    private static volatile Boolean testOverride;

    private static final ConcurrentHashMap<String, Boolean> DECLARED_NATIVES =
            new ConcurrentHashMap<String, Boolean>();
    private static final ConcurrentHashMap<LibraryLoadKey, AtomicLong> LOADED_LIBRARIES =
            new ConcurrentHashMap<LibraryLoadKey, AtomicLong>();
    private static final ConcurrentHashMap<NativeBoundaryKey, AtomicLong> NATIVE_CALLS =
            new ConcurrentHashMap<NativeBoundaryKey, AtomicLong>();

    private RewindJniObserver() {
    }

    public static boolean isEnabled() {
        Boolean override = testOverride;
        if (override != null) {
            return override.booleanValue();
        }
        return Boolean.getBoolean("rewind.jniObserve")
                || "true".equalsIgnoreCase(System.getenv("REWIND_JNI_OBSERVE"))
                || Boolean.getBoolean("rewind.blindspot")
                || "true".equalsIgnoreCase(System.getenv("REWIND_BLINDSPOT"));
    }

    public static void setEnabledForTest(Boolean enabled) {
        testOverride = enabled;
    }

    public static void resetForSession() {
        LOADED_LIBRARIES.clear();
        NATIVE_CALLS.clear();
    }

    public static void registerDeclaredNative(String owner, String methodName, String descriptor) {
        if (owner == null || methodName == null || descriptor == null) {
            return;
        }
        DECLARED_NATIVES.put(declaredNativeKey(owner, methodName, descriptor), Boolean.TRUE);
    }

    public static boolean isDeclaredNative(String owner, String methodName, String descriptor) {
        if (owner == null || methodName == null || descriptor == null) {
            return false;
        }
        return Boolean.TRUE.equals(DECLARED_NATIVES.get(declaredNativeKey(owner, methodName, descriptor)));
    }

    public static void onLibraryLoad(String method, String library, String loc) {
        if (!isEnabled()) {
            return;
        }
        LibraryLoadKey key = new LibraryLoadKey(nonNull(method), nonNull(library), nonNull(loc));
        AtomicLong counter = LOADED_LIBRARIES.get(key);
        if (counter == null) {
            AtomicLong fresh = new AtomicLong(0L);
            AtomicLong prev = LOADED_LIBRARIES.putIfAbsent(key, fresh);
            counter = prev != null ? prev : fresh;
        }
        counter.incrementAndGet();
    }

    public static void onNativeBoundary(
            String category,
            String owner,
            String methodName,
            String descriptor,
            String loc
    ) {
        if (!isEnabled()) {
            return;
        }
        NativeBoundaryKey key = new NativeBoundaryKey(
                nonNull(category),
                nonNull(owner),
                nonNull(methodName),
                nonNull(descriptor),
                nonNull(loc)
        );
        AtomicLong counter = NATIVE_CALLS.get(key);
        if (counter == null) {
            AtomicLong fresh = new AtomicLong(0L);
            AtomicLong prev = NATIVE_CALLS.putIfAbsent(key, fresh);
            counter = prev != null ? prev : fresh;
        }
        counter.incrementAndGet();
    }

    public static String formatObservationsJson() {
        List<LibraryLoadEntry> libs = new ArrayList<LibraryLoadEntry>(LOADED_LIBRARIES.size());
        long totalLibraryLoads = 0L;
        for (Map.Entry<LibraryLoadKey, AtomicLong> e : LOADED_LIBRARIES.entrySet()) {
            long count = e.getValue().get();
            totalLibraryLoads += count;
            libs.add(new LibraryLoadEntry(e.getKey(), count));
        }
        Collections.sort(libs, new Comparator<LibraryLoadEntry>() {
            @Override
            public int compare(LibraryLoadEntry a, LibraryLoadEntry b) {
                int c = a.key.method.compareTo(b.key.method);
                if (c != 0) return c;
                c = a.key.library.compareTo(b.key.library);
                if (c != 0) return c;
                return a.key.loc.compareTo(b.key.loc);
            }
        });

        List<NativeBoundaryEntry> calls = new ArrayList<NativeBoundaryEntry>(NATIVE_CALLS.size());
        long totalNativeCalls = 0L;
        Map<String, Long> categoryTotals = new TreeMap<String, Long>();
        for (Map.Entry<NativeBoundaryKey, AtomicLong> e : NATIVE_CALLS.entrySet()) {
            long count = e.getValue().get();
            totalNativeCalls += count;
            NativeBoundaryKey k = e.getKey();
            calls.add(new NativeBoundaryEntry(k, count));
            Long prev = categoryTotals.get(k.category);
            categoryTotals.put(k.category, Long.valueOf((prev != null ? prev.longValue() : 0L) + count));
        }
        Collections.sort(calls, new Comparator<NativeBoundaryEntry>() {
            @Override
            public int compare(NativeBoundaryEntry a, NativeBoundaryEntry b) {
                int c = a.key.category.compareTo(b.key.category);
                if (c != 0) return c;
                c = a.key.owner.compareTo(b.key.owner);
                if (c != 0) return c;
                c = a.key.methodName.compareTo(b.key.methodName);
                if (c != 0) return c;
                c = a.key.descriptor.compareTo(b.key.descriptor);
                if (c != 0) return c;
                return a.key.loc.compareTo(b.key.loc);
            }
        });

        List<String> declared = new ArrayList<String>(DECLARED_NATIVES.keySet());
        Collections.sort(declared);

        StringBuilder sb = new StringBuilder(512);
        sb.append("{\n");
        sb.append("  \"schemaVersion\": \"rewind-jni-observations/v1\",\n");
        sb.append("  \"enabled\": ").append(isEnabled()).append(",\n");

        sb.append("  \"loadedLibraries\": [");
        if (!libs.isEmpty()) {
            sb.append('\n');
            for (int i = 0; i < libs.size(); i++) {
                LibraryLoadEntry entry = libs.get(i);
                sb.append("    {\"method\": ");
                EventLog.appendJsonString(sb, entry.key.method);
                sb.append(", \"library\": ");
                EventLog.appendJsonString(sb, entry.key.library);
                sb.append(", \"loc\": ");
                EventLog.appendJsonString(sb, entry.key.loc);
                sb.append(", \"count\": ").append(entry.count).append('}');
                if (i + 1 < libs.size()) {
                    sb.append(',');
                }
                sb.append('\n');
            }
            sb.append("  ");
        }
        sb.append("],\n");

        sb.append("  \"nativeCalls\": [");
        if (!calls.isEmpty()) {
            sb.append('\n');
            for (int i = 0; i < calls.size(); i++) {
                NativeBoundaryEntry entry = calls.get(i);
                sb.append("    {\"category\": ");
                EventLog.appendJsonString(sb, entry.key.category);
                sb.append(", \"owner\": ");
                EventLog.appendJsonString(sb, entry.key.owner);
                sb.append(", \"method\": ");
                EventLog.appendJsonString(sb, entry.key.methodName);
                sb.append(", \"descriptor\": ");
                EventLog.appendJsonString(sb, entry.key.descriptor);
                sb.append(", \"loc\": ");
                EventLog.appendJsonString(sb, entry.key.loc);
                sb.append(", \"count\": ").append(entry.count).append('}');
                if (i + 1 < calls.size()) {
                    sb.append(',');
                }
                sb.append('\n');
            }
            sb.append("  ");
        }
        sb.append("],\n");

        sb.append("  \"declaredNativeMethods\": [");
        if (!declared.isEmpty()) {
            sb.append('\n');
            for (int i = 0; i < declared.size(); i++) {
                sb.append("    ");
                EventLog.appendJsonString(sb, declared.get(i));
                if (i + 1 < declared.size()) {
                    sb.append(',');
                }
                sb.append('\n');
            }
            sb.append("  ");
        }
        sb.append("],\n");

        sb.append("  \"summary\": {\n");
        sb.append("    \"totalLibraryLoads\": ").append(totalLibraryLoads).append(",\n");
        sb.append("    \"totalNativeCalls\": ").append(totalNativeCalls).append(",\n");
        sb.append("    \"uniqueNativeBoundaries\": ").append(calls.size()).append(",\n");
        sb.append("    \"categories\": {");
        if (!categoryTotals.isEmpty()) {
            int idx = 0;
            int size = categoryTotals.size();
            for (Map.Entry<String, Long> e : categoryTotals.entrySet()) {
                EventLog.appendJsonString(sb, e.getKey());
                sb.append(": ").append(e.getValue().longValue());
                if (++idx < size) {
                    sb.append(", ");
                }
            }
        }
        sb.append("}\n");
        sb.append("  }\n");
        sb.append("}\n");
        return sb.toString();
    }

    public static void writeObservationsIfEnabled(Path runDir) {
        if (!isEnabled()) {
            return;
        }
        String outProp = System.getProperty("rewind.jniObserveOut");
        Path outPath;
        if (outProp != null && !outProp.trim().isEmpty()) {
            outPath = Paths.get(outProp.trim());
        } else if (runDir != null) {
            outPath = runDir.resolve("jni-observations.json");
        } else {
            return;
        }
        try {
            Path parent = outPath.getParent();
            if (parent != null) {
                Files.createDirectories(parent);
            }
            RewindCompat.writeUtf8(outPath, formatObservationsJson());
        } catch (IOException ignored) {
        }
    }

    private static String declaredNativeKey(String owner, String methodName, String descriptor) {
        return owner + "#" + methodName + descriptor;
    }

    private static String nonNull(String s) {
        return s != null ? s : "";
    }

    private static final class LibraryLoadKey {
        final String method;
        final String library;
        final String loc;
        final int hash;

        LibraryLoadKey(String method, String library, String loc) {
            this.method = method;
            this.library = library;
            this.loc = loc;
            this.hash = Objects.hash(method, library, loc);
        }

        @Override
        public int hashCode() {
            return hash;
        }

        @Override
        public boolean equals(Object obj) {
            if (this == obj) return true;
            if (!(obj instanceof LibraryLoadKey)) return false;
            LibraryLoadKey other = (LibraryLoadKey) obj;
            return method.equals(other.method)
                    && library.equals(other.library)
                    && loc.equals(other.loc);
        }
    }

    private static final class LibraryLoadEntry {
        final LibraryLoadKey key;
        final long count;

        LibraryLoadEntry(LibraryLoadKey key, long count) {
            this.key = key;
            this.count = count;
        }
    }

    private static final class NativeBoundaryKey {
        final String category;
        final String owner;
        final String methodName;
        final String descriptor;
        final String loc;
        final int hash;

        NativeBoundaryKey(String category, String owner, String methodName, String descriptor, String loc) {
            this.category = category;
            this.owner = owner;
            this.methodName = methodName;
            this.descriptor = descriptor;
            this.loc = loc;
            this.hash = Objects.hash(category, owner, methodName, descriptor, loc);
        }

        @Override
        public int hashCode() {
            return hash;
        }

        @Override
        public boolean equals(Object obj) {
            if (this == obj) return true;
            if (!(obj instanceof NativeBoundaryKey)) return false;
            NativeBoundaryKey other = (NativeBoundaryKey) obj;
            return category.equals(other.category)
                    && owner.equals(other.owner)
                    && methodName.equals(other.methodName)
                    && descriptor.equals(other.descriptor)
                    && loc.equals(other.loc);
        }
    }

    private static final class NativeBoundaryEntry {
        final NativeBoundaryKey key;
        final long count;

        NativeBoundaryEntry(NativeBoundaryKey key, long count) {
            this.key = key;
            this.count = count;
        }
    }
}
