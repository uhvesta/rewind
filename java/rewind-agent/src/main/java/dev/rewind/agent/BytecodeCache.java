package dev.rewind.agent;

import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.AtomicMoveNotSupportedException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.StandardCopyOption;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.atomic.AtomicLong;

/**
 * Content-addressed L1 (in-memory) and L2 (on-disk) cache for ASM-transformed class bytecode.
 */
public final class BytecodeCache {

    private static final int MAX_L1_ENTRIES = 4096;
    private static final byte[] HEX_DIGITS = "0123456789abcdef".getBytes(StandardCharsets.US_ASCII);

    private static final ConcurrentHashMap<String, byte[]> L1 = new ConcurrentHashMap<>();
    private static final ConcurrentHashMap<String, String[]> DEPS_L1 = new ConcurrentHashMap<>();
    private static final String DEPS_HEADER = "rewind-bytecode-deps-v1";
    private static final AtomicLong HITS = new AtomicLong(0L);
    private static final AtomicLong MISSES = new AtomicLong(0L);

    private static final ThreadLocal<MessageDigest> SHA256 = ThreadLocal.withInitial(() -> {
        try {
            return MessageDigest.getInstance("SHA-256");
        } catch (NoSuchAlgorithmException e) {
            throw new IllegalStateException("SHA-256 unavailable", e);
        }
    });

    private BytecodeCache() {
    }

    public static boolean isEnabled() {
        String prop = System.getProperty("rewind.bytecodeCache");
        if (prop != null) {
            String trimmed = prop.trim();
            if ("false".equalsIgnoreCase(trimmed) || "0".equals(trimmed)) {
                return false;
            }
        }
        return true;
    }

    public static Path resolveCacheDir() {
        String prop = System.getProperty("rewind.bytecodeCacheDir");
        if (!isBlank(prop)) {
            return Paths.get(prop.trim());
        }
        String rewindHome = System.getenv("REWIND_HOME");
        if (!isBlank(rewindHome)) {
            return Paths.get(rewindHome.trim(), "cache", "bytecode");
        }
        return Paths.get(System.getProperty("user.home", "."), ".rewind", "cache", "bytecode");
    }

    private static boolean isBlank(String s) {
        if (s == null || s.isEmpty()) {
            return true;
        }
        for (int i = 0; i < s.length(); i++) {
            if (!Character.isWhitespace(s.charAt(i))) {
                return false;
            }
        }
        return true;
    }

    public static String computeKey(byte[] rawClassBytes, String agentVersion, String transformFlags) {
        MessageDigest md = SHA256.get();
        md.reset();
        if (rawClassBytes != null) {
            md.update(rawClassBytes);
        }
        md.update((byte) 0);
        if (agentVersion != null) {
            md.update(agentVersion.getBytes(StandardCharsets.UTF_8));
        }
        md.update((byte) 0);
        if (transformFlags != null) {
            md.update(transformFlags.getBytes(StandardCharsets.UTF_8));
        }
        return toLowerHex(md.digest());
    }

    public static byte[] get(String key) {
        if (key == null || key.isEmpty()) {
            MISSES.incrementAndGet();
            return null;
        }
        byte[] cached = L1.get(key);
        if (cached != null) {
            HITS.incrementAndGet();
            return cached;
        }
        if (isEnabled()) {
            try {
                Path dir = resolveCacheDir();
                if (Files.isDirectory(dir) && Files.isReadable(dir)) {
                    Path target = dir.resolve(key + ".class");
                    if (Files.isRegularFile(target) && Files.isReadable(target)) {
                        byte[] bytes = Files.readAllBytes(target);
                        if (hasClassMagic(bytes)) {
                            putL1(key, bytes);
                            HITS.incrementAndGet();
                            return bytes;
                        }
                    }
                }
            } catch (IOException | RuntimeException ignored) {
                // Fail gracefully on any cache read error
            }
        }
        MISSES.incrementAndGet();
        return null;
    }

    public static void put(String key, byte[] transformedBytes) {
        if (key == null || key.isEmpty() || transformedBytes == null || transformedBytes.length < 4) {
            return;
        }
        putL1(key, transformedBytes);
        if (!isEnabled()) {
            return;
        }
        Path tmp = null;
        try {
            Path dir = resolveCacheDir();
            Files.createDirectories(dir);
            Path target = dir.resolve(key + ".class");
            tmp = Files.createTempFile(dir, key + "-", ".tmp");
            Files.write(tmp, transformedBytes);
            try {
                Files.move(tmp, target, StandardCopyOption.ATOMIC_MOVE, StandardCopyOption.REPLACE_EXISTING);
            } catch (AtomicMoveNotSupportedException e) {
                Files.move(tmp, target, StandardCopyOption.REPLACE_EXISTING);
            }
            tmp = null;
        } catch (IOException | RuntimeException ignored) {
            // Ignore cache write failures gracefully
        } finally {
            if (tmp != null) {
                try {
                    Files.deleteIfExists(tmp);
                } catch (IOException | RuntimeException ignored) {
                }
            }
        }
    }

    /**
     * Key under which the transformation of the class with {@code baseKey} is stored when it consulted
     * exactly the dependencies {@code dependencyValues} (name to value, iterated in sorted order).
     */
    public static String dependencyKey(String baseKey, java.util.SortedMap<String, String> dependencyValues) {
        MessageDigest md = SHA256.get();
        md.reset();
        md.update("deps-v1".getBytes(StandardCharsets.UTF_8));
        md.update((byte) 0);
        md.update((baseKey != null ? baseKey : "").getBytes(StandardCharsets.UTF_8));
        for (java.util.Map.Entry<String, String> e : dependencyValues.entrySet()) {
            md.update((byte) 0);
            md.update(e.getKey().getBytes(StandardCharsets.UTF_8));
            md.update((byte) 1);
            md.update((e.getValue() != null ? e.getValue() : "").getBytes(StandardCharsets.UTF_8));
        }
        return toLowerHex(md.digest());
    }

    /** Dependency names recorded for {@code baseKey}, or null (counted as a miss) if none. */
    public static String[] getDependencyNames(String baseKey) {
        if (baseKey == null || baseKey.isEmpty()) {
            MISSES.incrementAndGet();
            return null;
        }
        String[] cached = DEPS_L1.get(baseKey);
        if (cached != null) {
            return cached;
        }
        if (isEnabled()) {
            try {
                Path target = resolveCacheDir().resolve(baseKey + ".deps");
                if (Files.isRegularFile(target) && Files.isReadable(target)) {
                    String text = new String(Files.readAllBytes(target), StandardCharsets.UTF_8);
                    if (text.startsWith(DEPS_HEADER + "\n")) {
                        String body = text.substring(DEPS_HEADER.length() + 1);
                        String[] names = body.isEmpty() ? new String[0] : body.split("\n");
                        putDepsL1(baseKey, names);
                        return names;
                    }
                }
            } catch (IOException | RuntimeException ignored) {
                // Fail gracefully on any cache read error
            }
        }
        MISSES.incrementAndGet();
        return null;
    }

    public static void putDependencyNames(String baseKey, java.util.Collection<String> names) {
        if (baseKey == null || baseKey.isEmpty() || names == null) {
            return;
        }
        String[] arr = names.toArray(new String[0]);
        putDepsL1(baseKey, arr);
        if (!isEnabled()) {
            return;
        }
        StringBuilder sb = new StringBuilder(DEPS_HEADER).append('\n');
        for (int i = 0; i < arr.length; i++) {
            if (i > 0) {
                sb.append('\n');
            }
            sb.append(arr[i]);
        }
        writeAtomically(baseKey, ".deps", sb.toString().getBytes(StandardCharsets.UTF_8));
    }

    private static void putDepsL1(String key, String[] names) {
        if (DEPS_L1.size() >= MAX_L1_ENTRIES) {
            DEPS_L1.clear();
        }
        DEPS_L1.put(key, names);
    }

    private static void writeAtomically(String key, String suffix, byte[] data) {
        Path tmp = null;
        try {
            Path dir = resolveCacheDir();
            Files.createDirectories(dir);
            Path target = dir.resolve(key + suffix);
            tmp = Files.createTempFile(dir, key + "-", ".tmp");
            Files.write(tmp, data);
            try {
                Files.move(tmp, target, StandardCopyOption.ATOMIC_MOVE, StandardCopyOption.REPLACE_EXISTING);
            } catch (AtomicMoveNotSupportedException e) {
                Files.move(tmp, target, StandardCopyOption.REPLACE_EXISTING);
            }
            tmp = null;
        } catch (IOException | RuntimeException ignored) {
            // Ignore cache write failures gracefully
        } finally {
            if (tmp != null) {
                try {
                    Files.deleteIfExists(tmp);
                } catch (IOException | RuntimeException ignored) {
                }
            }
        }
    }

    public static long getHits() {
        return HITS.get();
    }

    public static long getMisses() {
        return MISSES.get();
    }

    public static void resetForTests() {
        L1.clear();
        DEPS_L1.clear();
        HITS.set(0L);
        MISSES.set(0L);
    }

    private static void putL1(String key, byte[] bytes) {
        if (L1.size() >= MAX_L1_ENTRIES) {
            L1.clear();
        }
        L1.put(key, bytes);
    }

    private static boolean hasClassMagic(byte[] bytes) {
        return bytes != null
                && bytes.length >= 4
                && bytes[0] == (byte) 0xCA
                && bytes[1] == (byte) 0xFE
                && bytes[2] == (byte) 0xBA
                && bytes[3] == (byte) 0xBE;
    }

    private static String toLowerHex(byte[] bytes) {
        byte[] hex = new byte[bytes.length * 2];
        for (int i = 0; i < bytes.length; i++) {
            int b = bytes[i] & 0xFF;
            hex[i * 2] = HEX_DIGITS[b >>> 4];
            hex[i * 2 + 1] = HEX_DIGITS[b & 0x0F];
        }
        return new String(hex, StandardCharsets.US_ASCII);
    }
}
